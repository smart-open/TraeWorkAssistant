//! DuMate（百度搭子网页凭证）上游执行层。
//!
//! 网页 Cookie -> app token -> dumate-svc OpenAI Chat Completions。首片只覆盖
//! 手动 Cookie、多账号、普通池调度、三种既有出口（OpenAI/Anthropic/OpenAI Text）；
//! token 只在内存缓存，Cookie 正文只在请求/刷新瞬间从 vault 回调取得。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;
use tokio_stream::wrappers::ReceiverStream;

use super::dispatch::PoolCandidate;
use super::routes::{anthropic_error, openai_error, send_stream_error, Protocol};
use super::wb_sse;
use super::wb_upstream::InterruptibleLines;
use super::{ApiSharedState, ErrKind, InflightGuard};
use crate::tasks::dumate_catalog;
use crate::tasks::dumate_common;

pub const WEB_BASE: &str = "https://www.dumate.cn";
pub const GATEWAY_BASE: &str = "https://dumate-svc.baidu.com";
const TOKEN_PATH: &str = "/api/dumate/app/token/get";
const CHAT_PATH: &str = "/gateway/apis/v1/chat/completions";
const MAX_ERROR_BYTES: usize = 64 * 1024;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
const REFRESH_SKEW_MS: i64 = 5 * 60 * 1000;
const FALLBACK_TTL_MS: i64 = 50 * 60 * 1000;

/// 生产端点固定；测试可通过 ApiSharedState 注入本地地址，不暴露用户配置项。
#[derive(Debug, Clone)]
pub struct DuMateEndpoints {
    pub web_base: String,
    pub gateway_base: String,
}

impl Default for DuMateEndpoints {
    fn default() -> Self {
        Self {
            web_base: WEB_BASE.into(),
            gateway_base: GATEWAY_BASE.into(),
        }
    }
}

impl DuMateEndpoints {
    fn token_url(&self) -> String {
        format!("{}{}", self.web_base.trim_end_matches('/'), TOKEN_PATH)
    }
    fn chat_url(&self) -> String {
        format!("{}{}", self.gateway_base.trim_end_matches('/'), CHAT_PATH)
    }
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct TokenState {
    tokens: HashMap<String, CachedToken>,
    inflight: HashMap<String, u64>,
    next_flight: u64,
    /// 已完成刷新的结果（按 flight id 保留），让并发等待者共享同一次失败。
    results: HashMap<String, (u64, Result<CachedToken, Failure>)>,
}

/// 每账号内存 token 缓存 + 单飞刷新；不落盘、不把 token 暴露给命令/日志。
#[derive(Default)]
pub struct DuMateTokenCache {
    state: Mutex<TokenState>,
    cv: Condvar,
}

impl DuMateTokenCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate(&self, uid: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tokens.remove(uid);
        st.results.remove(uid);
    }

    pub fn prune(&self, keep: &HashSet<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tokens.retain(|uid, _| keep.contains(uid));
        st.results.retain(|uid, _| keep.contains(uid));
    }

    #[cfg(test)]
    fn demo_token(&self, uid: &str) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tokens.get(uid).map(|t| t.token.clone())
    }

    fn token_for(
        &self,
        uid: &str,
        cookie: &str,
        endpoints: &DuMateEndpoints,
        force: bool,
    ) -> Result<String, Failure> {
        let now = now_ms();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(flight) = st.inflight.get(uid).copied() {
                while st.inflight.get(uid).copied() == Some(flight) {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if let Some((id, result)) = st.results.get(uid) {
                    if *id == flight {
                        return match result {
                            Ok(t) if !force || t.expires_at_ms > now + REFRESH_SKEW_MS => {
                                Ok(t.token.clone())
                            }
                            Ok(_) => {
                                // force 调用碰到旧刷新完成：继续走一次新刷新。
                                st.tokens.remove(uid);
                                break;
                            }
                            Err(e) => Err(e.clone()),
                        };
                    }
                }
                continue;
            }
            if !force {
                if let Some(t) = st.tokens.get(uid) {
                    if t.expires_at_ms > now + REFRESH_SKEW_MS {
                        return Ok(t.token.clone());
                    }
                }
            }
            break;
        }

        st.next_flight = st.next_flight.wrapping_add(1);
        let flight = st.next_flight;
        st.inflight.insert(uid.to_string(), flight);
        st.results.remove(uid);
        drop(st);

        let result = fetch_token(endpoints, cookie);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &result {
            Ok(t) => {
                st.tokens.insert(uid.to_string(), t.clone());
            }
            Err(e) if e.status == 401 || e.status == 403 => {
                st.tokens.remove(uid);
            }
            Err(_) => {}
        }
        st.results.insert(uid.to_string(), (flight, result.clone()));
        st.inflight.remove(uid);
        self.cv.notify_all();
        match result {
            Ok(t) => Ok(t.token),
            Err(e) => Err(e),
        }
    }
}

/// 一次上游失败的内部表示：message 只含我方固定文案，不含上游原文/凭证。
#[derive(Debug, Clone)]
pub(crate) struct Failure {
    pub status: u16,
    pub kind: ErrKind,
    pub fatal: bool,
    pub retry_after: Option<u64>,
    pub msg: String,
}

impl Failure {
    fn new(status: u16, kind: ErrKind, fatal: bool) -> Self {
        Self {
            status,
            kind,
            fatal,
            retry_after: None,
            msg: format!("DuMate 上游请求失败（HTTP {status}）"),
        }
    }

    fn server(msg: impl Into<String>) -> Self {
        Self {
            status: 502,
            kind: ErrKind::Server,
            fatal: false,
            retry_after: None,
            msg: msg.into(),
        }
    }

    /// 模型级拒绝（目录外/无权限）：非 401，chat 层不得据此强刷 token 重试
    fn model_rejected(status: u16, msg: &str) -> Self {
        Self {
            status: status.max(404),
            kind: ErrKind::PaidRestricted,
            fatal: true,
            retry_after: None,
            msg: msg.to_string(),
        }
    }

    fn auth(msg: impl Into<String>) -> Self {
        Self {
            status: 401,
            kind: ErrKind::SessionDead,
            fatal: false,
            retry_after: None,
            msg: msg.into(),
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn token_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_write(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .redirects(0)
        .max_idle_connections(8)
        .max_idle_connections_per_host(8)
        .build()
}

fn chat_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_write(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(300))
        .redirects(0)
        .max_idle_connections(8)
        .max_idle_connections_per_host(8)
        .build()
}

fn read_limited(mut reader: impl Read, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| Failure::server("DuMate 上游响应读取失败"))?;
    if buf.len() > limit {
        return Err(Failure::server("DuMate 上游响应超过大小上限"));
    }
    Ok(buf)
}

fn parse_failure(status: u16, body: &[u8], retry_after: Option<u64>) -> Failure {
    let value = serde_json::from_slice::<Value>(body).ok();
    let err = value.as_ref().and_then(|v| v.get("error"));
    let kind_text = err
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let code_text = err
        .and_then(|e| e.get("code"))
        .and_then(|c| {
            c.as_str()
                .map(str::to_string)
                .or_else(|| c.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    let msg_text = err
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    // 目录外模型在 403/404 下的判定须先于 type 映射（否则 permission_error 落 Forbidden）
    let model_rejected = (kind_text == "permission_error"
        || kind_text == "invalid_request_error"
        || status == 403
        || status == 404)
        && (code_text.contains("model")
            || (msg_text.contains("model")
                && (msg_text.contains("not support")
                    || msg_text.contains("unsupported")
                    || msg_text.contains("not found")
                    || msg_text.contains("invalid")
                    || msg_text.contains("permission")
                    || msg_text.contains("无权")
                    || msg_text.contains("不支持"))));

    let (status, kind, fatal) = if model_rejected {
        (status.max(404), ErrKind::PaidRestricted, true)
    } else {
        match kind_text.as_str() {
            "invalid_request_error" => (400, ErrKind::None, true),
            "authentication_error" => (401, ErrKind::SessionDead, false),
            "permission_error" => (403, ErrKind::Forbidden, false),
            "rate_limit_error" | "rate_limit_exceeded" => (429, ErrKind::SoftRate, false),
            "server_error" | "api_error" => (502, ErrKind::Server, false),
            _ => match status {
                400 | 404 => (status, ErrKind::None, true),
                401 => (401, ErrKind::SessionDead, false),
                402 => (402, ErrKind::HardCredit, false),
                403 => (403, ErrKind::Forbidden, false),
                429 => (429, ErrKind::SoftRate, false),
                s if s >= 500 => (s, ErrKind::Server, false),
                s if s >= 300 => (502, ErrKind::Server, false),
                _ => (502, ErrKind::Server, false),
            },
        }
    };
    let mut f = Failure::new(status, kind, fatal);
    f.retry_after = retry_after;
    f.msg = message_for(status);
    f
}

/// 状态码 → 固定对外文案（唯一来源；上游原文/凭证不得进入 Failure.msg）
fn message_for(status: u16) -> String {
    match status {
        400 => "DuMate 请求被上游拒绝（400），请检查请求参数".into(),
        401 => "DuMate 凭证无效或已过期（401）".into(),
        402 => "DuMate 账号额度不足（402）".into(),
        403 => "DuMate 账号无权使用该模型或权限不足（403）".into(),
        404 => "DuMate 模型不存在（404）".into(),
        429 => "DuMate 上游限流（429）".into(),
        s if s >= 500 => format!("DuMate 上游服务错误（HTTP {s}）"),
        _ => format!("DuMate 上游请求失败（HTTP {status}）"),
    }
}

fn parse_retry_after(resp: &ureq::Response) -> Option<u64> {
    resp.header("retry-after")?.trim().parse().ok()
}

fn parse_expiry(value: &Value) -> i64 {
    value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis())
        .unwrap_or_else(|| now_ms() + FALLBACK_TTL_MS)
}

fn fetch_token(endpoints: &DuMateEndpoints, cookie: &str) -> Result<CachedToken, Failure> {
    let req = token_agent()
        .get(&endpoints.token_url())
        .set("Cookie", cookie)
        .set("Accept", "application/json");
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(status, resp)) => {
            let _ = read_limited(resp.into_reader(), MAX_ERROR_BYTES);
            if status == 401 || status == 403 {
                return Err(Failure::auth(format!(
                    "DuMate 凭证校验失败（HTTP {status}）"
                )));
            }
            return Err(parse_failure(status, b"", None));
        }
        Err(_) => return Err(Failure::server("DuMate token 请求传输失败")),
    };
    let body = read_limited(resp.into_reader(), MAX_ERROR_BYTES)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| Failure::server("DuMate token 响应不是有效 JSON"))?;
    let result = value
        .get("result")
        .ok_or_else(|| Failure::server("DuMate token 响应缺少 result"))?;
    let token = result
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Failure::server("DuMate token 响应缺少 token"))?;
    let expires_at_ms = result
        .get("expired_at")
        .map(parse_expiry)
        .unwrap_or_else(|| now_ms() + FALLBACK_TTL_MS);
    Ok(CachedToken {
        token: token.to_string(),
        expires_at_ms,
    })
}

enum ChatBody {
    Stream(InterruptibleLines),
    Json(Value),
}

struct ChatReply {
    body: ChatBody,
    real_model: Option<String>,
}

fn send_chat(
    endpoints: &DuMateEndpoints,
    token: &str,
    body: &[u8],
    stream: bool,
) -> Result<(Box<dyn Read + Send>, Option<String>), Failure> {
    let req = chat_agent()
        .post(&endpoints.chat_url())
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-Dumate-Client-Type", "web")
        .set("X-Dumate-Account-Id", "global")
        .set("Content-Type", "application/json")
        .set(
            "Accept",
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            },
        );
    let resp = match req.send_bytes(body) {
        Ok(r) => r,
        Err(ureq::Error::Status(status, resp)) => {
            let retry_after = parse_retry_after(&resp);
            let body = read_limited(resp.into_reader(), MAX_ERROR_BYTES).unwrap_or_default();
            return Err(parse_failure(status, &body, retry_after));
        }
        Err(_) => return Err(Failure::server("DuMate chat 请求传输失败")),
    };
    let real_model = resp
        .header("x-dumate-gw-realmodel")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect::<String>());
    Ok((
        Box::new(resp.into_reader()) as Box<dyn Read + Send>,
        real_model,
    ))
}

/// 每次原请求最多强刷一次 token；首个 401 body 在 prepare/read 前就被丢弃。
fn chat_with_refresh(
    cache: &DuMateTokenCache,
    endpoints: &DuMateEndpoints,
    uid: &str,
    cookie: &str,
    body: &[u8],
    stream: bool,
) -> Result<ChatReply, Failure> {
    let mut force = false;
    for attempt in 0..=1 {
        let token = cache.token_for(uid, cookie, endpoints, force)?;
        match send_chat(endpoints, &token, body, stream) {
            Ok((reader, real_model)) => match prepare_chat_reply(reader, real_model, stream) {
                Ok(reply) => return Ok(reply),
                Err(e) if e.status == 401 && attempt == 0 => {
                    cache.invalidate(uid);
                    force = true;
                    continue;
                }
                Err(e) => return Err(e),
            },
            Err(e) if e.status == 401 && attempt == 0 => {
                cache.invalidate(uid);
                force = true;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(Failure::auth("DuMate 凭证无效或已过期（401）"))
}

fn prepare_chat_reply(
    reader: Box<dyn Read + Send>,
    real_model: Option<String>,
    stream: bool,
) -> Result<ChatReply, Failure> {
    let body = if stream {
        ChatBody::Stream(prepare_stream(reader)?)
    } else {
        ChatBody::Json(read_chat_json(reader)?)
    };
    Ok(ChatReply { body, real_model })
}

fn prepare_stream(mut reader: Box<dyn Read + Send>) -> Result<InterruptibleLines, Failure> {
    let mut first = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.by_ref().read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0].is_ascii_whitespace() => continue,
            Ok(_) if byte[0] == b'{' => {
                first.push(b'{');
                let mut rest = read_limited(reader, MAX_ERROR_BYTES)?;
                first.append(&mut rest);
                if let Ok(v) = serde_json::from_slice::<Value>(&first) {
                    if v.get("error").is_some() {
                        return Err(parse_failure(200, &first, None));
                    }
                }
                return Err(Failure::server("DuMate 流式响应不是 SSE"));
            }
            Ok(_) if matches!(byte[0], b'd' | b'e' | b':') => {
                first.push(byte[0]);
                break;
            }
            Ok(_) => return Err(Failure::server("DuMate 流式响应格式无法识别")),
            Err(_) => return Err(Failure::server("DuMate 上游响应读取失败")),
        }
    }
    let chained = Cursor::new(first).chain(reader);
    InterruptibleLines::from_reader(chained)
        .map_err(|_| Failure::server("DuMate 上游首字超时或连接失败"))
}

fn read_chat_json(mut reader: Box<dyn Read + Send>) -> Result<Value, Failure> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0].is_ascii_whitespace() => continue,
            Ok(_) => {
                buf.push(byte[0]);
                break;
            }
            Err(_) => return Err(Failure::server("DuMate 上游响应读取失败")),
        }
    }
    let mut rest = read_limited(reader, MAX_JSON_BYTES)?;
    buf.append(&mut rest);
    let value: Value = serde_json::from_slice(&buf)
        .map_err(|_| Failure::server("DuMate 非流式响应不是有效 JSON"))?;
    if value.get("error").is_some() {
        return Err(parse_failure(200, &buf, None));
    }
    Ok(value)
}

fn constraints(state: &ApiSharedState, key_id: &str) -> (Option<HashSet<String>>, Option<String>) {
    super::api_keys::constraints_for(&state.data_dir, key_id)
        .and_then(|k| k.pool_constraints("dumate"))
        .map_or((None, None), |c| (c.allowed, c.dedicated))
}

fn cookie_for(state: &ApiSharedState, uid: &str) -> Result<String, Failure> {
    let ident = state
        .dumate_identity
        .as_ref()
        .ok_or_else(|| Failure::auth("DuMate 账号凭证不可用"))?;
    let cookie = ident(uid).map_err(|_| Failure::auth("DuMate 账号凭证不可用"))?;
    dumate_common::validate_cookie(&cookie).map_err(|_| Failure::auth("DuMate 账号凭证格式无效"))
}

/// 流内错误帧 / HTTP 200 内的错误体（code + msg）→ Failure。
/// 这类错误不带结构化 error.type（或只有纯文本 message），`parse_failure(status, b"", None)`
/// 只按状态码归因，会把「模型不可用」403/404 当成账号级 Forbidden/SessionDead 直接
/// 停用账号；这里按 msg 关键字判定模型级拒绝（对齐参考实现的 model 分类，fatal 不换号）。
/// 哨兵码 -9901/-9902 属账号无关故障：kind=None，不触发任何账号处置，文案换中文
///（英文哨兵文案只供内部判别，不透传给客户端）。
fn classify_stream_failure(code: i64, msg: &str) -> Failure {
    let status = if (400..=599).contains(&code) {
        code as u16
    } else {
        502
    };
    if super::is_empty_completion(code, msg) {
        let mut f = Failure::new(502, ErrKind::None, false);
        f.msg = "DuMate 上游返回空完成（无内容）".into();
        return f;
    }
    if super::is_transport_cut(code, msg) {
        let mut f = Failure::new(502, ErrKind::None, false);
        f.msg = "DuMate 上游连接中断".into();
        return f;
    }
    // 与 parse_failure 的 model_rejected 同口径：仅 403/404 才按模型级拒绝处理
    let mut f = if (status == 403 || status == 404) && super::model_rejection_text(msg) {
        Failure::model_rejected(status, &message_for(status.max(404)))
    } else {
        parse_failure(status, b"", None)
    };
    // 真实错误帧：上游 message 透传给客户端（诊断价值；日志侧 sanitize_log_value 已锚清洗）
    f.msg = msg.to_string();
    f
}

fn note_failure(state: &ApiSharedState, uid: &str, f: &Failure) {
    if f.kind != ErrKind::None {
        state
            .dumate_pool
            .note_error_retry_after(uid, f.kind, f.retry_after);
    }
}

fn pick_account(
    state: &ApiSharedState,
    tried: &HashSet<String>,
    allowed: Option<&HashSet<String>>,
    dedicated: Option<&str>,
) -> Option<super::pool::PickedAccount> {
    state
        .dumate_pool
        .pick_excluding_constrained(tried, allowed, dedicated)
}

#[allow(clippy::too_many_arguments)]
fn log_dumate(
    state: &ApiSharedState,
    key_name: &str,
    proto: Protocol,
    model: &str,
    stream: bool,
    status: u16,
    uid: &str,
    acct: &str,
    start_ts: Instant,
    real_model: Option<&str>,
    error: Option<&str>,
) {
    state.logger.log_request_dumate(
        "dumate",
        "POST",
        proto.log_path(),
        model,
        stream,
        status,
        uid,
        start_ts.elapsed().as_millis() as u64,
        key_name,
        acct,
        real_model,
        error,
    );
}

fn stream_error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

fn failure_response(proto: Protocol, f: &Failure) -> Response {
    let sc = StatusCode::from_u16(f.status).unwrap_or(StatusCode::BAD_GATEWAY);
    match proto {
        Protocol::Anthropic => anthropic_error(sc, stream_error_type(f.status), &f.msg),
        // Responses 客户端（Codex）按 error 对象解析，复用 OpenAI 壳
        _ => openai_error(sc, "dumate_upstream_error", &f.msg),
    }
}

fn completion_for(
    proto: Protocol,
    value: &Value,
    chat_id: &str,
    model: &str,
    encoded: &HashSet<String>,
) -> Value {
    match proto {
        Protocol::Anthropic => wb_sse::completion_to_anthropic(value, chat_id, model, None),
        Protocol::OpenAiText => wb_sse::completion_to_text(value, model),
        Protocol::Responses => {
            super::wb_responses::completion_to_responses(value, chat_id, model, encoded)
        }
        Protocol::OpenAi => value.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dumate_stream_chat(
    state: std::sync::Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    start_ts: Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
    encoded: HashSet<String>,
    fallback: Vec<PoolCandidate>,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    super::stream_runtime().spawn_blocking(move || {
        let chat_id = match proto {
            Protocol::OpenAi => format!("chatcmpl-{}", now_ms()),
            Protocol::OpenAiText => format!("cmpl-{}", now_ms()),
            Protocol::Anthropic => format!("msg_{}", now_ms()),
            Protocol::Responses => format!("resp_{}", now_ms()),
        };
        let (done_tx, mut done_rx) = tokio::sync::watch::channel(false);
        let _done = super::routes::DoneSignal(done_tx);
        {
            let tx2 = tx.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(15));
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            if tx2.send(Ok(bytes::Bytes::from(": keep-alive\n\n"))).await.is_err() {
                                break;
                            }
                        }
                        _ = done_rx.changed() => break,
                    }
                }
            });
        }
        run_dumate_stream(
            &state, &body_vec, &model, proto, &key_id, &chat_id, &tx, start_ts, guard, &encoded,
            &fallback,
        );
    });
    let stream = ReceiverStream::new(rx);
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| internal_error_response())
}

fn internal_error_response() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(Body::from("{\"error\":{\"message\":\"internal error\"}}"))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_dumate_stream(
    state: &std::sync::Arc<ApiSharedState>,
    body_vec: &[u8],
    model: &str,
    proto: Protocol,
    key_id: &str,
    chat_id: &str,
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    start_ts: Instant,
    mut guard: InflightGuard,
    encoded: &HashSet<String>,
    fallback: &[PoolCandidate],
) {
    let key_name = super::api_keys::key_name_for(&state.data_dir, key_id);
    if dumate_catalog::find(model).is_none() {
        let msg = format!("model {model} not in DuMate catalog");
        state.logger.log_request(
            "dumate",
            "POST",
            proto.log_path(),
            model,
            true,
            404,
            "-",
            start_ts.elapsed().as_millis() as u64,
            &key_name,
            "",
            Some(&msg),
        );
        send_stream_error(tx, proto, 404, &msg);
        return;
    }
    let prepared = match dumate_catalog::normalize_body(body_vec, model, true) {
        Ok(b) => b,
        Err(msg) => {
            send_stream_error(tx, proto, 400, &msg);
            return;
        }
    };
    let (allowed, dedicated) = constraints(state, key_id);
    let mut tried = HashSet::new();
    let mut last = Failure::new(503, ErrKind::None, false);
    last.msg = "DuMate 池无可用账号".into();

    loop {
        let Some(picked) = pick_account(state, &tried, allowed.as_ref(), dedicated.as_deref())
        else {
            if !tx.is_closed()
                && super::cross_pool::continue_stream_on_next_pool(
                    state, "dumate", fallback, body_vec, proto, key_id, chat_id, tx, guard,
                    encoded, start_ts,
                )
            {
                return;
            }
            let detail = format!("{}（已尝试 {} 个账号）", last.msg, tried.len());
            log_dumate(
                state,
                &key_name,
                proto,
                model,
                true,
                last.status,
                "-",
                "",
                start_ts,
                None,
                Some(&detail),
            );
            send_stream_error(tx, proto, last.status as i64, &detail);
            return;
        };
        tried.insert(picked.uid.clone());
        let acct = state.dumate_pool.inflight_handle(&picked.uid);
        if !guard.bind_account_cas(acct, state.dumate_pool.concurrency_limit()) {
            continue;
        }
        let cookie = match cookie_for(state, &picked.uid) {
            Ok(c) => c,
            Err(f) => {
                note_failure(state, &picked.uid, &f);
                last = f;
                continue;
            }
        };
        let endpoints = state
            .dumate_endpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let reply = match chat_with_refresh(
            &state.dumate_tokens,
            &endpoints,
            &picked.uid,
            &cookie,
            &prepared,
            true,
        ) {
            Ok(r) => r,
            Err(f) => {
                note_failure(state, &picked.uid, &f);
                let acct_name = state.dumate_pool.name_of(&picked.uid);
                log_dumate(
                    state,
                    &key_name,
                    proto,
                    model,
                    true,
                    f.status,
                    &picked.uid,
                    &acct_name,
                    start_ts,
                    None,
                    Some(&f.msg),
                );
                if f.fatal {
                    send_stream_error(tx, proto, f.status as i64, &f.msg);
                    return;
                }
                last = f;
                continue;
            }
        };
        let ChatReply { body, real_model } = reply;
        let ChatBody::Stream(lines) = body else {
            let f = Failure::server("DuMate 流式响应类型错误");
            note_failure(state, &picked.uid, &f);
            last = f;
            continue;
        };
        let (error_info, sent_any, failed_inline, _usage) =
            wb_sse::stream_forward_ex(lines, tx, proto, chat_id, model, encoded, None);
        let acct_name = state.dumate_pool.name_of(&picked.uid);
        match error_info {
            None if !failed_inline => {
                state.dumate_pool.note_success(&picked.uid);
                log_dumate(
                    state,
                    &key_name,
                    proto,
                    model,
                    true,
                    200,
                    &picked.uid,
                    &acct_name,
                    start_ts,
                    real_model.as_deref(),
                    None,
                );
                return;
            }
            Some((code, msg)) if !sent_any && !failed_inline => {
                let f = classify_stream_failure(code, &msg);
                note_failure(state, &picked.uid, &f);
                log_dumate(
                    state,
                    &key_name,
                    proto,
                    model,
                    true,
                    f.status,
                    &picked.uid,
                    &acct_name,
                    start_ts,
                    real_model.as_deref(),
                    Some(&msg),
                );
                last = f;
                if last.fatal {
                    send_stream_error(tx, proto, last.status as i64, &last.msg);
                    return;
                }
                continue;
            }
            Some((code, msg)) => {
                log_dumate(
                    state,
                    &key_name,
                    proto,
                    model,
                    true,
                    200,
                    &picked.uid,
                    &acct_name,
                    start_ts,
                    real_model.as_deref(),
                    Some(&format!("流内失败已透传（{code} {msg}）")),
                );
                return;
            }
            None => {
                log_dumate(
                    state,
                    &key_name,
                    proto,
                    model,
                    true,
                    200,
                    &picked.uid,
                    &acct_name,
                    start_ts,
                    real_model.as_deref(),
                    Some("流内失败已透传"),
                );
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn dumate_aggregate_chat(
    state: std::sync::Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    stream: bool,
    start_ts: Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
    encoded: HashSet<String>,
) -> Response {
    let result = super::stream_runtime()
        .spawn_blocking(move || {
            let mut guard = guard;
            let key_name = super::api_keys::key_name_for(&state.data_dir, &key_id);
            if dumate_catalog::find(&model).is_none() {
                return Err(Failure {
                    status: 404,
                    kind: ErrKind::None,
                    fatal: true,
                    retry_after: None,
                    msg: format!("model {model} not in DuMate catalog"),
                });
            }
            let prepared =
                dumate_catalog::normalize_body(&body_vec, &model, stream).map_err(|msg| {
                    Failure {
                        status: 400,
                        kind: ErrKind::None,
                        fatal: true,
                        retry_after: None,
                        msg,
                    }
                })?;
            let (allowed, dedicated) = constraints(&state, &key_id);
            let mut tried = HashSet::new();
            let mut last = Failure::new(503, ErrKind::None, false);
            last.msg = "DuMate 池无可用账号".into();
            loop {
                let Some(picked) =
                    pick_account(&state, &tried, allowed.as_ref(), dedicated.as_deref())
                else {
                    let detail = format!("{}（已尝试 {} 个账号）", last.msg, tried.len());
                    log_dumate(
                        &state,
                        &key_name,
                        proto,
                        &model,
                        false,
                        last.status,
                        "-",
                        "",
                        start_ts,
                        None,
                        Some(&detail),
                    );
                    return Err(Failure {
                        msg: detail,
                        ..last
                    });
                };
                tried.insert(picked.uid.clone());
                let acct = state.dumate_pool.inflight_handle(&picked.uid);
                if !guard.bind_account_cas(acct, state.dumate_pool.concurrency_limit()) {
                    continue;
                }
                let cookie = match cookie_for(&state, &picked.uid) {
                    Ok(c) => c,
                    Err(f) => {
                        note_failure(&state, &picked.uid, &f);
                        last = f;
                        continue;
                    }
                };
                let endpoints = state
                    .dumate_endpoints
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let reply = match chat_with_refresh(
                    &state.dumate_tokens,
                    &endpoints,
                    &picked.uid,
                    &cookie,
                    &prepared,
                    stream,
                ) {
                    Ok(r) => r,
                    Err(f) => {
                        note_failure(&state, &picked.uid, &f);
                        let acct_name = state.dumate_pool.name_of(&picked.uid);
                        log_dumate(
                            &state,
                            &key_name,
                            proto,
                            &model,
                            false,
                            f.status,
                            &picked.uid,
                            &acct_name,
                            start_ts,
                            None,
                            Some(&f.msg),
                        );
                        if f.fatal {
                            return Err(f);
                        }
                        last = f;
                        continue;
                    }
                };
                let ChatReply { body, real_model } = reply;
                let value = match body {
                    ChatBody::Json(v) => v,
                    ChatBody::Stream(lines) => {
                        match wb_sse::aggregate(lines, &format!("chatcmpl-{}", now_ms()), None) {
                            (Some(v), None) => v,
                            (None, None) => {
                                let f = Failure::new(502, ErrKind::None, false);
                                note_failure(&state, &picked.uid, &f);
                                let acct_name = state.dumate_pool.name_of(&picked.uid);
                                log_dumate(
                                    &state,
                                    &key_name,
                                    proto,
                                    &model,
                                    false,
                                    f.status,
                                    &picked.uid,
                                    &acct_name,
                                    start_ts,
                                    real_model.as_deref(),
                                    Some("empty completion"),
                                );
                                last = f;
                                continue;
                            }
                            (_, Some((code, msg))) => {
                                let f = classify_stream_failure(code, &msg);
                                note_failure(&state, &picked.uid, &f);
                                let acct_name = state.dumate_pool.name_of(&picked.uid);
                                log_dumate(
                                    &state,
                                    &key_name,
                                    proto,
                                    &model,
                                    false,
                                    f.status,
                                    &picked.uid,
                                    &acct_name,
                                    start_ts,
                                    real_model.as_deref(),
                                    Some(&msg),
                                );
                                if f.fatal {
                                    return Err(f);
                                }
                                last = f;
                                continue;
                            }
                        }
                    }
                };
                state.dumate_pool.note_success(&picked.uid);
                let acct_name = state.dumate_pool.name_of(&picked.uid);
                log_dumate(
                    &state,
                    &key_name,
                    proto,
                    &model,
                    false,
                    200,
                    &picked.uid,
                    &acct_name,
                    start_ts,
                    real_model.as_deref(),
                    None,
                );
                return Ok(completion_for(
                    proto,
                    &value,
                    &format!("resp_{}", now_ms()),
                    &model,
                    &encoded,
                ));
            }
        })
        .await;
    match result {
        Ok(Ok(v)) => Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap_or_else(|_| internal_error_response()),
        Ok(Err(f)) => failure_response(proto, &f),
        Err(_) => internal_error_response(),
    }
}

/// 显式凭证校验：只走 token/get，不产生 chat 调用；错误不含 Cookie/token/上游原文。
pub fn validate_credential(cookie: &str) -> Result<(), String> {
    let cookie = dumate_common::validate_cookie(cookie)?;
    let cache = DuMateTokenCache::new();
    cache
        .token_for("__validate__", &cookie, &DuMateEndpoints::default(), true)
        .map(|_| ())
        .map_err(|e| {
            let mut msg = e.msg;
            for secret in [
                cookie.as_str(),
                dumate_common::bduss_of(&cookie).unwrap_or(""),
            ] {
                if secret.len() >= 8 {
                    msg = msg.replace(secret, "[redacted]");
                }
            }
            msg
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const FAKE_COOKIE: &str = "BDUSS=synthetic-dumate-bduss; STOKEN=synthetic-dumate-stoken";
    const FAKE_TOKEN: &str = "synthetic-app-token-canary";

    struct MockResp {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
        delay_ms: u64,
    }

    impl MockResp {
        fn json(v: Value) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type", "application/json".into())],
                body: v.to_string().into_bytes(),
                delay_ms: 0,
            }
        }
        fn sse(body: &str) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type", "text/event-stream".into())],
                body: body.as_bytes().to_vec(),
                delay_ms: 0,
            }
        }
        fn status(code: u16, body: &str) -> Self {
            Self {
                status: code,
                headers: vec![("Content-Type", "application/json".into())],
                body: body.as_bytes().to_vec(),
                delay_ms: 0,
            }
        }
    }

    struct MockServer {
        addr: std::net::SocketAddr,
        hits: Arc<AtomicUsize>,
        headers: Arc<Mutex<Vec<String>>>,
        bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl MockServer {
        fn start(responses: Vec<MockResp>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let headers = Arc::new(Mutex::new(Vec::new()));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let h2 = hits.clone();
            let hd2 = headers.clone();
            let b2 = bodies.clone();
            std::thread::spawn(move || {
                for resp in responses {
                    let Ok((mut sock, _)) = listener.accept() else {
                        break;
                    };
                    let h3 = h2.clone();
                    let hd3 = hd2.clone();
                    let b3 = b2.clone();
                    std::thread::spawn(move || {
                        let Some((head, body)) = read_req(&mut sock) else {
                            return;
                        };
                        h3.fetch_add(1, Ordering::SeqCst);
                        hd3.lock().unwrap().push(head.clone());
                        b3.lock().unwrap().push(body);
                        if resp.delay_ms > 0 {
                            std::thread::sleep(Duration::from_millis(resp.delay_ms));
                        }
                        let reason = if resp.status == 200 { "OK" } else { "ERR" };
                        let mut out = format!(
                            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            resp.status,
                            reason,
                            resp.body.len()
                        );
                        for (k, v) in resp.headers {
                            out.push_str(&format!("{k}: {v}\r\n"));
                        }
                        out.push_str("\r\n");
                        let _ = sock.write_all(out.as_bytes());
                        let _ = sock.write_all(&resp.body);
                    });
                }
            });
            Self {
                addr,
                hits,
                headers,
                bodies,
            }
        }
        fn endpoints(&self) -> DuMateEndpoints {
            let base = format!("http://{}", self.addr);
            DuMateEndpoints {
                web_base: base.clone(),
                gateway_base: base,
            }
        }
    }

    fn read_req(sock: &mut std::net::TcpStream) -> Option<(String, Vec<u8>)> {
        sock.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = sock.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos + 4]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while buf.len() < pos + 4 + len {
                    let n = sock.read(&mut tmp).ok()?;
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                return Some((head, buf[pos + 4..].to_vec()));
            }
        }
    }

    fn token_json(expires: &str) -> MockResp {
        MockResp::json(json!({"result":{"token":FAKE_TOKEN,"expired_at":expires}}))
    }

    #[test]
    fn token_success_cache_singleflight_and_401_clear() {
        let srv = MockServer::start(vec![MockResp {
            delay_ms: 80,
            ..token_json("2099-01-01T00:00:00Z")
        }]);
        let ep = srv.endpoints();
        let cache = Arc::new(DuMateTokenCache::new());
        let mut handles = Vec::new();
        for _ in 0..8 {
            let c = cache.clone();
            let ep = ep.clone();
            handles.push(std::thread::spawn(move || {
                c.token_for("dm-test", FAKE_COOKIE, &ep, false)
            }));
        }
        for h in handles {
            assert_eq!(h.join().unwrap().unwrap(), FAKE_TOKEN);
        }
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            1,
            "并发必须共享一次 token 刷新"
        );
        assert_eq!(cache.demo_token("dm-test").as_deref(), Some(FAKE_TOKEN));
        let headers = srv.headers.lock().unwrap();
        assert!(headers[0]
            .to_ascii_lowercase()
            .contains("cookie: bduss=synthetic-dumate-bduss"));
        assert!(!format!("{headers:?}").contains("synthetic-app-token-canary"));

        let srv401 = MockServer::start(vec![
            MockResp::status(401, r#"{"error":{"type":"authentication_error"}}"#),
            token_json("2099-01-01T00:00:00Z"),
        ]);
        let ep401 = srv401.endpoints();
        let c401 = DuMateTokenCache::new();
        assert!(c401
            .token_for("dm-test", FAKE_COOKIE, &ep401, false)
            .is_err());
        assert!(c401.demo_token("dm-test").is_none());
        assert_eq!(
            c401.token_for("dm-test", FAKE_COOKIE, &ep401, false)
                .unwrap(),
            FAKE_TOKEN
        );
        assert_eq!(srv401.hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn token_expiry_and_force_refresh() {
        let soon = chrono::Utc::now() + chrono::Duration::minutes(1);
        let srv = MockServer::start(vec![
            token_json(&soon.to_rfc3339()),
            token_json("2099-01-01T00:00:00Z"),
            token_json("2099-01-01T00:00:00Z"),
        ]);
        let ep = srv.endpoints();
        let cache = DuMateTokenCache::new();
        assert_eq!(
            cache.token_for("dm-x", FAKE_COOKIE, &ep, false).unwrap(),
            FAKE_TOKEN
        );
        assert_eq!(
            cache.token_for("dm-x", FAKE_COOKIE, &ep, false).unwrap(),
            FAKE_TOKEN
        );
        assert_eq!(srv.hits.load(Ordering::SeqCst), 2, "过期前 5 分钟必须刷新");
        assert_eq!(
            cache.token_for("dm-x", FAKE_COOKIE, &ep, true).unwrap(),
            FAKE_TOKEN
        );
        assert_eq!(srv.hits.load(Ordering::SeqCst), 3, "chat 401 必须强制刷新");
    }

    #[test]
    fn chat_401_refreshes_once_and_headers_are_exact() {
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::status(401, r#"{"error":{"type":"authentication_error"}}"#),
            token_json("2099-01-01T00:00:00Z"),
            MockResp::sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
            ),
        ]);
        let ep = srv.endpoints();
        let cache = DuMateTokenCache::new();
        let reply = chat_with_refresh(
            &cache,
            &ep,
            "dm-test",
            FAKE_COOKIE,
            br#"{"model":"model-text","stream":true}"#,
            true,
        )
        .unwrap();
        assert_eq!(srv.hits.load(Ordering::SeqCst), 4);
        let headers = srv.headers.lock().unwrap();
        let chat_headers: Vec<&String> =
            headers.iter().filter(|h| h.starts_with("POST ")).collect();
        assert_eq!(chat_headers.len(), 2);
        for h in chat_headers {
            let low = h.to_ascii_lowercase();
            assert!(low.contains("authorization: bearer synthetic-app-token-canary"));
            assert!(low.contains("x-dumate-client-type: web"));
            assert!(low.contains("x-dumate-account-id: global"));
            assert!(low.contains("accept: text/event-stream"));
        }
        drop(headers);
        drop(reply);
    }

    #[test]
    fn http_200_auth_error_forces_one_token_refresh() {
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::json(json!({"error":{"type":"authentication_error","message":"bad"}})),
            token_json("2099-01-01T00:00:00Z"),
            MockResp::json(json!({"choices":[],"usage":{"prompt_tokens":0,"completion_tokens":0}})),
        ]);
        let ep = srv.endpoints();
        let cache = DuMateTokenCache::new();
        let reply = chat_with_refresh(
            &cache,
            &ep,
            "dm-test",
            FAKE_COOKIE,
            br#"{"model":"model-text","stream":false}"#,
            false,
        )
        .unwrap();
        assert!(matches!(reply.body, ChatBody::Json(_)));
        assert_eq!(srv.hits.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn http_200_json_error_maps_statuses() {
        let cases = [
            (
                r#"{"error":{"type":"invalid_request_error","message":"bad"}}"#,
                400,
            ),
            (
                r#"{"error":{"type":"authentication_error","message":"bad"}}"#,
                401,
            ),
            (
                r#"{"error":{"type":"permission_error","message":"denied"}}"#,
                403,
            ),
            (
                r#"{"error":{"type":"rate_limit_error","message":"slow"}}"#,
                429,
            ),
            (r#"{"error":{"type":"other","message":"bad"}}"#, 502),
        ];
        for (body, status) in cases {
            assert_eq!(parse_failure(200, body.as_bytes(), None).status, status);
        }
        let f = parse_failure(200, br#"{"error":{"type":"permission_error","code":"model_not_found","message":"model not found"}}"#, None);
        assert_eq!(f.status, 404);
        assert!(f.fatal, "模型级 403 不得换号");
    }

    #[test]
    fn streaming_json_error_is_detected_before_output() {
        let body = Box::new(Cursor::new(
            br#"{"error":{"type":"rate_limit_error","message":"slow"}}"#.to_vec(),
        ));
        let f = match prepare_stream(body) {
            Ok(_) => panic!("expected JSON error"),
            Err(f) => f,
        };
        assert_eq!(f.status, 429);
    }

    #[test]
    fn split_utf8_sse_is_not_mangled() {
        struct Chunks {
            parts: Vec<Vec<u8>>,
            i: usize,
        }
        impl Read for Chunks {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.i >= self.parts.len() {
                    return Ok(0);
                }
                let p = &self.parts[self.i];
                self.i += 1;
                buf[..p.len()].copy_from_slice(p);
                Ok(p.len())
            }
        }
        let raw = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考\",\"content\":\"你好\"}}]}\n\ndata: [DONE]\n\n";
        let bytes = raw.as_bytes();
        let cut = raw.find('思').unwrap() + 1;
        let parts = vec![bytes[..cut].to_vec(), bytes[cut..].to_vec()];
        let lines = InterruptibleLines::from_reader(Chunks { parts, i: 0 }).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let (err, sent, failed_inline, usage) = wb_sse::stream_forward_ex(
            lines,
            &tx,
            Protocol::OpenAi,
            "chatcmpl-test",
            "model-text",
            &HashSet::new(),
            None,
        );
        assert!(err.is_none());
        assert!(sent);
        assert!(!failed_inline);
        let _ = usage;
        drop(tx);
        let mut out = String::new();
        while let Ok(Ok(b)) = rx.try_recv() {
            out.push_str(&String::from_utf8_lossy(&b));
        }
        assert!(out.contains("思考"));
        assert!(out.contains("你好"));
        assert!(!out.contains('\u{FFFD}'));
    }

    #[test]
    fn non_stream_json_preserves_reasoning_and_tools() {
        let v = json!({
            "choices":[{"message":{"content":"ok","reasoning_content":"think","tool_calls":[{"id":"t","type":"function","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":1,"completion_tokens":2},
            "echo_image": [{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]
        });
        let srv = MockServer::start(vec![MockResp::json(v.clone())]);
        let ep = srv.endpoints();
        let (reader, _) = send_chat(
            &ep,
            FAKE_TOKEN,
            br#"{"model":"model-text","stream":false}"#,
            false,
        )
        .unwrap();
        let got = read_chat_json(reader).unwrap();
        assert_eq!(got["choices"][0]["message"]["reasoning_content"], "think");
        assert_eq!(
            got["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert!(got["echo_image"].is_array());
        let bodies = srv.bodies.lock().unwrap();
        let sent: Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert_eq!(sent["model"], "model-text");
        assert_eq!(sent["stream"], false);
    }

    #[test]
    fn cross_pool_transfer_into_dumate_preserves_stream() {
        let dir = std::env::temp_dir().join(format!("aiwork_dumate_cross_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"cross-ok\"}}]}\n\ndata: [DONE]\n\n",
            ),
        ]);
        let mut st = super::super::test_shared_state(dir.clone());
        st.dumate_endpoints = std::sync::Mutex::new(srv.endpoints());
        st.dumate_identity = Some(Arc::new(|_| Ok(FAKE_COOKIE.to_string())));
        st.dumate_pool
            .sync_from_dumate(&[dumate_common::DuMateAccount {
                id: "dm-cross".into(),
                name: "cross".into(),
                cookie_masked: "BDUSS=****".into(),
                group_id: String::new(),
                note: String::new(),
                enabled: true,
                has_credential: true,
                added_at: 0,
            }]);
        let state = Arc::new(st);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let cand = PoolCandidate {
            pool: super::super::dispatch::TargetPool::DuMate,
            model: "model-text".into(),
            effort_hint: None,
        };
        let ok = super::super::cross_pool::continue_stream_on_next_pool(
            &state,
            "buddy",
            &[cand],
            br#"{"model":"model-text","stream":true}"#,
            Protocol::OpenAi,
            "anonymous",
            "chatcmpl-cross",
            &tx,
            state.inflight_guard(),
            &HashSet::new(),
            Instant::now(),
        );
        assert!(ok, "DuMate 必须是可移交目标");
        drop(tx);
        let mut out = String::new();
        while let Ok(Ok(b)) = rx.try_recv() {
            out.push_str(&String::from_utf8_lossy(&b));
        }
        assert!(out.contains("cross-ok"));
        assert!(!out.contains(FAKE_COOKIE));
        assert!(!out.contains(FAKE_TOKEN));
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// /v1/responses 非流式：DuMate 上游返回 chat 完成 → 投影为 Responses 对象
    /// （output_text / usage），不泄漏 Cookie/token。
    #[test]
    fn responses_non_stream_projects_completion() {
        let dir = std::env::temp_dir().join(format!("aiwork_dumate_rs_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::json(json!({
                "id": "chatcmpl-up",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "你好"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2}
            })),
        ]);
        let state = e2e_state(dir.clone(), srv.endpoints());
        let resp = super::super::stream_runtime().block_on(dumate_aggregate_chat(
            state.clone(),
            br#"{"model":"model-text","stream":false,"input":"hi"}"#.to_vec(),
            "model-text".to_string(),
            false,
            Instant::now(),
            Protocol::Responses,
            "anonymous".to_string(),
            state.inflight_guard(),
            HashSet::new(),
        ));
        assert_eq!(resp.status(), 200);
        let body = super::super::stream_runtime().block_on(async {
            axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()
        });
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["object"], json!("response"));
        assert_eq!(v["status"], json!("completed"));
        assert_eq!(v["output"][0]["type"], json!("message"));
        assert_eq!(v["output"][0]["content"][0]["type"], json!("output_text"));
        assert_eq!(v["output"][0]["content"][0]["text"], json!("你好"));
        assert_eq!(v["usage"]["input_tokens"], json!(3));
        assert_eq!(v["usage"]["output_tokens"], json!(2));
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(!text.contains(FAKE_COOKIE));
        assert!(!text.contains(FAKE_TOKEN));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// /v1/responses 流式：上游 chat SSE → Responses 事件序列
    /// （created / item.added / text.delta / item.done / completed，无 [DONE]）。
    #[test]
    fn responses_stream_emits_responses_events() {
        let dir = std::env::temp_dir().join(format!("aiwork_dumate_rss_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::sse(
                r#"data: {"choices":[{"delta":{"content":"he"}}]}

data: {"choices":[{"delta":{"content":"llo"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}

data: [DONE]

"#,
            ),
        ]);
        let state = e2e_state(dir.clone(), srv.endpoints());
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        run_dumate_stream(
            &state,
            br#"{"model":"model-text","stream":true,"input":"hi"}"#,
            "model-text",
            Protocol::Responses,
            "anonymous",
            "resp-rs",
            &tx,
            Instant::now(),
            state.inflight_guard(),
            &HashSet::new(),
            &[],
        );
        drop(tx);
        let out = drain(&mut rx);
        assert!(out.contains("event: response.created"), "{out}");
        assert!(out.contains("event: response.output_item.added"), "{out}");
        assert!(out.contains("event: response.output_text.delta"), "{out}");
        assert!(out.contains("event: response.output_item.done"), "{out}");
        assert!(out.contains("event: response.completed"), "{out}");
        assert!(!out.contains("[DONE]"), "Responses 流不应出现 OpenAI [DONE] 帧");
        assert!(!out.contains(FAKE_COOKIE));
        assert!(!out.contains(FAKE_TOKEN));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 构造一个可注入 mock 端点的共享状态：单账号 dm-e2e，Cookie 回调返回合成值。
    fn e2e_state(dir: std::path::PathBuf, ep: DuMateEndpoints) -> std::sync::Arc<ApiSharedState> {
        let mut st = super::super::test_shared_state(dir.clone());
        st.dumate_endpoints = std::sync::Mutex::new(ep);
        st.dumate_identity = Some(Arc::new(|_| Ok(FAKE_COOKIE.to_string())));
        st.dumate_pool
            .sync_from_dumate(&[dumate_common::DuMateAccount {
                id: "dm-e2e".into(),
                name: "e2e".into(),
                cookie_masked: "BDUSS=****".into(),
                group_id: String::new(),
                note: String::new(),
                enabled: true,
                has_credential: true,
                added_at: 0,
            }]);
        Arc::new(st)
    }

    fn drain(rx: &mut tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>) -> String {
        let mut out = String::new();
        while let Ok(Ok(b)) = rx.try_recv() {
            out.push_str(&String::from_utf8_lossy(&b));
        }
        out
    }


    /// 流内「模型不可用」错误帧（HTTP 200 + SSE error）：必须判模型级 fatal 透传，
    /// 不得把账号按 Forbidden/SessionDead 停用（审查缺陷 A 的回归）。
    #[test]
    fn stream_model_rejection_does_not_disable_account() {
        let dir = std::env::temp_dir().join(format!("aiwork_dumate_mr_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::sse(
                "data: {\"error\":{\"message\":\"model glm-53 is not supported\",\"code\":403}}\n\n",
            ),
        ]);
        let state = e2e_state(dir.clone(), srv.endpoints());
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        run_dumate_stream(
            &state,
            br#"{"model":"model-text","stream":true}"#,
            "model-text",
            Protocol::OpenAi,
            "anonymous",
            "chatcmpl-mr",
            &tx,
            Instant::now(),
            state.inflight_guard(),
            &HashSet::new(),
            &[],
        );
        drop(tx);
        let out = drain(&mut rx);
        assert!(out.contains("not supported"), "上游原因须透传: {out}");
        assert!(out.contains("[DONE]"), "OpenAI 协议错误后须补 DONE: {out}");
        assert!(!out.contains(FAKE_COOKIE));
        assert!(!out.contains(FAKE_TOKEN));
        let st = &state.dumate_pool.status_list()[0];
        assert!(!st.disabled, "模型级拒绝不得停用账号（state={}）", st.state);
        assert!(state.dumate_pool.has_selectable(), "账号须仍可被调度");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 非流式 HTTP 200 + error 体：模型级错误映射 404 显式失败，账号不被停用，
    /// 且不向客户端发假成功。
    #[test]
    fn aggregate_model_rejection_keeps_account_selectable() {
        let dir = std::env::temp_dir().join(format!("aiwork_dumate_ag_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::json(json!({"error":{
                "type":"permission_error","code":"model_not_found","message":"model not found"
            }})),
        ]);
        let state = e2e_state(dir.clone(), srv.endpoints());
        let resp = super::super::stream_runtime().block_on(dumate_aggregate_chat(
            state.clone(),
            br#"{"model":"model-text","stream":false}"#.to_vec(),
            "model-text".to_string(),
            false,
            Instant::now(),
            Protocol::OpenAi,
            "anonymous".to_string(),
            state.inflight_guard(),
            HashSet::new(),
        ));
        assert_eq!(resp.status(), 404, "模型级错误须以 404 显式失败");
        let st = &state.dumate_pool.status_list()[0];
        assert!(!st.disabled, "模型级拒绝不得停用账号（state={}）", st.state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空完成哨兵（-9901）不得计入账号熔断（账号无关故障）。
    #[test]
    fn empty_completion_sentinel_never_penalizes_account() {
        let dir = std::env::temp_dir().join(format!("aiwork_dumate_ec_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 3 次空完成：若按 Server 归因会在第 3 次触发 30m 熔断
        let srv = MockServer::start(vec![
            token_json("2099-01-01T00:00:00Z"),
            MockResp::sse("data: [DONE]\n\n"),
            MockResp::sse("data: [DONE]\n\n"),
            MockResp::sse("data: [DONE]\n\n"),
        ]);
        let state = e2e_state(dir.clone(), srv.endpoints());
        for i in 0..3 {
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            run_dumate_stream(
                &state,
                br#"{"model":"model-text","stream":true}"#,
                "model-text",
                Protocol::OpenAi,
                "anonymous",
                &format!("chatcmpl-ec{i}"),
                &tx,
                Instant::now(),
                state.inflight_guard(),
                &HashSet::new(),
                &[],
            );
            drop(tx);
            let _ = drain(&mut rx);
        }
        let st = &state.dumate_pool.status_list()[0];
        assert!(!st.disabled);
        assert!(!st.cooling, "空完成不得触发账号冷却（state={}）", st.state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 分类矩阵：错误帧 code/msg → 状态码/ErrKind/fatal 的直接断言。
    #[test]
    fn stream_failure_classification_matrix() {
        // 403 + 模型文案 → 404（与 parse_failure::model_rejected 的 status.max(404) 同口径）
        let f = classify_stream_failure(403, "model glm-53 is not supported");
        assert_eq!((f.status, f.kind, f.fatal), (404, ErrKind::PaidRestricted, true));
        assert_eq!(f.msg, "model glm-53 is not supported", "真实错误帧透传上游原因");
        let f = classify_stream_failure(404, "模型不存在");
        assert_eq!((f.status, f.kind, f.fatal), (404, ErrKind::PaidRestricted, true));
        let f = classify_stream_failure(403, "account forbidden");
        assert_eq!((f.status, f.kind, f.fatal), (403, ErrKind::Forbidden, false));
        let f = classify_stream_failure(401, "invalid token");
        assert_eq!((f.status, f.kind, f.fatal), (401, ErrKind::SessionDead, false));
        let f = classify_stream_failure(429, "slow down");
        assert_eq!((f.status, f.kind, f.fatal), (429, ErrKind::SoftRate, false));
        let f = classify_stream_failure(500, "boom");
        assert_eq!((f.status, f.kind, f.fatal), (500, ErrKind::Server, false));
        let f = classify_stream_failure(-9901, "empty completion: x");
        assert_eq!((f.status, f.kind, f.fatal), (502, ErrKind::None, false));
        assert!(!f.msg.contains("empty completion"), "英文哨兵文案不外泄: {}", f.msg);
        let f = classify_stream_failure(-9902, "transport cut: reset");
        assert_eq!((f.status, f.kind, f.fatal), (502, ErrKind::None, false));
        assert!(!f.msg.contains("reset"), "传输层原文不得进入 Failure.msg");
    }

    /// HTTP 200 + 顶层 error 体（非 SSE）：prepare_stream / read_chat_json 走
    /// parse_failure(200, body)，模型级拒绝同样须 fatal 且不误伤账号。
    #[test]
    fn http_200_error_body_model_rejection_is_fatal() {
        let body = br#"{"error":{"type":"permission_error","code":"model_not_found","message":"model not found"}}"#;
        let f = match prepare_stream(Box::new(Cursor::new(body.to_vec()))) {
            Ok(_) => panic!("expected JSON error"),
            Err(f) => f,
        };
        assert_eq!((f.status, f.kind, f.fatal), (404, ErrKind::PaidRestricted, true));
        assert!(!f.msg.contains("permission_error"), "结构化 type 不得外泄");
    }

    #[test]
    fn secrets_never_appear_in_failure_text() {
        let f = parse_failure(
            401,
            b"cookie=BDUSS=synthetic-dumate-bduss token=synthetic-app-token-canary",
            None,
        );
        assert!(!f.msg.contains("synthetic-dumate-bduss"));
        assert!(!f.msg.contains("synthetic-app-token-canary"));
        assert_eq!(
            validate_credential("STOKEN=no-bduss").unwrap_err(),
            "Cookie 缺少 BDUSS"
        );
    }
}
