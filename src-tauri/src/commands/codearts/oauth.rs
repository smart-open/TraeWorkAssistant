//! CodeArts 浏览器 OAuth 登录（命令层）：本地回环回调 + STS 换凭据 + 入池。
//!
//! 不抢占窗口：授权 URL 用 ShellExecuteW「open」交给系统默认浏览器（无 owner 窗口、
//! 非应用内 WebView、不 set_focus）；本模块不创建/聚焦任何 Tauri 窗口。
//! 全程进度经 `codearts-oauth-progress`、终态经 `codearts-oauth-done` 推给前端。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use serde_json::Value;
use tauri::{AppHandle, Manager, State};

use crate::state::AppState;
use crate::tasks::codearts_common::{self, CodeartsCreds};
use crate::tasks::codearts_oauth as oauth;

/// 本地回环端口（与 Trae 的 17388 错开；≥10000 满足真实插件要求）。
const CALLBACK_PORT: u16 = 17389;
/// 回环服务器空闲看门狗：距最近回调请求超过该时长即 graceful shutdown（对齐
/// commands/oauth_loopback.rs 的 Trae 先例），被放弃的登录不再无限期占用端口。
const IDLE_TIMEOUT_SECS: u64 = 300;
/// 看门狗巡检间隔
const IDLE_CHECK_INTERVAL_SECS: u64 = 30;
/// 当前进行中的登录会话（全局单例，重入先取消旧的）。
static FLOW: OnceLock<Mutex<Option<FlowHandle>>> = OnceLock::new();
/// 手动粘贴兜底会话（ticket_id → PKCE/DPoP 材料）：回环端口绑定失败时保存，
/// 用户在浏览器完成授权后把回调 URL（或 code）粘贴回来换取凭据。
/// 按 ticket_id 多槽并存——后发起的登录不会覆盖前一会话的材料（端口被占
/// 兜底下可能同时存在多个待粘贴会话）。ticket_id 只存在于授权 URL 中，
/// 华为云回调不会回传它，所以粘贴回调链接时按「仅剩一个会话」归属，
/// 粘完整授权链接时按 ticket_id 精确取槽。成功消费、回环绑定成功或
/// 取消登录时清除。
static MANUAL_SESSION: OnceLock<Mutex<HashMap<String, ManualSession>>> = OnceLock::new();
/// 手动兜底会话 TTL：入槽 10 分钟后逐出。回环流程自身有 5 分钟空闲看门狗，
/// 粘贴窗口 10 分钟已足够宽裕；无 TTL 的多槽并存会无限累积（PKCE/DPoP 材料
/// 常驻内存 + 陈旧 ticket_id 干扰「仅剩一个会话」归属判定）
const MANUAL_SESSION_TTL_SECS: u64 = 600;

#[derive(Clone)]
struct ManualSession {
    verifier: String,
    dpop_key_pem: String,
    redirect_uri: String,
    created_at: u64,
}

/// 逐出超时槽位（入槽/取槽时惰性清理，无需后台定时器）
fn manual_session_evict_expired(slot: &mut HashMap<String, ManualSession>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    slot.retain(|_, s| now.saturating_sub(s.created_at) < MANUAL_SESSION_TTL_SECS);
}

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

/// macOS：`open <url>` 走 LaunchServices（URL 校验同 Windows 分支；对齐
/// workbuddy/oauth.rs 同名实现）。审查修复 2026-12-01（M2）：原占位恒 Err
///「仅支持 Windows」使 mac 上 OAuth 登录实质不可用，且正常分支 open 失败后
/// MANUAL_SESSION 未武装、用户连手动粘贴兜底也无法使用。
#[cfg(target_os = "macos")]
fn open_in_browser(url: &str) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.contains(['"', '\'', ' ']) {
        return Err(format!("拒绝打开非法 URL：{url}"));
    }
    // 带超时等待：open 异常挂起时 .output() 会无限阻塞命令线程；10s 上限
    // 远大于常态 <100ms，超时 kill 保线程可用
    let mut cmd = crate::platform::cmd::sys_command("open");
    cmd.arg(url);
    let status = crate::platform::cmd::sys_status_timeout(
        &mut cmd,
        std::time::Duration::from_secs(10),
    )
    .map_err(|e| format!("打开浏览器失败: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("打开浏览器失败（open 退出码 {:?}）", status.code()))
    }
}

/// 非 Windows 非 macOS 占位：项目仅声明 Win/mac 目标
#[cfg(not(any(windows, target_os = "macos")))]
fn open_in_browser(url: &str) -> Result<(), String> {
    Err(format!("当前平台不支持系统浏览器打开：{url}"))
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

/// 账号入池联动网关池热重载（对齐 accounts.rs 手工导入链路；服务未运行时 no-op）。
/// 审查 2026-12-01（H1）：OAuth 登录入池此前不触发重载——apply_pool_snapshot 从
/// codearts_pool 全量装配，而凭证刷新/积分任务只拨余额不动成员，网关在重启或
/// 下一次手工变更前看不到新 OAuth 账号。
fn reload_pools_if_running(app: &AppHandle, state: &AppState) {
    let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    crate::commands::api_server::reload_pools_if_running(state, rt.inner());
}

/// 回调 code 准入判定（纯函数，见单测）：回调 URL 的防串扰标记只认 `ticket_id`。
///
/// 华为云授权端在回调里回传的是它自己签发的 `state`（与本地 `ticket_id` 无任何
/// 派生关系，既不等于它、也不是它的摘要），并且不会原样回传 `ticket_id`。
/// 因此 `state` 不参与校验——把 `state` 当标记比对会让每一次真实回调都被拒。
/// 防伪造由「PKCE 一次性 code_verifier + 127.0.0.1 回环 + code 单次消费」承担：
/// 本机伪造的 code 在 STS 换取处必然被官方拒绝，不产生凭据风险。
///
/// 若回调带 `ticket_id`，则必须与本次登录一致才消费 code（挡旧授权页残留回调
/// 与手工构造注入）；不带 `ticket_id` 时直接收 code。
#[derive(Clone, Copy)]
enum CallbackGate<'a> {
    /// 准入：消费该 code
    Accept(&'a str),
    /// 拒绝：`ticket_id` 与本次登录不一致
    TicketMismatch,
    /// 无 code（授权未完成 / 上游回传错误）
    NoCode,
}

fn callback_gate<'a>(
    params: &'a HashMap<String, String>,
    ticket: &str,
) -> CallbackGate<'a> {
    if let Some(t) = params.get("ticket_id") {
        if t.as_str() != ticket {
            return CallbackGate::TicketMismatch;
        }
    }
    match params.get("code") {
        Some(c) => CallbackGate::Accept(c.as_str()),
        None => CallbackGate::NoCode,
    }
}

/// STS 换取凭据 → 入池。返回 (id, name)。
fn exchange_and_store(
    app: &AppHandle,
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
    reload_pools_if_running(app, state);
    let name = if uid.is_empty() {
        // user_id 为空但 domain_id 可用（id 已派生成功）的正常路径
        // 码点截断而非字节切片：id 当前由 hex 派生恒 ASCII，但若未来派生成分
        // 引入非 ASCII，字节切片会在字符边界 panic
        format!("CodeArts {}", id.chars().take(12).collect::<String>())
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

    // STS 响应脱敏：递归抹掉敏感值（ak/sk/token/secret 等），保留键集与短值。
    // 审查修复 2026-12-01（M3）：补充别名键（ak/sk/secret_key/client_secret/
    // code_verifier/dpop_key_pem）与未知键长值兜底——STS 响应结构不受本项目
    // 控制，别名键或未列入键表的长字符串凭据形态不得明文落盘
    fn scrub(v: &Value, depth: usize) -> Value {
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
                // 键名比较大小写不敏感（STS 响应字段命名历史上大小写混用）
                let k_lower = k.to_ascii_lowercase();
                if SENSITIVE.contains(&k_lower.as_str()) {
                    let len = val.as_str().map(|s| s.len()).unwrap_or(0);
                    m.insert(k.clone(), json!(if len > 0 { format!("<{len} chars>") } else { "<empty>".to_string() }));
                } else if val.as_str().map(|s| s.len() > 64).unwrap_or(false) {
                    // 未知键但值为长字符串（疑似 token/签名材料）：只保留长度戳
                    m.insert(k.clone(), json!("<redacted long string>"));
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
    // 审查修复（⑩）：数据文件统一落 data/ 子目录（data_dir 根目录是 Tauri 应用
    // 配置根，data/ 才是数据区；对照 codearts_diag.rs 的 data/codearts_diag.json）。
    // 注意 path 分隔符与平台无关展示：文案用 data/ 斜杠口径
    let path = data_dir.join("data").join("codearts_identity_debug.json");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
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
        a.credential_source = "oauth".into();
        a.cred_expires_at = creds.expires_at;
        // 重登同账号：清除 needs_relogin 徽标（修复：此前未清，徽标与
        // relogin_reason 一直挂着，前端持续提示"需重新登录"）
        a.needs_relogin = false;
        a.relogin_reason = String::new();
        // 备注仅在为空或仍是自动生成形态（"OAuth · …"）时刷新为最新 uid，
        // 用户经 codearts_account_save 设置的自定义备注重登不覆盖
        let note_is_auto = a.note.is_empty() || a.note.starts_with("OAuth ·");
        a.note = if user_id.is_empty() || !note_is_auto {
            a.note.clone()
        } else {
            format!("OAuth · {user_id}")
        };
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

/// 启动 CodeArts OAuth 登录：起回环 → 生成 PKCE/DPoP → 系统浏览器打开授权页。
#[tauri::command(rename_all = "snake_case")]
pub async fn codearts_oauth_login(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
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

    let verifier_cb = verifier.clone();
    let dpop_cb = dpop_key.clone();
    let redirect_cb = redirect_uri.clone();
    let app_cb = app.clone();
    let st_cb = st.clone();
    let ticket_cb = ticket_id.clone();
    // 看门狗活动时间戳：只在有效回调（Accept / error 终态）刷新——TicketMismatch
    //（旧标签页残留/注入）与 NoCode（无参探针/任意本机进程对回环端口的裸 GET）
    // 都不算活动：无条件刷新会让旧标签页轮询或无关端口扫描给当前会话无限续命，
    // 空闲看门狗失效、回环端口占用被拉长（审查 Low 收窄）
    let last_active = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(
        chrono::Utc::now().timestamp(),
    ));
    let last_active_cb = last_active.clone();
    // 终态事件一次令牌：回调成功/失败与看门狗超时两条路径竞争同一终态
    // codearts-oauth-done——用户在超时判定瞬间恰好完成授权时，先到者赢
    // （swap），后到者静默，杜绝 done(false)+done(true) 双终态。
    let done_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_once_cb = done_once.clone();

    let callback = move |Query(params): Query<HashMap<String, String>>| {
        let app = app_cb.clone();
        let st = st_cb.clone();
        let verifier = verifier_cb.clone();
        let dpop = dpop_cb.clone();
        let redirect = redirect_cb.clone();
        let ticket = ticket_cb.clone();
        let last_active = last_active_cb.clone();
        async move {
            // 终态事件经一次令牌（见 done_once）：本流程内 done 只发第一条，
            // 与看门狗超时路径互斥（借用捕获 app，闭包后仍可继续使用 app）
            let emit_done = |ok: bool, id: &str, name: &str, message: &str| {
                if !done_once_cb.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    done(&app, ok, id, name, message);
                }
            };
            // 回调准入判定见 callback_gate：只认 ticket_id；state 是华为云授权端自签发
            // 的值，与本地 ticket_id 无任何派生关系，不参与校验；不带 ticket_id 时
            // 直接收 code，防伪造由 PKCE 一次性 verifier 承担。
            let gate = callback_gate(&params, &ticket);
            // 看门狗活动时间戳只在有效回调（Accept / error 终态）刷新：TicketMismatch
            //（旧标签页/注入残留）与 NoCode（无参探针/本机端口扫描）都不算活动——
            // 若在此无条件刷新，旧标签页轮询或无关扫描会给当前会话无限续命，
            // 空闲看门狗失效（与上方声明处注释一致）
            if !matches!(gate, CallbackGate::TicketMismatch | CallbackGate::NoCode) {
                last_active.store(chrono::Utc::now().timestamp(), std::sync::atomic::Ordering::Relaxed);
            }
            let ok = matches!(gate, CallbackGate::Accept(_));
            if let CallbackGate::Accept(code) = gate {
                let code = code.to_string();
                let data_dir_for_log = st.data_dir.clone();
                let (v, d, r) = (verifier.clone(), dpop.clone(), redirect.clone());
                let app_for_store = app.clone();
                let result = tokio::task::spawn_blocking(move || {
                    exchange_and_store(&app_for_store, &st, &code, &v, &d, &r)
                })
                .await;
                match result {
                    Ok(Ok((id, name))) => {
                        progress(&app, "done", "授权完成，凭据已入池", None);
                        emit_done(true, &id, &name, "CodeArts 登录成功");
                    }
                    Ok(Err(e)) => {
                        crate::fs_utils::app_log(&data_dir_for_log, &format!("CodeArts OAuth 入池失败: {e}"));
                        progress(&app, "error", "凭据换取失败，请重试", None);
                        emit_done(false, "", "", &e);
                    }
                    Err(e) => {
                        emit_done(false, "", "", &format!("后台任务失败：{e}"));
                    }
                }
            } else if matches!(gate, CallbackGate::TicketMismatch) {
                // ticket_id 与本次登录不一致：旧授权页残留回调或伪造注入。
                // 只记日志，不占终态令牌、不 stop_loopback、不刷新看门狗活动
                // 时间戳——用户残留旧标签页的延迟回调若发 done(false)+停机，
                // 会杀死当前进行中的新登录会话（可用性 DoS）；新会话由自身
                // 回调或空闲看门狗超时自然收敛。注意：不 store last_active，
                // 旧标签页轮询不会给当前会话续命。
                crate::fs_utils::app_log(&st.data_dir, "CodeArts OAuth 回调校验失败（ticket_id 不匹配），忽略该回调");
                // 旧标签页同样重定向回 portal 结果页（与正常回调一致），仅展示失败；
                // 不影响本地进行中的登录会话
                return axum::response::Redirect::temporary(&oauth::portal_result_url(false))
                    .into_response();
            } else if matches!(gate, CallbackGate::NoCode)
                && params.get("error").is_none()
                && params.get("error_description").is_none()
            {
                // NoCode 且无 error 参数（2026-12 合并审查 M-2 + docker 批审查同点
                // 修复，可用性 DoS）：无参探针/本机端口扫描/浏览器预取对回环端口的
                // 裸 GET 此前落入下方终态分支，消耗 done_once 终态令牌 + stop_loopback
                // ——任意本机进程即可杀死进行中的登录会话。改为仅留痕 + 重定向结果页：
                // 不消耗令牌、不停回环、不刷看门狗活动时间戳；会话由真实回调或
                // 5 分钟空闲看门狗超时自然收敛。合法授权失败（带 error/error_description
                // 参数）仍走下方终态分支
                crate::fs_utils::app_log(&st.data_dir, "CodeArts OAuth 回调无 code 且无 error/error_description 参数（探针/扫描/裸请求），忽略该回调");
                return axum::response::Redirect::temporary(&oauth::portal_result_url(false))
                    .into_response();
            } else {
                // 带授权端 error/error_description 的真实失败回调（对抗审查修复：
                // callback_gate 只看 code 参数，error 形态同归 NoCode——若无本判定
                // 会被上方裸 GET 分支吞掉，用户要等 5 分钟看门狗才见失败）维持原
                // 终态语义：emit_done(false) 立即反馈 + 停回环
                let msg = params.get("error_description").cloned().unwrap_or_else(|| "授权未返回 code".into());
                emit_done(false, "", "", &msg);
            }
            stop_loopback();
            // 重定向回 portal 结果页（与真实 IDE 插件一致）；失败时若重定向目标不可达，
            // 浏览器仍会尝试加载，用户可返回应用查看错误 toast。
            axum::response::Redirect::temporary(&oauth::portal_result_url(ok)).into_response()
        }
    };

    let addr = format!("127.0.0.1:{CALLBACK_PORT}");
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(_) => {
            // 端口被占：不再直接报错终止——保存 PKCE/DPoP 材料进手动兜底会话，
            // 授权页照常打开；用户完成授权后浏览器会落在打不开的 127.0.0.1:17389
            // 回调页，整段 URL 复制回来经 codearts_oauth_submit_code 换取凭据。
            // 此前仅报错终止且注释声称"前端提示手动粘贴"但无任何兜底 UI（空头支票）。
            {
                let mut slot = MANUAL_SESSION
                    .get_or_init(|| Mutex::new(HashMap::new()))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                // 按 ticket_id 入槽（不覆盖既有会话：多会话并存，各回调用各自材料）
                manual_session_evict_expired(&mut slot);
                slot.insert(
                    ticket_id.clone(),
                    ManualSession {
                        verifier: verifier.clone(),
                        dpop_key_pem: dpop_key.clone(),
                        redirect_uri: redirect_uri.clone(),
                        created_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0),
                    },
                );
            }
            let auth_url = oauth::build_authorize_url(CALLBACK_PORT, &ticket_id, &challenge);
            // 浏览器打开失败不再静默吞掉（也不 Err 终止）：材料已在槽内，直接
            // 终止会让用户拿不到授权 URL 也无指引。对齐主路径（M2）：补 app_log
            // 记录失败原因 + progress(manual) 引导用户手动复制授权链接打开，
            // TTL 内可完成授权后手动粘回。
            let url = auth_url.clone();
            let open_result = tokio::task::spawn_blocking(move || open_in_browser(&url))
                .await
                .map_err(|e| format!("浏览器打开任务失败：{e}"))
                .and_then(|r| r);
            if let Err(e) = open_result {
                crate::fs_utils::app_log(
                    &st.data_dir,
                    &format!("CodeArts OAuth 端口被占分支浏览器打开失败，已武装手动粘贴兜底: {e}"),
                );
                progress(
                    &app,
                    "manual",
                    "本地回调端口被占用且浏览器打开失败：请手动复制下方授权页链接到浏览器打开；完成授权后把回调链接粘贴回应用即可完成登录",
                    Some(&auth_url),
                );
            } else {
                progress(&app, "manual", "本地回调端口被占用，已打开授权页——完成授权后请把浏览器地址栏的回调链接粘贴回来", Some(&auth_url));
            }
            return Ok(auth_url);
        }
    };
    // 回环绑定成功：清除残留的手动兜底会话（新流程无需粘贴）
    if let Ok(mut slot) = MANUAL_SESSION.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        slot.clear();
    }
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let router = Router::new().route(oauth::REDIRECT_PATH, get(callback));
    // 空闲看门狗：用户发起登录后一直不完成授权时，5 分钟后自动停掉回环服务器
    // 释放 17389 端口（此前仅 stop_loopback 一条路径能停，端口可被无限期占用，
    // 后续登录全部落入手动粘贴兜底）。shutdown 与空闲超时任一先到即退出。
    // 空闲超时属终态：必须补发 codearts-oauth-done（ok=false）——前端监听该事件
    // 收尾登录弹层，此前只关服务器不发事件，UI 会一直悬在「等待授权」（虽有
    // 前端 5 分钟看门狗兜底取消，但两端时钟错位时仍会长时间假等待）。
    let last_active_watch = last_active.clone();
    let done_once_watch = done_once.clone();
    // 看门狗赢得终态令牌后置位：done(false) 事件延后到服务器真正停机再补发
    //（见下方 join 任务）——先发事件再关机时，前端收到失败事件会立即重开登录，
    // 而旧服务器尚未完成 graceful shutdown，新登录 bind 17389 失败会被误推进
    // 手动粘贴兜底分支。
    let idle_timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let idle_timed_out_watch = idle_timed_out.clone();
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        tokio::select! {
            _ = shutdown_rx.changed() => {}
            _ = async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(IDLE_CHECK_INTERVAL_SECS)).await;
                    if chrono::Utc::now().timestamp()
                        - last_active_watch.load(std::sync::atomic::Ordering::Relaxed)
                        >= IDLE_TIMEOUT_SECS as i64
                    {
                        // 只登记终态归属，done(false) 延后到停机后补发（idle_timed_out）
                        if !done_once_watch.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            idle_timed_out_watch.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        break;
                    }
                }
            } => {}
        }
    });
    let app_done = app.clone();
    let join = tokio::spawn(async move {
        if let Err(e) = server.await {
            eprintln!("[codearts-oauth] 回环服务器异常: {e}");
        }
        // 服务器已停（graceful shutdown 完成、17389 已释放）才补发看门狗超时
        // 终态事件——回调路径先到时 done_once 已被占用，idle_timed_out 恒为
        // false，天然互斥不双发。join 句柄随后 detach，事件由后台任务送达。
        if idle_timed_out.load(std::sync::atomic::Ordering::SeqCst) {
            done(
                &app_done,
                false,
                "",
                "",
                &format!(
                    "登录超时（{} 分钟无回调），本地回调已停止；可重新发起登录",
                    IDLE_TIMEOUT_SECS / 60
                ),
            );
        }
    });
    if let Ok(mut slot) = flow_slot().lock() {
        *slot = Some(FlowHandle { shutdown: shutdown_tx });
    }
    // join 句柄用完即弃（detach）：停机 + 补发终态事件由后台任务自行完成
    drop(join);

    let auth_url = oauth::build_authorize_url(CALLBACK_PORT, &ticket_id, &challenge);
    progress(&app, "browser", "正在打开华为云授权页…", Some(&auth_url));
    // 系统默认浏览器打开（无 owner 窗口，不抢占应用）——阻塞 IO 放 spawn_blocking。
    // 审查修复 2026-12-01（M2）：打开失败（平台不支持/LaunchServices 异常）不再
    // 直接 Err 终止——武装手动粘贴兜底会话并引导用户：否则回环已起、PKCE 材料却
    // 随命令返回丢失，用户既打不开浏览器也无法走 submit_code 兜底，整个登录死锁
    let url = auth_url.clone();
    let open_result = tokio::task::spawn_blocking(move || open_in_browser(&url))
        .await
        .map_err(|e| format!("浏览器打开任务失败：{e}"))
        .and_then(|r| r);
    if let Err(e) = open_result {
        {
            let mut slot = MANUAL_SESSION
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            manual_session_evict_expired(&mut slot);
            slot.insert(
                ticket_id.clone(),
                ManualSession {
                    verifier: verifier.clone(),
                    dpop_key_pem: dpop_key.clone(),
                    redirect_uri: redirect_uri.clone(),
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                },
            );
        }
        crate::fs_utils::app_log(
            &st.data_dir,
            &format!("CodeArts OAuth 浏览器打开失败，已武装手动粘贴兜底: {e}"),
        );
        progress(
            &app,
            "manual",
            "系统浏览器打开失败：请手动复制下方授权页链接到浏览器打开；完成授权后把回调链接粘贴回应用即可完成登录",
            Some(&auth_url),
        );
    }
    Ok(auth_url)
}

/// 取消登录（停回环服务器）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_oauth_cancel() -> Result<(), String> {
    stop_loopback();
    // 取消同时清掉手动粘贴兜底会话：残留的 PKCE 材料 + ticket_id 会让下一次
    // 登录用新 ticket 校验失败（CSRF 防线虽兜住注入，但用户粘贴合法回调也
    // 换不到凭据，还提示「state 不匹配」莫名其妙）
    if let Ok(mut slot) = MANUAL_SESSION.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        slot.clear();
    }
    Ok(())
}

/// 手动粘贴兜底：回环端口被占时，用户在浏览器完成授权后把回调 URL（或裸 code）
/// 粘贴回来，用 MANUAL_SESSION 里保存的 PKCE/DPoP 材料换取凭据入池。
/// 输入宽容：接受完整回调 URL（含 code= 与可选 state）或 32+ 位裸授权码。
#[tauri::command(rename_all = "snake_case")]
pub async fn codearts_oauth_submit_code(
    app: AppHandle,
    state: State<'_, AppState>,
    code: String,
) -> Result<(), String> {
    let raw = code.trim().to_string();
    if raw.is_empty() {
        return Err("粘贴内容为空".into());
    }
    // 从整段 URL 提取 code 参数；否则视为裸授权码。提取结果限长 256：粘贴内容
    // 可能是整段页面源码等超长噪声，避免其直通上游请求体；URL 编码的 code
    // （%XX 形态）先做一次解码尝试（解码失败保持原样）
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
    // 从整段 URL 提取的 code 参数保留原 percent-encoding：exchange 用转义原文
    // 会失败且授权材料已消费（用户需整体重登）。仅当含 '%' 时做一次最小
    // percent-decode 兜底（%XX 十六进制；'+' 保持字面不转空格——授权码非表单
    // 字段）；无法解码的残段原样保留
    let extracted = if extracted.contains('%') {
        percent_decode_minimal(&extracted)
    } else {
        extracted
    };
    if extracted.len() < 8 {
        return Err("授权码过短，请确认粘贴的是完整回调链接或授权码".into());
    }
    // 取槽只看 ticket_id（与自动回调同口径）：state 是上游自签发的值，与本地
    // ticket_id 无派生关系，不能当取槽键。真实回调链接不带 ticket_id——仅剩一个
    // 待粘贴会话时按它消费，多个并存无法归属则拒绝（材料一次性、consumed 后失效）。
    // 用户粘的是完整授权链接（带 ticket_id）时按 ticket_id 精确取槽，防本机其他
    // 进程/页面注入伪造 code。校验通过后才 take 消费：粘错链接时保留 PKCE 材料，
    // 用户可直接重粘正确链接而不必重新走完整登录流程。
    // MutexGuard 非 Send：校验/取出全部在 await 之前的独立作用域内完成，
    // session 材料按值移出，后续 spawn_blocking 不再触碰锁。
    // 逐出前先记录目标槽在位状态（pre_evict_present）：TTL（10 分钟）过期被
    // 惰性逐出后，失败文案据此区分「会话已过期（需重新发起登录）」与
    // 「ticket_id 不匹配（材料仍在，可直接重粘正确链接）」——此前统一报
    // ticket_id 不匹配 / 没有待粘贴会话，误导用户反复重粘必然超时的旧链接。
    let session = {
        let mut slot = MANUAL_SESSION
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 先提取 ticket 标记并记录逐出前在位状态，再做惰性清理（顺序不可换）
        let ticket_marker = raw
            .split(['?', '&'])
            .find_map(|seg| seg.strip_prefix("ticket_id="))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pre_evict_present = ticket_marker
            .as_ref()
            .is_some_and(|t| slot.contains_key(t.as_str()));
        manual_session_evict_expired(&mut slot);
        let expired_msg = format!(
            "登录会话已过期（粘贴窗口 {} 分钟），请重新发起登录",
            MANUAL_SESSION_TTL_SECS / 60
        );
        if slot.is_empty() {
            // 目标槽逐出前在位 = TTL 过期（最常见粘贴超时）；否则才是真的没有会话
            return Err(if pre_evict_present {
                expired_msg
            } else {
                "当前没有待粘贴的登录会话（端口未被占用时无需手动粘贴，直接等待自动回调即可）"
                    .to_string()
            });
        }
        let session = match &ticket_marker {
            Some(t) => match slot.remove(t.as_str()) {
                Some(s) => s,
                None => {
                    // 槽非空但目标不在：逐出前在位 = TTL 过期；否则 ticket_id 不匹配
                    if pre_evict_present {
                        return Err(expired_msg);
                    }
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
    let st = state.inner().clone();
    let app_for_store = app.clone();
    let result = tokio::task::spawn_blocking(move || {
        exchange_and_store(&app_for_store, &st, &extracted, &session.verifier, &session.dpop_key_pem, &session.redirect_uri)
    })
    .await
    .map_err(|e| format!("入池任务失败：{e}"))?;
    match result {
        Ok((id, name)) => {
            progress(&app, "done", "手动粘贴授权完成，凭据已入池", None);
            done(&app, true, &id, &name, "CodeArts 登录成功");
            Ok(())
        }
        Err(e) => {
            // 换取失败：材料已被消费，提示重新发起登录（PKCE verifier 一次性）
            crate::fs_utils::app_log(&state.data_dir, &format!("CodeArts OAuth 手动粘贴换取失败: {e}"));
            done(&app, false, "", "", &format!("手动粘贴换取失败：{e}（请重新发起登录）"));
            Err(e)
        }
    }
}

/// 最小 percent-decode：仅还原 %XX 十六进制转义；'+' 保持字面（授权码是
/// URI 查询参数非表单字段，按 form 语义转空格会破坏含 '+' 的码）。
/// 不完整/非法转义（% 后不足两位或非十六进制）原样保留。
fn percent_decode_minimal(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hi = (b[i + 1] as char).to_digit(16);
            let lo = (b[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// 上游实际回调形态：只有 code + 授权端自签的 state，不带 ticket_id。
    /// 必须放行——否则每一次真实浏览器回调都被判失败。
    #[test]
    fn gate_accepts_code_without_ticket_id() {
        let p = params(&[("code", "CODE"), ("state", "ece71ed2117d3c97")]);
        match callback_gate(&p, "local-ticket") {
            CallbackGate::Accept(c) => assert_eq!(c, "CODE"),
            _ => panic!("无 ticket_id 时应放行 code"),
        }
    }

    /// 带 ticket_id 且与本次登录一致：放行。
    #[test]
    fn gate_accepts_code_with_matching_ticket_id() {
        let p = params(&[("code", "CODE"), ("ticket_id", "local-ticket")]);
        match callback_gate(&p, "local-ticket") {
            CallbackGate::Accept(c) => assert_eq!(c, "CODE"),
            _ => panic!("ticket_id 匹配时应放行"),
        }
    }

    /// 带 ticket_id 但不一致（旧授权页残留回调 / 注入）：拒绝。
    #[test]
    fn gate_rejects_mismatched_ticket_id() {
        let p = params(&[("code", "CODE"), ("ticket_id", "other-ticket")]);
        assert!(matches!(
            callback_gate(&p, "local-ticket"),
            CallbackGate::TicketMismatch
        ));
    }

    /// 无 code（授权未完成 / 仅探活访问）：报 NoCode 而非拒绝。
    #[test]
    fn gate_reports_no_code_when_absent() {
        let p = params(&[("state", "some-state")]);
        assert!(matches!(callback_gate(&p, "local-ticket"), CallbackGate::NoCode));
        let empty: HashMap<String, String> = HashMap::new();
        assert!(matches!(callback_gate(&empty, "local-ticket"), CallbackGate::NoCode));
    }

    /// state 与 ticket_id 无关：即使 state 恰好等于 ticket 也不参与判定，
    /// 只有 ticket_id 决定准入（这里 state=ticket 但仍应凭 ticket_id 缺失放行）。
    #[test]
    fn gate_ignores_state_even_if_it_equals_ticket() {
        let p = params(&[("code", "CODE"), ("state", "local-ticket")]);
        match callback_gate(&p, "local-ticket") {
            CallbackGate::Accept(c) => assert_eq!(c, "CODE"),
            _ => panic!("state 不参与判定"),
        }
        // state 不等于 ticket 同样放行
        let p2 = params(&[("code", "CODE"), ("state", "unrelated")]);
        assert!(matches!(callback_gate(&p2, "local-ticket"), CallbackGate::Accept(_)));
    }
}
