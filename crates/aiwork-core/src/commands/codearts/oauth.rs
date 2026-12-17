//! CodeArts 浏览器 OAuth 登录（命令层，自 main 平移）：STS 换凭据 + 入池。
//!
//! Web 化改造（对齐 commands/oauth.rs 的 Trae 先例）：本地回环回调服务器与
//! ShellExecuteW 打开浏览器删除——docker 部署无本地桌面进程，浏览器由 Web 前端
//! 打开授权页链接（本函数返回 auth_url），回调端口无服务器监听、浏览器落在
//! 打不开的 127.0.0.1 页面，用户把地址栏整段回调 URL 粘贴回 Web UI，经
//! codearts_oauth_submit_code 换取凭据入池（手动粘贴为唯一完成通道）。
//! 全程进度经 `codearts-oauth-progress`、终态经 `codearts-oauth-done`
//! （state.emit_event → server 桥到 SSE）推给前端。

use std::sync::{Mutex, OnceLock};
use serde_json::Value;

use crate::state::AppState;
use crate::tasks::codearts_common::{self, CodeartsCreds};
use crate::tasks::codearts_oauth as oauth;

/// 本地回环端口（与 Trae 的 17388 错开；≥10000 满足真实插件要求）。
/// docker 无回环服务器，仅用于授权 URL/redirect_uri 构造（与桌面版一致，
/// 保证华为云 portal 侧的回调地址校验通过）。
const CALLBACK_PORT: u16 = 17389;
/// 手动粘贴兜底会话（ticket_id → PKCE/DPoP 材料）：用户在浏览器完成授权后把
/// 回调 URL（或 code）粘贴回来换取凭据。按 ticket_id 多槽并存（2026-12-01
/// 审查修复，移植 main 98d6c44f）——后发起的登录不再整槽覆盖前一会话的材料。
/// ticket_id 只存在于授权 URL 中，华为云回调不会回传它（移植 main 87d65196：
/// 回传的 `state` 是授权端自签发值，与本地 ticket_id 无派生关系）——粘贴回调
/// 链接时按「仅剩一个会话」归属，粘完整授权链接时按 ticket_id 精确取槽。
/// 成功消费或取消登录时清除。
/// docker 版这是唯一完成通道（Web 化后无本地回环回调）。
static MANUAL_SESSION: OnceLock<Mutex<std::collections::HashMap<String, ManualSession>>> =
    OnceLock::new();

/// 手动兜底会话 TTL：入槽 10 分钟后逐出（移植 main 30f92669）。粘贴窗口 10 分钟
/// 已足够宽裕；无 TTL 的多槽并存会无限累积（PKCE/DPoP 材料常驻内存 + 陈旧
/// ticket_id 干扰「仅剩一个会话」归属判定）
const MANUAL_SESSION_TTL_SECS: u64 = 600;

#[derive(Clone)]
struct ManualSession {
    verifier: String,
    dpop_key_pem: String,
    redirect_uri: String,
    created_at: u64,
}

/// 逐出超时槽位（入槽/取槽时惰性清理，无需后台定时器）
fn manual_session_evict_expired(slot: &mut std::collections::HashMap<String, ManualSession>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    slot.retain(|_, s| now.saturating_sub(s.created_at) < MANUAL_SESSION_TTL_SECS);
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn progress(state: &AppState, stage: &str, message: &str, auth_url: Option<&str>) {
    state.emit_event(
        "codearts-oauth-progress",
        serde_json::json!({ "stage": stage, "message": message, "auth_url": auth_url }),
    );
}

fn done(state: &AppState, ok: bool, id: &str, name: &str, message: &str) {
    state.emit_event(
        "codearts-oauth-done",
        serde_json::json!({ "ok": ok, "id": id, "name": name, "message": message }),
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
             已将探针原始响应与 STS 响应写入 data/codearts_identity_debug.json，请把该文件发给开发者。\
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
/// `data/codearts_identity_debug.json`（凭据字段脱敏，仅写结构与身份候选）。
fn dump_identity_debug(data_dir: &std::path::Path, creds: &CodeartsCreds, token: &Value) {
    use crate::tasks::codearts_sign;
    use serde_json::json;

    // STS 响应脱敏：递归抹掉敏感值（ak/sk/token/secret 等），保留键集与短值
    fn scrub(v: &Value, depth: usize) -> Value {
        // 敏感键表（14 键，2026-12-01 移植 main 98d6c44f M3）：ak/sk/secret_key/
        // client_secret/code_verifier/dpop_key_pem 补录——键名在响应里可能以缩写
        // 或别名出现，漏一个就明文落盘；比对统一小写化（大小写不敏感，覆盖
        // camelCase/Snake 形态漂移）
        const SENSITIVE: [&str; 14] = [
            "access_key_id", "secret_access_key", "security_token", "refresh_token",
            "access_token", "id_token", "secret", "password",
            "ak", "sk", "secret_key", "client_secret", "code_verifier", "dpop_key_pem",
        ];
        if depth > 5 {
            return Value::Null;
        }
        if let Some(o) = v.as_object() {
            let mut m = serde_json::Map::new();
            for (k, val) in o {
                let kl = k.to_lowercase();
                if SENSITIVE.contains(&kl.as_str()) {
                    let len = val.as_str().map(|s| s.len()).unwrap_or(0);
                    m.insert(k.clone(), json!(if len > 0 { format!("<{len} chars>") } else { "<empty>".to_string() }));
                } else if val.as_str().is_some_and(|s| s.len() > 64) {
                    // 未知键的超长字符串值（token 类载荷典型长度）统一打长度戳：
                    // 键名保留（诊断价值在字段名），值不落盘防未知敏感字段泄漏
                    let len = val.as_str().map(|s| s.len()).unwrap_or(0);
                    m.insert(k.clone(), json!(format!("<{len} chars>")));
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
    // 落 data/ 子目录（2026-12-01 移植 main 98d6c44f，对齐 codearts_diag 的
    // data/codearts_diag.json）：此前写到 data_dir 根，与错误文案宣称的
    // codearts_identity_debug.json 路径不符，用户按文案找文件会扑空
    let path = data_dir.join("data").join("codearts_identity_debug.json");
    if let Ok(s) = serde_json::to_string_pretty(&out) {
        let _ = std::fs::create_dir_all(data_dir.join("data"));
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
        a.credential_source = "oauth".into();
        a.cred_expires_at = creds.expires_at;
        // 重登同账号：清除 needs_relogin 徽标（修复：此前未清，徽标与
        // relogin_reason 一直挂着，前端持续提示"需重新登录"）
        a.needs_relogin = false;
        a.relogin_reason = String::new();
        a.note = if user_id.is_empty() { a.note.clone() } else { format!("OAuth · {user_id}") };
    } else {
        accounts.push(crate::commands::codearts::common::CodeartsAccount {
            id: id.to_string(),
            name: if user_id.is_empty() { "CodeArts OAuth".into() } else { format!("CodeArts {user_id}") },
            ak_masked,
            has_credential: true,
            credential_source: "oauth".into(),
            cred_expires_at: creds.expires_at,
            note: format!("OAuth · {}", if user_id.is_empty() { "—" } else { user_id }),
            added_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        });
    }
    crate::commands::codearts::common::save_pool(state, &accounts)
}

/// 发起 CodeArts OAuth 登录：生成 PKCE/DPoP → 返回授权页链接（Web 前端自行打开）。
/// docker 无本地回环回调服务器：会话材料（verifier/DPoP/ticket_id）保存进
/// MANUAL_SESSION，用户完成授权后把回调 URL 粘贴回 codearts_oauth_submit_code
/// 换取凭据（手动粘贴为唯一完成通道，对齐 Trae Web 版 OAuth 先例）。
pub fn codearts_oauth_login(state: &AppState) -> Result<String, String> {
    let (verifier, challenge) = oauth::pkce_pair()?;
    let dpop_key = oauth::generate_dpop_key()?;
    // 安全随机走 random_hex（CSPRNG，熵池不可用即 panic，见 commands/oauth.rs 留档）
    let ticket_id = crate::commands::oauth::random_hex(32);
    let redirect_uri = format!("http://127.0.0.1:{CALLBACK_PORT}{}", oauth::REDIRECT_PATH);

    {
        let mut slot = MANUAL_SESSION
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 按 ticket_id 入槽（不覆盖既有会话：多会话并存，各回调用各自材料）
        manual_session_evict_expired(&mut slot);
        slot.insert(
            ticket_id.clone(),
            ManualSession {
                verifier,
                dpop_key_pem: dpop_key,
                redirect_uri,
                created_at: now_unix_secs(),
            },
        );
    }

    let auth_url = oauth::build_authorize_url(CALLBACK_PORT, &ticket_id, &challenge);
    progress(state, "browser", "请在浏览器中打开华为云授权页完成账号授权", Some(&auth_url));
    progress(
        state,
        "manual",
        "完成授权后请把浏览器地址栏的回调链接粘贴回来（Web 版无本地回环回调，页面可能提示无法访问，属正常现象）",
        Some(&auth_url),
    );
    Ok(auth_url)
}

/// 取消登录（清手动粘贴兜底会话）。
pub fn codearts_oauth_cancel() -> Result<(), String> {
    // 取消同时清掉手动粘贴兜底会话：残留的 PKCE 材料 + ticket_id 会让下一次
    // 登录用新 ticket 校验失败（CSRF 防线虽兜住注入，但用户粘贴合法回调也
    // 换不到凭据，还提示「state 不匹配」莫名其妙）
    if let Ok(mut slot) = MANUAL_SESSION
        .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
        .lock()
    {
        slot.clear();
    }
    Ok(())
}

/// 手动粘贴兜底（docker 版唯一完成通道）：用户在浏览器完成授权后把回调 URL（或
/// 裸 code）粘贴回来，用 MANUAL_SESSION 里保存的 PKCE/DPoP 材料换取凭据入池。
/// 输入宽容：接受完整回调 URL（含 code= 与可选 state）或 32+ 位裸授权码。
pub fn codearts_oauth_submit_code(state: &AppState, code: String) -> Result<(), String> {
    let raw = code.trim().to_string();
    if raw.is_empty() {
        return Err("粘贴内容为空".into());
    }
    // 从整段 URL 提取 code 参数；否则视为裸授权码。提取结果限长 256（移植 main
    // 30f92669）：粘贴内容可能是整段页面源码等超长噪声，避免其直通上游请求体；
    // URL 编码的 code（%XX 形态）先做一次解码尝试（解码失败保持原样）
    let extracted = if raw.contains("code=") {
        raw.split(['?', '&'])
            .find_map(|seg| seg.strip_prefix("code="))
            .map(str::to_string)
            .ok_or_else(|| "无法从粘贴内容中解析授权码".to_string())?
    } else {
        raw.clone()
    };
    let extracted = extracted.trim().to_string();
    if extracted.len() > 256 {
        return Err("授权码过长，请确认只粘贴回调链接或授权码本身".into());
    }
    let extracted = match urlencoding::decode(&extracted) {
        Ok(s) if s.len() >= 8 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '~') => s.into_owned(),
        _ => extracted,
    };
    if extracted.len() < 8 {
        return Err("授权码过短，请确认粘贴的是完整回调链接或授权码".into());
    }
    // 取槽只看 ticket_id（移植 main 87d65196，与真实回调形态同口径）：state 是华为云
    // 授权端自签发的值（72 位 hex），与本地 ticket_id 无任何派生关系且回调不会回传
    // ticket_id——state 不能当取槽键。真实回调链接不带 ticket_id——仅剩一个待粘贴
    // 会话时按它消费，多个并存无法归属则拒绝（材料一次性、consumed 后失效）。
    // 用户粘的是完整授权链接（带 ticket_id）时按 ticket_id 精确取槽，防本机其他
    // 进程/页面注入伪造 code。校验通过后才 take 消费：粘错链接时保留 PKCE 材料，
    // 用户可直接重粘正确链接而不必重新走完整登录流程。
    let session = {
        let mut slot = MANUAL_SESSION
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // docker 侧改进（main 30f92669 同分支仅有「不匹配」单文案）：在逐出前先
        // 记录目标槽是否在位——逐出后取槽失败时区分「已过期（>10 分钟，需重新
        // 发起登录）」与「ticket_id 不匹配（粘错链接，材料保留可重粘）」，避免
        // TTL 过期被误报成校验失败误导用户重粘
        let ticket_marker = raw
            .split(['?', '&'])
            .find_map(|seg| seg.strip_prefix("ticket_id="))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pre_evict_present = ticket_marker
            .as_ref()
            .map(|t| slot.contains_key(t.as_str()))
            .unwrap_or(false);
        manual_session_evict_expired(&mut slot);
        // 2026-12-16 审查 M-3：空判断带上 pre_evict_present——单会话恰好 TTL
        // 过期（最常见的粘贴超时场景）时逐出后 map 恰好为空，若先做空判断会
        // 返回「没有待粘贴会话」泛化文案，令「已过期」分支不可达
        if slot.is_empty() && !pre_evict_present {
            return Err("当前没有待粘贴的登录会话（请先点击登录获取授权链接）".to_string());
        }
        let session = match &ticket_marker {
            Some(t) => match slot.remove(t.as_str()) {
                Some(s) => s,
                None if pre_evict_present => {
                    return Err("登录会话已过期（超过 10 分钟），请重新发起登录后再粘贴".to_string());
                }
                None => {
                    return Err(
                        "回调链接校验失败（ticket_id 不匹配），请确认粘贴的是本次登录的授权链接"
                            .to_string(),
                    );
                }
            },
            None => {
                if slot.len() > 1 {
                    return Err(format!(
                        "存在 {} 个待粘贴登录会话且链接不带 ticket_id，无法归属——请重新发起登录",
                        slot.len()
                    ));
                }
                slot.values().next().expect("len==1 已检查").clone()
            }
        };
        if ticket_marker.is_none() {
            slot.clear(); // 唯一会话已按裸 code 消费
        }
        session
    };
    let result = exchange_and_store(state, &extracted, &session.verifier, &session.dpop_key_pem, &session.redirect_uri);
    match result {
        Ok((id, name)) => {
            // 入池成功即热重载网关池（2026-12-01 移植 main 98d6c44f，对齐手工
            // AK/SK 链路 accounts.rs 同款）：此前 OAuth 链路漏了 reload，新账号
            // 对网关不可见直至网关重载
            crate::api_server::runtime::reload_pools_after_change(state);
            progress(state, "done", "手动粘贴授权完成，凭据已入池", None);
            done(state, true, &id, &name, "CodeArts 登录成功");
            Ok(())
        }
        Err(e) => {
            // 换取失败：材料已被消费，提示重新发起登录（PKCE verifier 一次性）
            crate::fs_utils::app_log(&state.data_dir, &format!("CodeArts OAuth 手动粘贴换取失败: {e}"));
            done(state, false, "", "", &format!("手动粘贴换取失败：{e}（请重新发起登录）"));
            Err(e)
        }
    }
}
