//! CodeArts 浏览器 OAuth 登录（命令层）：本地回环回调 + STS 换凭据 + 入池。
//!
//! 不抢占窗口：授权 URL 用 ShellExecuteW「open」交给系统默认浏览器（无 owner 窗口、
//! 非应用内 WebView、不 set_focus）；本模块不创建/聚焦任何 Tauri 窗口。
//! 全程进度经 `codearts-oauth-progress`、终态经 `codearts-oauth-done` 推给前端。

use std::sync::{Mutex, OnceLock};
use serde_json::Value;
use tauri::{AppHandle, State};

use crate::state::AppState;
use crate::tasks::codearts_common::{self, CodeartsCreds};
use crate::tasks::codearts_oauth as oauth;

/// 本地回环端口（与 Trae 的 17388 错开；≥10000 满足真实插件要求）。
const CALLBACK_PORT: u16 = 17389;
/// 当前进行中的登录会话（全局单例，重入先取消旧的）。
static FLOW: OnceLock<Mutex<Option<FlowHandle>>> = OnceLock::new();
static OAUTH_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct FlowHandle {
    shutdown: tokio::sync::watch::Sender<bool>,
}

fn flow_slot() -> &'static Mutex<Option<FlowHandle>> {
    FLOW.get_or_init(|| Mutex::new(None))
}

/// 停止当前回环服务器（释放端口），幂等。
fn stop_loopback() {
    if let Ok(mut slot) = flow_slot().lock() {
        if let Some(h) = slot.take() {
            let _ = h.shutdown.send(true);
        }
    }
}

/// 系统浏览器打开 URL（复制自 qoder/oauth.rs 的 issue #153 范式，无 owner 窗口）。
#[cfg(windows)]
fn open_in_browser(url: &str) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.contains(['"', '\'', ' ']) {
        return Err(format!("拒绝打开非法 URL：{url}"));
    }
    let url_wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let verb_wide: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb_wide.as_ptr(),
            url_wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if result as usize > 32 {
        Ok(())
    } else {
        Err(format!("打开浏览器失败（错误码 {}）", result as usize))
    }
}

#[cfg(not(windows))]
fn open_in_browser(_url: &str) -> Result<(), String> {
    Err("打开浏览器仅支持 Windows".into())
}

fn progress(app: &AppHandle, stage: &str, message: &str, auth_url: Option<&str>) {
    crate::events::emit_logged(
        app,
        "codearts-oauth-progress",
        serde_json::json!({ "stage": stage, "message": message, "auth_url": auth_url }),
        None,
    );
}

fn done(app: &AppHandle, ok: bool, id: &str, name: &str, message: &str) {
    crate::events::emit_logged(
        app,
        "codearts-oauth-done",
        serde_json::json!({ "ok": ok, "id": id, "name": name, "message": message }),
        None,
    );
}

/// STS 换取凭据 → 入池。返回 (id, name)。
fn exchange_and_store(
    state: &AppState,
    code: &str,
    verifier: &str,
    dpop_key_pem: &str,
    redirect_uri: &str,
) -> Result<(String, String), String> {
    // ① DPoP 签 token 请求
    let dpop = oauth::sign_dpop_jws(dpop_key_pem, "POST", oauth::STS_TOKEN_ENDPOINT)?;
    // URLSearchParams 形态：逐字段编码再 & 连接（整串编码会破坏 =/&）
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", oauth::CLIENT_ID)
        .append_pair("code", code)
        .append_pair("code_verifier", verifier)
        .append_pair("grant_type", "authorization_code")
        .append_pair("redirect_uri", redirect_uri)
        .finish();

    let agent = crate::tasks::http_agent(30);
    // 注意：STS token 端点只认 DPoP 头，绝不发 Authorization——
    // 该端点会把 Authorization 当 AK/SK 签名解析，`DPoP <jws>` 会被判 APIGW.0301。
    let resp = agent
        .post(oauth::STS_TOKEN_ENDPOINT)
        .set("DPoP", &dpop)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(&body)
        .map_err(|e| match e {
            ureq::Error::Status(code, r) => {
                let text = r.into_string().unwrap_or_default();
                format!("STS token 请求失败（HTTP {code}）：{}", text.chars().take(300).collect::<String>())
            }
            other => format!("STS token 请求网络错误：{other}"),
        })?;
    let token: Value = resp.into_json().map_err(|e| format!("STS 响应解析失败：{e}"))?;
    let creds: CodeartsCreds = oauth::credential_from_token(&token, verifier, dpop_key_pem)?;

    // ② 取稳定 user_id/domain_id：优先解码 STS security_token（自编码二进制，
    // 内嵌 project/domain/user 三段 32 位 hex——见 tasks::codearts_oauth::
    // identity_from_security_token；零网络请求），失败再走 snap-manager 探针；
    // 仍拿不到不入池（id 派生需稳定标识）
    let mut identity = crate::tasks::codearts_oauth::identity_from_security_token(&creds.security_token);
    let mut identity_err = String::new();
    if identity.0.is_empty() && identity.1.is_empty() {
        // token 解不出（非自编码格式）：再试 STS 响应字段与 snap-manager 探针
        identity = identity_from_sts_token(&token);
    }
    if identity.0.is_empty() && identity.1.is_empty() {
        for attempt in 0..3 {
            match fetch_identity(&creds) {
                Ok(pair) => {
                    identity = pair;
                    break;
                }
                Err(e) => {
                    identity_err = e;
                    if attempt < 2 {
                        std::thread::sleep(std::time::Duration::from_millis(800));
                    }
                }
            }
        }
    }
    if identity.0.is_empty() && identity.1.is_empty() {
        // 诊断落盘：把探针原始响应 + 脱敏 STS 响应写进数据目录，供排查真实字段名
        dump_identity_debug(&state.data_dir, &creds, &token);
        return Err(format!(
            "无法确定账号稳定标识（user_id 与 domain_id 均为空；身份查询失败：{identity_err}）。\
             已将探针原始响应与 STS 响应写入 data\\codearts_identity_debug.json，请把该文件发给开发者。\
             已换取的凭据已丢弃，不会产生半绑定账号。"
        ));
    }
    // user_id 缺失但 domain_id 可用（agency token / 响应只给 domain）：domain 派生
    // 稳定标识即可——同一 domain 下本项目仅入池一个 OAuth 账号，无重复风险
    let (uid, domain_id) = identity;
    let stable_id = if !uid.is_empty() { uid.clone() } else { domain_id.clone() };

    // ③ 派生账号 id（OAuth 账号 id 由 user_id/domain_id 派生，重复登录幂等）
    let id = codearts_common::oauth_account_id_of(&stable_id, &domain_id).map_err(|e| {
        format!("{e}（身份查询失败：{identity_err}）。请检查网络后重试；已换取的凭据已丢弃，不会产生半绑定账号。")
    })?;
    store_oauth_account(state, &id, &creds, &stable_id)?;
    let name = if uid.is_empty() {
        // user_id 为空但 domain_id 可用（id 已派生成功）的正常路径
        format!("CodeArts {}", &id[..id.len().min(12)])
    } else {
        uid
    };
    Ok((id, name))
}

/// 从 STS token 响应递归找身份候选键（与 fetch_identity 的宽容口径一致）。
/// 华为云 OAuth STS 响应常见形态：顶层 subject/sub/user_id/domain_id/federation_user 等。
fn identity_from_sts_token(token: &Value) -> (String, String) {
    fn find(v: &Value, keys: &[&str], depth: usize) -> String {
        if depth > 5 {
            return String::new();
        }
        if let Some(o) = v.as_object() {
            for k in keys {
                if let Some(s) = o.get(*k).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return s.to_string();
                    }
                }
            }
            for (_, child) in o {
                let hit = find(child, keys, depth + 1);
                if !hit.is_empty() {
                    return hit;
                }
            }
        } else if let Some(a) = v.as_array() {
            for child in a {
                let hit = find(child, keys, depth + 1);
                if !hit.is_empty() {
                    return hit;
                }
            }
        }
        String::new()
    }
    let uid = find(
        token,
        &["user_id", "userId", "userid", "user_uid", "sub", "subject", "federation_user", "user_name", "username"],
        0,
    );
    let dom = find(token, &["domain_id", "domainId", "domainid", "domain_name", "domain"], 0);
    (uid, dom)
}

/// 尽力取稳定 user_id/domain_id（用刚换取的 OAuth 临时 AK/SK 做 SDK 签名）。
///
/// 方案对齐社区验证实现（codearts2api / EchoBird）：
/// ① `GET {sts}/v5/caller-identity`——**必须 SDK-HMAC-SHA256 签名**（AK/SK +
///    x-security-token 参与签名），响应 `{account_id, principal_id, principal_urn}`：
///    domain_id=account_id、user_id=principal_id。此前 401 是因为裸发
///    `X-Auth-Token: <security_token>`（该端点不认这种用法）；
/// ② `GET {snap}/snap-manager/v1/current/user`——社区验证端点，响应直接
///    `{user_id, user_name, domain_id}`；
/// ③ `GET {snap}/snap-manager/v1/user/project`——本应用 diag 探针①同源（兜底，
///    新账号偶发 200 空体）。
/// 重试逻辑在调用方（3 次），这里只做单次尝试（三路顺序探）。
fn fetch_identity(creds: &CodeartsCreds) -> Result<(String, String), String> {
    use crate::tasks::codearts_sign;

    if !creds.is_valid() {
        return Err("凭据无效（AK/SK 为空）".into());
    }
    // 指纹派生：此处尚无账号 id（登录流程先取身份后入池），用 AK 兜底派生
    // （identity_from_creds 内部对空 id 即回退 AK），仅影响 trace/UA 形态不影响鉴权
    let identity = codearts_sign::identity_from_creds(creds, "");
    let agent = crate::tasks::http_agent(10);

    let mut errs: Vec<String> = Vec::new();

    // ── 探针①：STS caller-identity（SDK 签名；响应键 account_id/principal_id）
    {
        let url = "https://sts.cn-north-4.myhuaweicloud.com/v5/caller-identity/";
        let (status, body) = signed_get(&agent, &identity, url)?;
        if (200..300).contains(&status) && !body.trim().is_empty() {
            match parse_caller_identity(&body) {
                Ok(pair) if !pair.0.is_empty() || !pair.1.is_empty() => return Ok(pair),
                Ok(_) => errs.push(format!(
                    "caller-identity 响应无身份键（{}）",
                    body.chars().take(120).collect::<String>()
                )),
                Err(e) => errs.push(format!("caller-identity 解析失败：{e}")),
            }
        } else {
            errs.push(format!("caller-identity status {status}"));
        }
    }

    // ── 探针②：snap-manager current/user（社区验证端点）
    {
        let url = format!("https://{}/snap-manager/v1/current/user", codearts_sign::SNAP_HOST);
        let (status, body) = signed_get(&agent, &identity, &url)?;
        if (200..300).contains(&status) && !body.trim().is_empty() {
            match parse_identity_body(&body) {
                Ok(pair) if !pair.0.is_empty() || !pair.1.is_empty() => return Ok(pair),
                Ok(_) => errs.push("current/user 响应无身份键".into()),
                Err(e) => errs.push(format!("current/user 解析失败：{e}")),
            }
        } else {
            errs.push(format!("current/user status {status}"));
        }
    }

    // ── 探针③：user/project（diag 探针①同源，历史账号可能带身份）
    {
        let url = format!("https://{}/snap-manager/v1/user/project", codearts_sign::SNAP_HOST);
        let (status, body) = signed_get(&agent, &identity, &url)?;
        if (200..300).contains(&status) && !body.trim().is_empty() {
            match parse_identity_body(&body) {
                Ok(pair) if !pair.0.is_empty() || !pair.1.is_empty() => return Ok(pair),
                Ok(_) => errs.push("user/project 响应无身份键".into()),
                Err(e) => errs.push(format!("user/project 解析失败：{e}")),
            }
        } else {
            errs.push(format!("user/project status {status}"));
        }
    }

    Err(errs.join("；"))
}

/// 签名 GET 公共段（Authorization/x-sdk-date/x-security-token/client 头全带）。
fn signed_get(
    agent: &ureq::Agent,
    identity: &crate::tasks::codearts_sign::CodeartsIdentity,
    url: &str,
) -> Result<(u16, String), String> {
    use crate::tasks::codearts_sign;
    let signed = codearts_sign::sign(identity, "GET", url, b"", &[])
        .map_err(|e| format!("签名失败：{e}"))?;
    let mut req = agent
        .get(url)
        .set("Authorization", &signed.authorization)
        .set("x-sdk-date", &signed.x_sdk_date)
        .set("content-type", &signed.content_type);
    if let Some(st) = &signed.x_security_token {
        req = req.set("x-security-token", st.as_str());
    }
    if let Some(sha) = &signed.x_sdk_content_sha256 {
        req = req.set("x-sdk-content-sha256", sha.as_str());
    }
    for (k, v) in &signed.extra {
        req = req.set(k.as_str(), v.as_str());
    }
    for (k, v) in identity.client_headers() {
        req = req.set(k, v.as_str());
    }
    Ok(match req.call() {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => return Err(format!("网络错误：{e}")),
    })
}

/// 解析 caller-identity 响应：`{account_id, principal_id, principal_urn}`。
/// domain_id=account_id、user_id=principal_id（对齐 codearts2api 口径）。
fn parse_caller_identity(body: &str) -> Result<(String, String), String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| format!("{e}（原文：{}）", body.chars().take(160).collect::<String>()))?;
    let account = v
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let principal = v
        .get("principal_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok((principal.to_string(), account.to_string()))
}

/// 从 snap-manager 业务信封里宽容解析 user_id/domain_id（候选键递归，
/// 与 diag::extract_identity 同口径）。
fn parse_identity_body(body: &str) -> Result<(String, String), String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| format!("身份响应解析失败：{e}（原文：{}）", body.chars().take(160).collect::<String>()))?;
    fn find(v: &Value, keys: &[&str], depth: usize) -> String {
        if depth > 4 {
            return String::new();
        }
        if let Some(o) = v.as_object() {
            for k in keys {
                if let Some(s) = o.get(*k).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return s.to_string();
                    }
                }
            }
            for (_, child) in o {
                let hit = find(child, keys, depth + 1);
                if !hit.is_empty() {
                    return hit;
                }
            }
        } else if let Some(a) = v.as_array() {
            for child in a {
                let hit = find(child, keys, depth + 1);
                if !hit.is_empty() {
                    return hit;
                }
            }
        }
        String::new()
    }
    let uid = find(&v, &["user_id", "userId", "userid", "user_account_id", "account_id", "id"], 0);
    let dom = find(&v, &["domain_id", "domainId", "domainid", "domain"], 0);
    Ok((uid, dom))
}

/// 身份排查诊断：探针原始响应 + 脱敏 STS 响应落盘
/// `data\codearts_identity_debug.json`（凭据字段脱敏，仅写结构与身份候选）。
fn dump_identity_debug(data_dir: &std::path::Path, creds: &CodeartsCreds, token: &Value) {
    use crate::tasks::codearts_sign;
    use serde_json::json;

    // STS 响应脱敏：递归抹掉敏感值（ak/sk/token/secret 等），保留键集与短值
    fn scrub(v: &Value, depth: usize) -> Value {
        const SENSITIVE: [&str; 8] = [
            "access_key_id", "secret_access_key", "security_token", "refresh_token",
            "access_token", "id_token", "secret", "password",
        ];
        if depth > 5 {
            return Value::Null;
        }
        if let Some(o) = v.as_object() {
            let mut m = serde_json::Map::new();
            for (k, val) in o {
                if SENSITIVE.contains(&k.as_str()) {
                    let len = val.as_str().map(|s| s.len()).unwrap_or(0);
                    m.insert(k.clone(), json!(if len > 0 { format!("<{len} chars>") } else { "<empty>".to_string() }));
                } else {
                    m.insert(k.clone(), scrub(val, depth + 1));
                }
            }
            Value::Object(m)
        } else if let Some(a) = v.as_array() {
            Value::Array(a.iter().map(|x| scrub(x, depth + 1)).collect())
        } else {
            v.clone()
        }
    }

    let identity = codearts_sign::identity_from_creds(creds, "");
    let base = format!("https://{}", codearts_sign::SNAP_HOST);
    let probe = |url: &str| -> serde_json::Value {
        let signed = match codearts_sign::sign(&identity, "GET", url, b"", &[]) {
            Ok(s) => s,
            Err(e) => return json!({ "sign_error": e }),
        };
        let agent = crate::tasks::http_agent(10);
        let mut req = agent
            .get(url)
            .set("Authorization", &signed.authorization)
            .set("x-sdk-date", &signed.x_sdk_date)
            .set("content-type", &signed.content_type);
        if let Some(st) = &signed.x_security_token {
            req = req.set("x-security-token", st.as_str());
        }
        if let Some(sha) = &signed.x_sdk_content_sha256 {
            req = req.set("x-sdk-content-sha256", sha.as_str());
        }
        for (k, v) in &signed.extra {
            req = req.set(k.as_str(), v.as_str());
        }
        for (k, v) in identity.client_headers() {
            req = req.set(k, v.as_str());
        }
        let (status, body) = match req.call() {
            Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
            Err(e) => (0u16, format!("NET_ERR: {e}")),
        };
        json!({ "status": status, "body": body.chars().take(3000).collect::<String>() })
    };
    // STS 端点只认 IAM token（X-Auth-Token 直查）；OAuth STS 临时 token
    // 预期 401，落盘仅为完整性对照
    let sts_status = {
        let agent = crate::tasks::http_agent(10);
        match agent
            .get("https://sts.cn-north-4.myhuaweicloud.com/v5/caller-identity")
            .set("X-Auth-Token", &creds.security_token)
            .call()
        {
            Ok(resp) => resp.status(),
            Err(ureq::Error::Status(code, _)) => code,
            Err(_) => 0,
        }
    };
    let out = json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "sts_token_response_scrubbed": scrub(token, 0),
        "user_project": probe(&format!("{base}/snap-manager/v1/user/project")),
        "member_roles": probe(&format!("{base}/snap-manager/v1/member/roles")),
        "sts_caller_identity_status": sts_status,
    });
    let path = data_dir.join("codearts_identity_debug.json");
    if let Ok(s) = serde_json::to_string_pretty(&out) {
        let _ = std::fs::write(&path, s);
    }
}

/// 入池：写凭据（vault）+ 账号池记录（OAuth 来源）。
fn store_oauth_account(
    state: &AppState,
    id: &str,
    creds: &CodeartsCreds,
    user_id: &str,
) -> Result<(), String> {
    // 先写凭据（vault 失败不落库）
    codearts_common::save_token(&state.data_dir, id, creds)?;
    // 再更新账号池（持 codearts_pool_lock，防并发整池覆盖）
    let _guard = state.codearts_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut accounts = crate::commands::codearts::common::load_pool_checked(state)?;
    let ak_masked = {
        let ak = &creds.ak;
        let n = ak.chars().count();
        if n <= 8 { "****".into() }
        else {
            let head: String = ak.chars().take(4).collect();
            let tail: String = ak.chars().skip(n - 4).collect();
            format!("{head}****{tail}")
        }
    };
    if let Some(a) = accounts.iter_mut().find(|a| a.id == id) {
        a.ak_masked = ak_masked;
        a.has_credential = true;
        a.note = if user_id.is_empty() { a.note.clone() } else { format!("OAuth · {user_id}") };
    } else {
        accounts.push(crate::commands::codearts::common::CodeartsAccount {
            id: id.to_string(),
            name: if user_id.is_empty() { "CodeArts OAuth".into() } else { format!("CodeArts {user_id}") },
            ak_masked,
            has_credential: true,
            note: format!("OAuth · {}", if user_id.is_empty() { "—" } else { user_id }),
            added_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        });
    }
    crate::commands::codearts::common::save_pool(state, &accounts)
}

/// 启动 CodeArts OAuth 登录：起回环 → 生成 PKCE/DPoP → 系统浏览器打开授权页。
#[tauri::command]
pub async fn codearts_oauth_login(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    if OAUTH_CANCEL.swap(false, std::sync::atomic::Ordering::SeqCst) {
        // 上次取消标志消费掉
    }
    stop_loopback();
    let st = state.inner().clone();

    let (verifier, challenge) = oauth::pkce_pair()?;
    let dpop_key = oauth::generate_dpop_key()?;
    let ticket_id = crate::commands::oauth::random_hex_result(32)?;
    let redirect_uri = format!("http://127.0.0.1:{CALLBACK_PORT}{}", oauth::REDIRECT_PATH);

    // 起 axum 回环服务器（固定端口；绑定失败直接报，让前端提示用户手动粘贴兜底）
    use axum::extract::Query;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use std::collections::HashMap;

    let verifier_cb = verifier.clone();
    let dpop_cb = dpop_key.clone();
    let redirect_cb = redirect_uri.clone();
    let app_cb = app.clone();
    let st_cb = st.clone();

    let callback = move |Query(params): Query<HashMap<String, String>>| {
        let app = app_cb.clone();
        let st = st_cb.clone();
        let verifier = verifier_cb.clone();
        let dpop = dpop_cb.clone();
        let redirect = redirect_cb.clone();
        async move {
            let code = params.get("code").cloned();
            let ok = code.is_some();
            if let Some(code) = code {
                let data_dir_for_log = st.data_dir.clone();
                let (v, d, r) = (verifier.clone(), dpop.clone(), redirect.clone());
                let result = tokio::task::spawn_blocking(move || {
                    exchange_and_store(&st, &code, &v, &d, &r)
                })
                .await;
                match result {
                    Ok(Ok((id, name))) => {
                        progress(&app, "done", "授权完成，凭据已入池", None);
                        done(&app, true, &id, &name, "CodeArts 登录成功");
                    }
                    Ok(Err(e)) => {
                        crate::fs_utils::app_log(&data_dir_for_log, &format!("CodeArts OAuth 入池失败: {e}"));
                        progress(&app, "error", "凭据换取失败，请重试", None);
                        done(&app, false, "", "", &e);
                    }
                    Err(e) => {
                        done(&app, false, "", "", &format!("后台任务失败：{e}"));
                    }
                }
            } else {
                let msg = params.get("error_description").cloned().unwrap_or_else(|| "授权未返回 code".into());
                done(&app, false, "", "", &msg);
            }
            stop_loopback();
            // 重定向回 portal 结果页（与真实 IDE 插件一致）；失败时若重定向目标不可达，
            // 浏览器仍会尝试加载，用户可返回应用查看错误 toast。
            axum::response::Redirect::temporary(&oauth::portal_result_url(ok)).into_response()
        }
    };

    let addr = format!("127.0.0.1:{CALLBACK_PORT}");
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| {
        format!(
            "本地回调端口 {CALLBACK_PORT} 绑定失败（可能被占用，常见于另一个授权流程未退出或占用类软件）：{e}。\
请关闭占用该端口的程序后重试；若反复失败可重启本应用。"
        )
    })?;
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let router = Router::new().route(oauth::REDIRECT_PATH, get(callback));
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        let _ = shutdown_rx.changed().await;
    });
    let join = tokio::spawn(async move {
        if let Err(e) = server.await {
            eprintln!("[codearts-oauth] 回环服务器异常: {e}");
        }
    });
    if let Ok(mut slot) = flow_slot().lock() {
        *slot = Some(FlowHandle { shutdown: shutdown_tx });
    }
    // shut down the unused join handle at end (server owns it)
    drop(join);

    let auth_url = oauth::build_authorize_url(CALLBACK_PORT, &ticket_id, &challenge);
    progress(&app, "browser", "正在打开华为云授权页…", Some(&auth_url));
    // 系统默认浏览器打开（无 owner 窗口，不抢占应用）——阻塞 IO 放 spawn_blocking
    let url = auth_url.clone();
    tokio::task::spawn_blocking(move || open_in_browser(&url))
        .await
        .map_err(|e| format!("浏览器打开任务失败：{e}"))??;
    Ok(auth_url)
}

/// 取消登录（停回环服务器）。
#[tauri::command]
pub fn codearts_oauth_cancel() -> Result<(), String> {
    OAUTH_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
    stop_loopback();
    Ok(())
}
