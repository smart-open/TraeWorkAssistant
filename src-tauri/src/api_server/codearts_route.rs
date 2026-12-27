//! CodeArts（华为云码道）上游路由执行层（阶段2）。
//!
//! 请求流程（OpenAI 兼容上游，精简自 qoder_route / custom_route）：
//! 1. 目录条目解析（`codearts_catalog::resolve`：model → upstream_key/model_id）；
//! 2. 请求体构造：强制 `stream:true`，模型名对齐目录条目的 model_id；
//! 3. 取号（codearts_pool 调度，Key 白名单/专一约束同构适用）→ identity 回调
//!    取 AK/SK → `codearts_sign::sign` 对 `POST {SNAP_HOST}{CHAT_PATH}` 签名；
//! 4. 分级重试：429/5xx 同号退避、401/403 换号（凭证永久失效）、其余按
//!    `retry_plan` 决策；
//! 5. 流式：首字超时 10s → 上游 OpenAI SSE 直连 `wb_sse::stream_forward_ex`
//!    按客户端协议转发；非流式：`wb_sse::aggregate` 本地聚合后协议投影；
//! 6. 用量记账 `record_usage_codearts` 独立桶 + 请求级日志。
//!
//! 零明文红线：AK/SK 仅在 identity 回调内内存流转，绝不写日志；错误 message
//! 不含任何密钥片段。benefit 通道已下线，无需 maas_type 头。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Value};
use tokio_stream::wrappers::ReceiverStream;

use super::retry::{retry_plan, RetryAction};
use super::routes::{anthropic_error, openai_error, send_stream_error, Protocol};
use super::wb_sse;
use super::wb_sticky::SessionKey;
use super::wb_upstream;
use super::{ApiSharedState, ErrKind, InflightGuard};
use crate::tasks::codearts_common::CodeartsCreds;
use crate::tasks::codearts_sign::{self, CodeartsIdentity, CHAT_PATH, SNAP_HOST};

/// 上游推理完整 URL（纯函数便于单测锚定端点形态）
pub fn chat_url() -> String {
    format!("https://{SNAP_HOST}{CHAT_PATH}")
}

// ==================== 会话名额登记（并发闸控制协议）====================
//
// 码道的并发上限不吃「HTTP 请求结束」，它认的是一套显式会话登记协议：
//
//   1. `PUT /snap-manager/v1/chat-session/heartbeat?status=busy`
//      + 头 `user-session-id: <32 位 hex>` —— 登记一个会话名额；
//   2. 推理请求带**同一个** `user-session-id` 头，这次对话才计入该名额；
//   3. `PUT …?status=idle` —— 注销名额。
//
// 单账号只给 3 个名额，而**未登记的请求上游会各自新开一条会话且永不回收**
// （它只按超时回收）。不实现本协议的后果：串行请求 #1 成功后，#2 起一律撞
// `TM.00001041 并发会话数已达上限(3个)`——看起来像「一个对话里每个请求都算
// 一条新会话」，实际是它们全都无主、无处注销。
//
// status 必须走 **query**：放 body 会 400 TM.00001001 参数校验失败，
// POST/GET 同路径是 404 APIG.0101。

/// 会话心跳端点路径（签名与推理请求同一套 SDK-HMAC-SHA256）
pub const HEARTBEAT_PATH: &str = "/snap-manager/v1/chat-session/heartbeat";

/// 心跳完整 URL（纯函数便于单测锚定端点形态）
pub fn heartbeat_url(status: &str) -> String {
    format!("https://{SNAP_HOST}{HEARTBEAT_PATH}?status={status}")
}

/// 生成本次上游会话**名额** id：32 位十六进制（对齐官方 UUIDv4 去连字符的形状）。
///
/// 绝不复用外部传入的 id：`idle` 是**注销**语义，拿别人的 id 去 idle 会把
/// 用户正在用的那条对话踢掉。每请求新建——它标识的是「这次在途请求」。
pub fn new_session_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 对话亲和 id：**同一对话多轮稳定**，用作 `x-session-affinity`，让上游把同一
/// 对话路由到同一后端实例命中 prompt cache。
///
/// 口径与 WbSticky 的会话键同源（显式 `conversation_id` 优先，否则 messages
/// 前若干条的指纹），但不落盘、不绑账号——CodeArts 的上游粘性由上游按此 id
/// 自行路由，我们只需保证「同一对话的每轮请求发同一个值」。
pub fn affinity_of(body: &Value) -> String {
    let key = super::wb_sticky::SessionKey::from_body(body);
    let raw = key.cache_key();
    // 上游只认「32 位 hex 形状」更稳妥；指纹也可能是显式 cid，统一做一次摘要
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(raw.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// 会话名额守卫：构造即登记 busy，Drop 即注销 idle。
///
/// 用 RAII 而非「成功路径手动注销」：签名失败、上游报错、客户端断连、重试换号
/// 等所有提前 return 的分支都能归还名额——漏一条就会永久吃掉一个并发位。
///
/// **名额 id 与亲和 id 是两回事**（两者都走 `user-session-id` 头，但语义不同）：
/// - **名额 id**（本结构持有）：每请求新建，只用于让 heartbeat 的 busy/idle
///   配对，管的是「并发槽有没有还回去」；
/// - **亲和 id**（`affinity_of`）：同一对话多轮稳定，用于上游会话粘性路由 +
///   prompt cache 命中，管的是「同一对话是否落到同一后端实例」。
///
/// 参考实现把两者混用同一个值，导致同一对话第 2 轮换了 id → 缓存全miss；
/// 而并发槽本身必须每请求独立（它按「在途请求数」计数，不是按对话数）。
struct SessionSlot {
    identity: CodeartsIdentity,
    session_id: String,
    /// 留痕用（Drop 里写 app.log 需要）——注销失败直接决定并发槽会不会泄漏，
    /// 必须能在日志里查到
    data_dir: std::path::PathBuf,
}

impl SessionSlot {
    /// 登记会话名额。失败返回 None（调用方按「无会话头」继续——上游会给未登记
    /// 请求单独开新会话，能跑但会漏名额，比直接失败对用户友好）。
    ///
    /// `data_dir` 仅用于失败留痕：名额登记失败直接决定并发名额会不会泄漏，
    /// 必须能在 app.log 里查到，否则「跑几十轮后突然全撞上限」无从归因。
    fn acquire(identity: &CodeartsIdentity, data_dir: &std::path::Path) -> Option<Self> {
        let session_id = new_session_id();
        let (ok, detail) = send_heartbeat(identity, &session_id, "busy");
        if !ok {
            crate::fs_utils::app_log(
                data_dir,
                &format!("codearts 会话登记失败（本轮不带会话头，可能漏名额）: {detail}"),
            );
            return None;
        }
        Some(Self { identity: identity.clone(), session_id, data_dir: data_dir.to_path_buf() })
    }

    fn id(&self) -> &str {
        &self.session_id
    }

    /// 名额泄漏自愈：撞到「并发会话数已达上限」时立刻注销本名额。
    ///
    /// 上游名额只按超时回收，本地任何一次漏发的 idle（进程异常退出、队列重试
    /// 期间 drop 与 acquire 之间断连）都会吃掉一个槽位，表现为「这个账号明明
    /// 没在跑请求却一直 1041」。
    ///
    /// 这里注销的是**本请求自己的名额**（idle 是注销语义，拿别人的 id 去注销
    /// 会踢掉用户正在用的会话），对上游幂等。消费 `self`：注销后名额已归还，
    /// 不能再让 `Drop` 补发一次。
    fn reclaim(self) {
        let (ok, detail) = send_heartbeat(&self.identity, &self.session_id, "idle");
        if !ok {
            crate::fs_utils::app_log(
                &self.data_dir,
                &format!("codearts 名额回收失败（并发满时补注销 idle）: {detail}"),
            );
        }
        // 名额已归还，阻止 Drop 重复注销
        std::mem::forget(self);
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        // 注销失败必须留痕：名额最终会被上游按超时回收，但那段时间里该账号少
        // 一个并发槽——静默丢弃会让「跑几十轮后突然全撞 1041」彻底无从归因。
        let (ok, detail) = send_heartbeat(&self.identity, &self.session_id, "idle");
        if !ok {
            crate::fs_utils::app_log(
                &self.data_dir,
                &format!("codearts 会话注销失败（该账号将少一个并发槽，等待上游超时回收）: {detail}"),
            );
        }
    }
}

/// 心跳专用 agent：连接 5s / 写 10s / 读 10s。
///
/// 不能用推理用的 `codearts_agent`（读超时 300s）：心跳是每请求两次的短控制
/// 调用，上游抖动时若按 300s 等，会把整个请求拖住 5 分钟才失败——而它只是
/// 「登记/归还一个并发名额」，失败本就该快速放弃（名额最终由上游超时回收）。
fn heartbeat_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_write(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(10))
        .max_idle_connections(8)
        .max_idle_connections_per_host(8)
        .build()
}

/// 发一条会话心跳（busy 登记 / idle 注销）。返回 (是否生效, 诊断文本)。
///
/// 判定为 **200 且 body 里 status == "ok"**：网关层可能用 HTTP 200 包着业务
/// 失败，只看状态码会让我们以为名额登记/注销成功。
fn send_heartbeat(identity: &CodeartsIdentity, session_id: &str, status: &str) -> (bool, String) {
    let url = heartbeat_url(status);
    // user-session-id 参与签名：改了头不重签会被上游 401
    let extra: [(&str, &str); 1] = [("user-session-id", session_id)];
    let signed = match codearts_sign::sign(identity, "PUT", &url, b"{}", &extra) {
        Ok(s) => s,
        Err(e) => return (false, format!("心跳签名失败: {e}")),
    };
    let agent = heartbeat_agent();
    let mut req = agent.put(&url);
    req = req.set("Authorization", &signed.authorization);
    req = req.set("x-sdk-date", &signed.x_sdk_date);
    req = req.set("content-type", &signed.content_type);
    if let Some(st) = &signed.x_security_token {
        req = req.set("x-security-token", st.as_str());
    }
    if let Some(sha) = &signed.x_sdk_content_sha256 {
        req = req.set("x-sdk-content-sha256", sha.as_str());
    }
    for (k, v) in &signed.extra {
        req = req.set(k.as_str(), v.as_str());
    }
    // 账号级客户端指纹头（心跳同口径）：名额登记与推理请求须呈现同一客户端身份
    for (k, v) in identity.client_headers() {
        req = req.set(k, v.as_str());
    }
    match req.send_bytes(&b"{}"[..]) {
        Ok(resp) => match resp.into_string() {
            Ok(text) => {
                let ok = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("status").and_then(Value::as_str).map(|s| s == "ok"))
                    .unwrap_or(false);
                (ok, text.chars().take(160).collect())
            }
            Err(e) => (false, format!("心跳响应读取失败: {e}")),
        },
        Err(ureq::Error::Status(code, resp)) => {
            (false, format!("HTTP {code} {}", resp.into_string().unwrap_or_default().chars().take(160).collect::<String>()))
        }
        Err(e) => (false, format!("心跳传输错误: {e}")),
    }
}

/// 安全获取 Mutex 锁（毒化恢复）
fn safe_lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn chat_id_for(proto: Protocol) -> String {
    match proto {
        Protocol::OpenAi => format!("chatcmpl-{}", now_ts()),
        Protocol::OpenAiText => format!("cmpl-{}", now_ts()),
        Protocol::Anthropic => format!("msg_{}", now_ts()),
        Protocol::Responses => format!("resp_{}", now_ts()),
    }
}

/// 请求体解析（loop 外一次）
fn parse_body_once(body_vec: &[u8]) -> Value {
    serde_json::from_slice(body_vec).unwrap_or_else(|_| json!({}))
}

/// 规范化客户端 messages 的 role，避免上游 `InferHub.001001044.400 Message
/// role cannot empty`：
/// - role 缺失/空串/非字符串 → 补 `user`（码道不认空 role，WB 侧也因空 role
///   原样透传踩过同样的坑）；
/// - `developer` → `system`（码道不认 developer 枚举）；
/// - 大小写归一为小写。
///
/// 只动 role 字段，不重排、不改 content——保持对话语义。
fn normalize_roles(core: &mut Value) {
    let Some(msgs) = core.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in msgs.iter_mut() {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("").trim();
        let fixed = if role.is_empty() {
            "user"
        } else if role.eq_ignore_ascii_case("developer") {
            "system"
        } else {
            // 大小写归一：role 枚举小写敏感
            let lower = role.to_ascii_lowercase();
            match lower.as_str() {
                "system" => "system",
                "user" => "user",
                "assistant" => "assistant",
                "tool" => "tool",
                _ => "user", // 未知枚举按 user 兜底，避免上游拒收
            }
        };
        obj.insert("role".into(), json!(fixed));
    }
}

/// 按目录条目重建请求体：强制 stream:true + 模型名对齐 model_id
/// + max_tokens 夹到目录声明上限 + role 规范化。
///
/// 夹取不是可选项：客户端习惯发「模型族最大值」（DSH 默认 128000），而码道
/// 各模型输出上限多为 65536，超限不回「值太大」而是 `InferHub.001001005.400
/// The request param is invalid`，且该错误会让整条请求失败（重试无意义）。
fn rebuild_body(core: &Value, model_id: &str, upstream_key: &str) -> Vec<u8> {
    let mut v = core.clone();
    v["stream"] = json!(true);
    if !model_id.is_empty() {
        v["model"] = json!(model_id);
    } else if !upstream_key.is_empty() {
        v["model"] = json!(upstream_key);
    }
    // role 规范化：空 role 直接触发 001001044，必须在发上游前修掉
    normalize_roles(&mut v);
    if let Some(limit) = crate::tasks::codearts_catalog::max_tokens_of(&v["model"]) {
        let asked = v.get("max_tokens").and_then(Value::as_u64).unwrap_or(0);
        // 未指定或超限都收敛到上限：缺省交给上游按默认值处理更保守，故仅在
        // 客户端显式给了值时才动（0/缺失保持缺失语义）
        if asked > limit {
            v["max_tokens"] = json!(limit);
        }
    }
    v.to_string().into_bytes()
}

/// CodeArts 专用 agent（直连，无系统代理：ureq 未启用 proxy-from-env feature）：
/// 连接 10s / 写 30s / 空闲读 300s，与流式转发长流同口径
fn codearts_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_read(Duration::from_secs(300))
        .timeout_write(Duration::from_secs(30))
        .timeout_connect(Duration::from_secs(10))
        .max_idle_connections(20)
        .max_idle_connections_per_host(20)
        .build()
}

/// identity 解析失败的分类错误：文案与结论在改写**前**一并判定。
/// 修复前 identity_of 把带标签错误改写成用户文案，外层再 is_transient_err(&文案)
/// 恒 false → 网络抖动也被记 SessionDead 解绑粘性（与调用点注释意图相反）。
pub(crate) struct IdentityErr {
    /// 用户可读文案（已剥内部标签前缀，不含密钥片段）
    pub msg: String,
    /// true = 凭证永久失效（SessionDead + 解绑粘性）；false = 暂态/配置类，仅换号重试
    pub permanent: bool,
}

/// identity 回调解析 AK/SK → 构造 CodeartsIdentity（零明文日志）
fn identity_of(
    state: &ApiSharedState,
    uid: &str,
) -> Result<CodeartsIdentity, IdentityErr> {
    let cb = state.codearts_identity.as_ref().ok_or_else(|| IdentityErr {
        // 回调未注入是进程级配置问题（非账号级凭证失效）：按暂态语义处理，
        // 不进 SessionDead 标记/解绑粘性循环——此前 permanent=true 会把遍历到的
        // 全池账号逐个记死并解绑，重启后自愈的配置错误被放大成整池标死
        msg: "CodeArts 凭证解析回调未注入（网关初始化异常，请重启应用）".to_string(),
        permanent: false,
    })?;
    let creds: CodeartsCreds = cb(uid).map_err(|e| {
        // 永久失效（refresh_token 被拒/已过期）：转成用户可读提示，
        // 而不是把内部 STS5.1806 原文甩给客户端（用户看不懂要重登）。
        // 分类结论在此处定格（permanent），外层不再对改写后的文案做字符串判定。
        if crate::tasks::codearts_common::is_needs_relogin_err(&e) {
            IdentityErr {
                msg: "CodeArts 账号凭证已失效，请在「CodeArts 账号管理」重新登录（原 refresh_token 已被使用或拒绝）".to_string(),
                permanent: true,
            }
        } else if crate::tasks::codearts_common::is_transient_err(&e) {
            // 暂态（续期网络抖动/服务端 5xx）：剥掉内部 [codearts-transient]
            // 前缀再透传，保持暂态语义（客户端按可重试错误处理）。
            IdentityErr {
                msg: "CodeArts 凭证续期暂未成功（网络波动或服务繁忙），请稍后重试".to_string(),
                permanent: false,
            }
        } else {
            // 未分类错误原文可能含内部 URL/账号标识——仅落 app_log 供排障，
            // 对外给通用文案（暂态语义，换号重试）；此前把原文透传给网关客户端
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!("[codearts] identity 未分类错误（uid={uid}）: {e}"),
            );
            IdentityErr {
                msg: "CodeArts 凭证解析失败，请稍后重试或检查账号凭证".to_string(),
                permanent: false,
            }
        }
    })?;
    if !creds.is_valid() {
        return Err(IdentityErr {
            msg: "CodeArts AK/SK 为空或失效，请重新登录或录入 AK/SK".into(),
            permanent: true,
        });
    }
    Ok(codearts_sign::identity_from_creds(&creds, uid))
}

/// 发签名请求（ak/sk 已由 identity 校验；签名头逐条 set）：
/// 返回 reader（SSE 行源）或 (status, body) 错误。
///
/// `session_id`：已登记的会话名额句柄。**必须参与签名**（上游按签名覆盖的
/// 头集合校验，改了头不重签直接 401）。带上它这次推理才计入已 busy 的那条
/// 会话，收尾的 idle 才能真正归还并发名额。
fn send_signed_request(
    agent: &ureq::Agent,
    identity: &CodeartsIdentity,
    body: &[u8],
    session_id: Option<&str>,
    affinity: Option<&str>,
) -> Result<Box<dyn std::io::Read + Send>, (u16, String)> {
    let url = chat_url();
    // 会话头先落地再参与签名（顺序不能反：签名覆盖的正是最终发送的头集合）
    let mut extra: Vec<(&str, &str)> = Vec::new();
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        extra.push(("user-session-id", sid));
    }
    // 亲和头独立于名额头：同一对话稳定，换来 prompt cache 命中
    if let Some(aff) = affinity.filter(|s| !s.is_empty()) {
        extra.push(("x-session-affinity", aff));
    }
    let signed = match codearts_sign::sign(identity, "POST", &url, body, &extra) {
        Ok(s) => s,
        Err(e) => return Err((0, format!("CodeArts 请求签名失败: {e}"))),
    };
    let mut req = agent.post(&url);
    req = req.set("Authorization", &signed.authorization);
    req = req.set("x-sdk-date", &signed.x_sdk_date);
    req = req.set("content-type", &signed.content_type);
    // OAuth 临时凭据：security-token / content-sha256 必须逐条发送且与签名一致
    if let Some(st) = &signed.x_security_token {
        req = req.set("x-security-token", st.as_str());
    }
    if let Some(sha) = &signed.x_sdk_content_sha256 {
        req = req.set("x-sdk-content-sha256", sha.as_str());
    }
    req = req.set("accept", "text/event-stream");
    for (k, v) in &signed.extra {
        req = req.set(k.as_str(), v.as_str());
    }
    // 账号级客户端指纹头（不参与签名）：让上游把每个账号识别为独立客户端。
    // 缺少这组头时，同机多账号会被归并为同一调用来源，无法区分。
    for (k, v) in identity.client_headers() {
        req = req.set(k, v.as_str());
    }
    match req.send_bytes(body) {
        Ok(resp) => Ok(Box::new(resp.into_reader())),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Err((code, text))
        }
        Err(e) => Err((502, format!("CodeArts 上游传输错误: {e}"))),
    }
}

/// 分流决策：同号退避 / 换号 / 终态（401/403 恒换号）
///
/// 本机网络故障（断网 / 换网 / DNS 抖动）**必须同号重试且不换号**：同一张
/// 网卡出问题，换账号只是把同一个失败重演一遍，还会白白消耗其他健康账号的
/// 重试预算。退避用阶梯拉长，给网络恢复留时间。
fn retry_decision(status: u16, body: &str, attempt: u32) -> RetryAction {
    if is_local_network_fault(body) {
        // 3 次阶梯（2s / 5s / 10s）覆盖典型换网时长；耗尽后仍换号——若整机
        // 网络长时间不通，换号至少能让池状态反映「全都失败过」而非死盯一个账号
        return if attempt >= 3 {
            RetryAction::SwitchKey
        } else {
            RetryAction::RetrySame {
                delay_ms: [2_000u64, 5_000, 10_000][attempt as usize],
            }
        };
    }
    // 请求级错误（issue #317 审查 Low-1）：护栏拒答等 request_level 族可能以
    // 真实 400/403 状态码出现在 HTTP 层。若不前置，401/403 分支会判 SwitchKey
    // 烧完整池轮换后仍以同码收尾（归因侧正确、不记账，纯浪费预算）。换号
    // 对请求级错误必然重演同一拒绝 → Fatal 即刻终局，Fatal 分支经
    // codearts_failure 归 request_level 透传真实码与原文。
    if request_level_status(body).is_some() {
        return RetryAction::Fatal;
    }
    if status == 401 || status == 403 {
        return RetryAction::SwitchKey;
    }
    retry_plan(status, body, attempt, None)
}

// ==================== CodeArts 错误归因（状态码 + 账号处置）====================

/// 并发会话数超限（码道单账号只给 3 个会话）：瞬时限流，短退避后重试即可，
/// **与账号健康无关**——按 Server 熔断 30 分钟会把整池打进
/// `no_healthy_account`，用户侧表现为「反代一直失败」。
fn is_concurrency_full(text: &str) -> bool {
    text.contains("TM.00001041")
        || text.contains("并发会话数已达上限")
}

/// 并发名额满时的让位冷却（秒）。
///
/// 这是**容量信号**而不是速率信号：名额计数的是「本账号在途会话条数」，
/// 会话一结束名额立刻回吐，可恢复时间尺度是秒级甚至更短。
///
/// 为什么不能沿用 `SoftRate` 的 60s：多账号池上，一次 `1041` 就把该账号冻结
/// 一分钟，池内剩下的账号很快被同一条 `1041` 逐个带走（实测 4 个健康账号在
/// 12 秒内全被打冷，客户端连续重试 5 次全部 429）。60s 的代价是**换号这条路
/// 被自己堵死**——账号冻结着，换回来也用不了。
///
/// 取 3s：足够让本请求换号后不再立刻撞回同一账号，也短到不会让池容量塌陷。
const CONCURRENCY_FULL_COOLDOWN_SECS: i64 = 3;

/// 令牌桶限流（81114 族）在**模型表**上的软提示窗口（秒）。
///
/// 多账号池上一次撞桶不能推断「整个模型都满了」——其余账号的桶可能是空的。
/// 因此它对模型表只落一个短窗：够本请求换号重试，不冻结全池。真正升级为
/// 模型级冷却只在「池内账号轮换全部因限流失败」时发生（见 `run_codearts_stream`
/// 与 `codearts_aggregate_chat` 的耗尽收尾）。
const RATE_LIMIT_SOFT_HINT_SECS: u64 = 3;

/// 上游令牌桶限流（账号级速率上限，如 `InferHub.ModelArts.81114.429`）：
/// 与「并发会话数超限」是两回事——前者是**令牌/分钟速率**被打满，后者是
/// **在途会话条数**超限。两者都是短退避即可的瞬时限流，但归因文案不同，
/// 且限流窗口按分钟重置、会话数上限按会话释放。
///
/// 此前把 `ModelArts.811` / `rate limit` / `too many requests` 一并塞进
/// `is_concurrency_full`，导致上游令牌桶 429 被误报成「并发会话数已达上限」。
fn is_rate_limited(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains("ModelArts.811")
        || text.contains("002002010.429")   // InferHub 限流族（error_msg.type 分 RPM/RPH/TPM/TPD 等）
        || lower.contains("rate limit")
        || lower.contains("too many requests")
}

/// 令牌桶限流的冷却时长（秒）。
///
/// 码道的限流口径是「每分钟令牌上限」（如 `the rate limit is 300000000
/// tokens per minute`）——窗口按**自然分钟**重置，不是固定 60s。固定 60s
/// 有两个问题：
/// ① 冷却可能跨过下一个分钟窗口仍不放行（白等）；
/// ② 也可能刚过窗口就放行，随即再次 429（反复撞）。
///
/// 取「到下一个分钟边界 + 3s 余量」，既不早放行（避免立刻再 429）也不
/// 白等太久（最多多等 63s）。文案未明确分钟粒度时退回固定 60s。
fn rate_limit_cooldown_secs(text: &str) -> i64 {
    let lower = text.to_ascii_lowercase();
    let per_minute = lower.contains("per minute")
        || lower.contains("/min")
        || lower.contains("tokens per minute");
    if !per_minute {
        return 60;
    }
    let now = now_ts();
    // 到下一个自然分钟边界的秒数 + 3s 余量
    let secs_into_minute = now % 60;
    (60 - secs_into_minute) + 3
}

/// 请求级错误：请求本身不合法，换号重试不会变，冷却账号只会缩小可用池 →
/// `ErrKind::None`（不冷却，但透传真实原因）。返回该错误对客户端的状态码
/// （参数错 400 / 模型不可用 404），未命中返回 None。
fn request_level_status(text: &str) -> Option<u16> {
    let lower = text.to_ascii_lowercase();
    // 编程助手护栏拒答（issue #317）：模型以错误帧形式礼貌拒绝非编程提问，
    // 本质是模型的回答——请求级 400，不冷却账号/模型，拒答原文透传客户端
    if is_guardrail_refusal(text) {
        return Some(400);
    }
    // 模型侧不可用（名字不对 / 未注册 / 账号无该模型权益）
    if lower.contains("002002009")
        || lower.contains("model is not registered")
        || lower.contains("4004.200")
        || lower.contains("benefit not found")
    {
        return Some(404);
    }
    // 请求参数本身不合法（含把图发给纯文本模型、内容审核拦截、空 role）
    if text.contains("TM.00001054")
        || text.contains("内容安全")
        || lower.contains("001001005")
        || lower.contains("001001044")     // Message role cannot empty：请求体问题
        || lower.contains("role cannot empty")
        || lower.contains("param is invalid")
        || lower.contains("malformed_json")
        || lower.contains("001001020")
        || lower.contains("not multimodal")
        || text.contains("不支持多模态")
    {
        return Some(400);
    }
    None
}

// ==================== 排队等待口径（对齐 qoder_route）====================

/// 同号排队重试上限（次）。与 Qoder 同值：3 次足够覆盖一次典型排队窗口，
/// 再多只是把预算烧在同一模型上。
const QUEUE_RETRY_LIMIT: u32 = 3;

/// 缺省排队退避（秒）。取 5s 是因为上游官方轮询间隔就是 5s：比这更快地重试
/// 只会给已经繁忙的模型加负担，且拿不到新状态。
const QUEUE_DEFAULT_BACKOFF_SECS: u64 = 5;

/// 排队退避上限（秒）：上游建议值异常大时钳制，避免单个请求把模型锁死过久。
const QUEUE_BACKOFF_MAX_SECS: u64 = 30;

/// 单请求排队总预算（秒）。与 Qoder 同值 45s：即使 3 次都按 30s 上限退避，
/// 实际耗时会先被这个预算截断，保证不突破客户端 60s 读超时（CodeArts 流式
/// keep-alive 15s 会持续续命，但客户端自身队列轮询上限是 30×5s=150s）。
const QUEUE_BUDGET_SECS: u64 = 45;

/// 排队/退避分片等待：长 sleep 切成 ≤500ms 片段逐段睡，每段后检查下行通道
/// 是否关闭——客户端已断连即提前退出，不空等数十秒。
///
/// 返回 false = 已断连（调用方应把请求视为终局直接返回）。非流式路径没有
/// 下行通道可查（handler 返回 Response 前无断连通知），传 None 等同整段 sleep。
fn sleep_in_slices(
    total: Duration,
    tx: Option<&tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>>,
) -> bool {
    let mut left = total;
    while !left.is_zero() {
        let step = left.min(Duration::from_millis(500));
        std::thread::sleep(step);
        left = left.saturating_sub(step);
        if let Some(t) = tx {
            if t.is_closed() {
                return false;
            }
        }
    }
    true
}

/// 排队退避秒数：缺省 5s，钳到 1..=30。
fn queue_backoff_secs(suggested: Option<u64>) -> u64 {
    suggested
        .unwrap_or(QUEUE_DEFAULT_BACKOFF_SECS)
        .clamp(1, QUEUE_BACKOFF_MAX_SECS)
}

/// 排队类业务码：上游明确的「排不上号」信号，**既不是账号故障也不是上游故障**。
///
/// 线上实测（`GET /api/v1/queue/status`）确认排队是该协议的一等公民：
/// `status` 取 `working` / `waiting`，`queue_length` / `queue_position` 给位次
/// （实测 `deepseek-v4.1-flash-1017` 排队 39 位、`openpangu-2.0-pro` 排队 1 位），
/// `message` 下发「您排在第 N 位，建议切换其他模型」+「立即升级」按钮。
/// 推理路径上对应的业务码是 `TM.00001045` / `TM.000010051`（真实客户端把它们与
/// 并发码同组处理）。
///
/// 为什么必须前置：这两个码若落到 `codearts_failure` 的流内兜底（HTTP 200 无
/// 已知码 → `(502, Server)`），会经 `note_failure` 触发账号 30 分钟指数熔断
/// （`pool.rs` 的 Server 分支）——一个纯排队信号把健康账号打死 3 次即不可用。
/// 整码匹配（不是裸 contains）：码后一位不能是数字/字母。
/// `TM.00001045` 与并发码 `TM.00001041` 前缀相近，且 `TM.00001045x` 这类
/// 更长的串不得被误命中；同理 `ModelArts.81011` 不得被 `810110` 等更长码误命中。
fn matches_code_token(text: &str, code: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find(code) {
        let after = &rest[pos + code.len()..];
        if !after.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return true;
        }
        rest = after;
    }
    false
}

fn is_queue_code(text: &str) -> bool {
    matches_code_token(text, "TM.00001045") || matches_code_token(text, "TM.000010051")
}

/// 编程助手护栏拒答族（`InferHub.ModelArts.81011.403`）。
///
/// 模型对不像编程问题的提示词以**错误帧**形式礼貌拒绝（HTTP 200、流内 `code=1`，
/// 文案是「抱歉，我无法提供……作为 AI 编程助手……」）——语义上是模型的回答，
/// 不是服务故障：账号没坏、模型没忙（issue #317）。
///
/// 此前落到 `codearts_failure` 的流内兜底 `(502, Server)` → `note_failure`
/// 双杀：账号 30 分钟指数熔断 + 模型 10→20→40s 冷却；下一轮撞模型冷却早退
/// 回 429。Agent 类负载（经 New API 的各种 Agent）提示词容易触发护栏，一次
/// 拒答连锁打掉健康账号——表现为「账号全可用、大部分请求报错」。
///
/// 归为请求级 400（`ErrKind::None`）：不熔断账号、不冻结模型，拒答原文透传
/// 客户端（它本质是模型的回答，客户端自行决定如何处理）。整码边界匹配，
/// 与限流族 `ModelArts.811` 天然区分（`81011` 不含 `811` 子串）。
fn is_guardrail_refusal(text: &str) -> bool {
    matches_code_token(text, "ModelArts.81011")
}

/// 本机网络故障（断网 / 换网 / DNS 抖动 / 连接被重置）识别。
///
/// **这类失败与账号、模型都无关**：换账号无用（同一张网卡），冷却模型更无意义
/// （上游根本没收不到请求）。此前它落到 `codearts_failure` 的 5xx 分支 →
/// `ErrKind::Server` → 账号 30 分钟指数熔断 + 模型渐进冷却，于是网络恢复后
/// 客户端每次重试都撞 `model_cooldown`，表现成「网关跟着网络一起挂掉」。
///
/// 判定依据是 `ureq` 传输层错误的 Display 文本（建连失败 / 读写中断 / DNS），
/// 以及流内掐断哨兵。**不含裸 `timeout` 关键词**：上游 APIG 的
/// `APIG.0203 Backend timeout` 是网关层后端超时、属真实上游故障，必须仍按
/// Server 熔断（否则真故障永不被熔断，池会一直重试已知坏掉的上游）。
fn is_local_network_fault(text: &str) -> bool {
    // 上游业务码优先排除：它们是上游明确答复，不是本机传输失败
    if text.contains("APIG.") || text.contains("InferHub.") || text.contains("ModelArts.") {
        return false;
    }
    let m = text.to_ascii_lowercase();
    // 网关自造的传输层错误前缀（send_signed_request 的 Err(e) 分支）
    text.contains("上游传输错误")
        // 流内掐断哨兵：transport cut: <io::Error Display>
        || m.contains("transport cut")
        // 建连 / DNS / 连接生命周期类
        || m.contains("connection refused")
        || m.contains("connection reset")
        || m.contains("connection aborted")
        || m.contains("connection closed")
        || m.contains("broken pipe")
        || m.contains("network is unreachable")
        || m.contains("no route to host")
        || m.contains("host unreachable")
        || m.contains("dns error")
        || m.contains("failed to lookup")
        || m.contains("name or service not known")
        || m.contains("temporary failure in name resolution")
        // ureq 传输层超时（非上游业务码）：建连/读写超时
        || m.contains("network error")
        || m.contains("timed out")
        // TLS/传输层。http2 收窄为具体 h2 故障形态（L1 修复）：裸 "http2" 会把
        // 上游错误回显里带协议名的业务错误（如 "http2 gateway 5xx"）误归本机
        // 网络故障——该分类不冷却账号且直接 503 终局，等于逃逸熔断与换号
        || m.contains("tls error")
        || m.contains("unexpected eof")
        || m.contains("rst_stream")
        || m.contains("rst stream")
        || m.contains("goaway")
        || m.contains("http2 error")
        || m.contains("http2 connection")
        || m.contains("http2 stream")
        || m.contains("http2 protocol")
        || m.contains("h2 error")
}

/// CodeArts 上游失败 → (对客户端的状态码, 账号处置分类)。
///
/// `status` 是上游 HTTP 状态码（流内错误帧传 200，真实码在文本里）。
/// 归因顺序即优先级：排队码先于一切、并发上限先于通用 5xx、请求级错误先于
/// 通用 4xx——否则这几类都会被兜底口径吃掉，误熔断账号。
pub(crate) fn codearts_failure(status: u16, text: &str) -> (u16, ErrKind) {
    // 本机网络故障优先于一切：它既不是账号问题也不是上游问题，账号与模型
    // 都不该被记一笔。回 503（可重试语义），客户端退避后重试即可自愈。
    // 必须前置——否则会被下面 5xx 分支吃成 Server 熔断 30 分钟。
    if is_local_network_fault(text) {
        return (503, ErrKind::None);
    }
    if is_queue_code(text) {
        // 排队：换号无意义（排队按模型算，换账号仍在同一队），但**不能碰账号**。
        // ErrKind::None = 不冷却不熔断；429 让客户端按退避重试。
        return (429, ErrKind::None);
    }
    if is_concurrency_full(text) {
        // 并发名额满 = 容量信号，不是速率信号：独立归因（kind 仍为 SoftRate，
        // 因为它确实要短暂让位，但冷却时长由 CONCURRENCY_FULL_COOLDOWN_SECS
        // 决定，见 note_failure）。绝不能让 rate_limit_cooldown_secs 的分钟级
        // 窗口吃掉它。
        return (429, ErrKind::SoftRate);
    }
    if is_rate_limited(text) {
        // 上游令牌桶限流：账号级短冷却（SoftRate）+ 429 回客户端。
        // 不按 Server 熔断——限流窗口过后账号即可用，熔断 30 分钟会把整池打死。
        return (429, ErrKind::SoftRate);
    }
    if let Some(s) = request_level_status(text) {
        // 模型/参数侧问题而非账号问题，不冷却
        return (s, ErrKind::None);
    }
    match status {
        // 凭据失效：APIG 签名/STS 令牌问题，换号（由 note_error 记 SessionDead）
        401 | 403 => (status, ErrKind::SessionDead),
        // 429 未带可识别文案：仍按短冷却限流处理（账号级速率上限），
        // 不能落到 4xx 兜底（ErrKind::None = 不冷却）——不冷却会让限流账号
        // 持续被选中并反复 429。
        429 => (429, ErrKind::SoftRate),
        s if s >= 500 => (s, ErrKind::Server),
        // 其余 4xx 属于客户端请求，账号不动
        s if s >= 400 => (s, ErrKind::None),
        // 流内错误帧（HTTP 200）未命中任何已知码：上游确实异常，按 Server
        // 熔断与其余池口径一致（连续 3 次才触发，不会单次打死账号）
        _ => (502, ErrKind::Server),
    }
}

// ==================== 模型级冷却（对齐 wb_route / qoder_route）====================

/// CodeArts 专属模型级冷却表：model → (冷却截止, 连续失败次数)。
///
/// **必须独立于 `state.model_cooldowns`（WB 池表）**：CodeArts 与 Buddy/Qoder
/// 存在同名模型（如 deepseek-v4.1-flash），共用裸 model 键会串池污染——
/// 一方模型的失败会让另一方的 `pool_health` 误判 ModelCooldown 而回退，
/// 违反 §3.1 失败域隔离（wb / buddy_ai 拆两张表正是为此）。
/// 照 Qoder 用进程级 OnceLock（最小改动，不动 ApiSharedState 的 N 处构造）。
static CODEARTS_MODEL_COOLDOWNS: OnceLock<Mutex<HashMap<String, (Instant, u32)>>> = OnceLock::new();

fn codearts_cooldown_map() -> &'static Mutex<HashMap<String, (Instant, u32)>> {
    CODEARTS_MODEL_COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 记录模型级失败：渐进退避 10→20→40s（封顶 40s），成功请求后清除。
///
/// 窗口未过期 = 同一次失败片段内的换号，不递增（对齐 qoder 片段计数）；
/// 已过期才视为新一轮失败，退避翻倍。单模型故障只降权该模型，让 dispatch
/// 的 pool_health 快速回退到其他池/模型，不每请求硬打已知故障的模型。
fn note_model_failure(model: &str) {
    let mut map = codearts_cooldown_map().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.entry(model.to_string())
        .and_modify(|(until, fails)| {
            if now >= *until {
                // 窗口已过期 = 新失败片段 → 递增并设新窗口；未过期 = 同片段换号，
                // 维持原截止时刻不后延（防持续失败把窗口无限滑动）
                *fails = fails.saturating_add(1);
                // saturating_sub 防下溢：note_model_busy 写的条目 fails=0
                // （繁忙不计入失败计数），此处减 1 会下溢 panic
                *until = now + Duration::from_secs(10u64 << (*fails).saturating_sub(1).min(2));
            }
        })
        .or_insert_with(|| (now + Duration::from_secs(10), 1));
}

/// 模型冷却剩余秒数（None = 无冷却 / 已过期）。dispatch pool_health 预检调用。
/// 键为裸 model 名（= dispatch 的 sources.codearts），与执行层记账同键。
pub fn model_cooling_remaining_secs(model: &str) -> Option<u64> {
    let map = codearts_cooldown_map().lock().unwrap_or_else(|e| e.into_inner());
    let (until, _) = map.get(model)?;
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() { None } else { Some(left.as_secs()) }
}

/// 请求成功后清除模型冷却：连续失败计数随条目一并清除，恢复从基准起步。
fn clear_model_failure(model: &str) {
    codearts_cooldown_map().lock().unwrap_or_else(|e| e.into_inner()).remove(model);
}

/// 模型级「繁忙」：上游限流/排队族，**按模型核算而非按账号**。
///
/// 线上实测与日志双重佐证它不该只罚账号：
/// - `queue/status` 实测排队按模型区分（同刻 `deepseek-v4.1-flash` = working，
///   `deepseek-v4.1-flash-1017` = 排队 39 位），说明「忙」是模型属性；
/// - 两次 81114 事件里，**窗口内零请求的账号也在几秒后被同一个 81114 命中**
///   （22:26 事件 82 万 token 的账号先撞、0 请求账号 5s 后跟随；13:06 事件反向），
///   而用量仅占宣称 3 亿 TPM 的 0.23%~0.27%，单账号不可能打满。
///
/// 因此：账号侧保留既有 SoftRate 短冷却（不动 `codearts_failure` 的契约，
/// 既有的并发上限/令牌桶归因测试因此不受影响），**另外**记一笔模型冷却，
/// 让 dispatch 的 `model_cooling_remaining_secs` 预检在下一个请求就快速挡掉，
/// 而不是逐账号把整池打冷再回 `pool_cooling`。
fn is_model_busy(text: &str) -> bool {
    is_queue_code(text) || is_rate_limited(text)
}

/// 模型级繁忙冷却：取「既有窗口」与「本次建议」的较大者，绝不缩短既有窗口。
///
/// 与 [`note_model_failure`] 共用同一张表（`CODEARTS_MODEL_COOLDOWNS`），
/// 但语义不同：这里是上游明示的繁忙时长，不是失败计数驱动的渐进退避。
fn note_model_busy(model: &str, secs: u64) {
    let secs = secs.clamp(1, QUEUE_BACKOFF_MAX_SECS);
    let mut map = codearts_cooldown_map().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let until = now + Duration::from_secs(secs);
    map.entry(model.to_string())
        // fails 保持原值：繁忙不计入「连续失败」计数，避免与 Server 渐进退避
        // 的 10→20→40s 语义混在一起（`note_model_failure` 依赖 fails 递增）
        .and_modify(|(cur, _)| {
            if until > *cur {
                *cur = until;
            }
        })
        .or_insert_with(|| (until, 0));
}

/// 池耗尽时的限流升级：仅当本次轮换中确有账号因令牌桶限流失败，才把 81114
/// 从「短窗软提示」升级为「全局模型冷却」。
///
/// 单次撞桶不足以判模型满（多账号池其余账号的桶可能是空的），但**池内轮换
/// 全部因限流失败**就足以判定这是模型/租户级现象 —— 此时才冻结模型，让
/// dispatch 预检在下一个请求直接回退到其他池，而不是每请求把整池再打一遍。
///
/// `rate_limited_hits`：本轮因 `is_rate_limited` 失败且非排队的账号次数。
fn escalate_rate_limit_if_exhausted(model: &str, rate_limited_hits: u32) {
    if rate_limited_hits == 0 {
        return;
    }
    note_model_busy(model, QUEUE_BACKOFF_MAX_SECS);
}

/// 池耗尽收尾的可观测明细：本轮试过哪些账号、各自最后一次失败是什么。
///
/// 此前耗尽行只上报 `last_err`（最后一条上游原文），日志里看着像单个账号的
/// 上游错误，实际是「整池轮换耗尽」——恰是最需要定位的时刻却定位不到。
fn tried_note(attempted: &[String]) -> String {
    if attempted.is_empty() {
        return String::new();
    }
    format!(" tried_accounts={}/{}", attempted.len(), attempted.join(","))
}

/// 按归因结果记账：账号级冷却 + 模型级冷却（Server 渐进 / 模型繁忙短窗）。
/// 集中一处，避免流内错误/HTTP 错误/聚合三条路径口径漂移。
///
/// `upstream_text`：上游错误原文，用于按信号粒度算冷却时长（令牌桶按分钟
/// 窗口重置、并发名额按会话释放）。None = 走该错误类的默认时长。
fn note_failure(
    state: &ApiSharedState,
    model: &str,
    uid: &str,
    kind: ErrKind,
    upstream_text: Option<&str>,
) {
    // 并发名额满：**容量信号**，绝不当速率信号处理。
    // 不写模型表（名额是账号属性，同模型换个账号就有名额），账号侧只做极短
    // 让位冷却——冻结一分钟会让换号这条路失效，多账号池会在十几秒内被同一条
    // 1041 逐个打冷。
    let concurrency_full = upstream_text.is_some_and(is_concurrency_full);
    if concurrency_full {
        // note_error_short（2026-12-01 审查修复）：3s 让位此前经 note_error_until
        // 被 clamp_unfreeze 的 60s 下限静默钳成 60s——秒级容量信号被当分钟级
        // 限流处置，多账号池十几秒内被同一条 1041 逐个打冷、换号路失效（老
        // 事故复发；既有回归只锁了常量，没锁生效时长）
        state
            .codearts_pool
            .note_error_short(uid, ErrKind::SoftRate, CONCURRENCY_FULL_COOLDOWN_SECS);
        return;
    }
    // 模型繁忙（排队/限流族）：无论账号侧怎么处置，都要记一笔模型冷却——
    // 它是模型属性，换账号不会好转。放在账号处置之前，保证 ErrKind::None
    // （排队码不走账号冷却）也能落到模型表。
    //
    // 81114（共享令牌桶）与纯排队码的差别：前者在**多账号**池上未必是模型
    // 属性——一次撞桶不代表其余账号的桶也满了。故它对模型表只做**短窗软提示**
    // （换号重试的时间预算），真正升级为全局模型冷却由池耗尽时统一判定。
    if let Some(text) = upstream_text {
        if is_model_busy(text) {
            let secs = if is_rate_limited(text) && !is_queue_code(text) {
                RATE_LIMIT_SOFT_HINT_SECS
            } else {
                rate_limit_cooldown_secs(text).max(1) as u64
            };
            note_model_busy(model, secs);
        }
    }
    if kind == ErrKind::None {
        return;
    }
    if kind == ErrKind::SoftRate {
        // 令牌桶限流冷却时长按上游文案粒度算（按分钟窗口重置）；无文案用默认 60s
        let secs = upstream_text.map(rate_limit_cooldown_secs).unwrap_or(60);
        state.codearts_pool.note_error_until(
            uid,
            kind,
            Some(now_ts() + secs.max(1)),
        );
    } else {
        state.codearts_pool.note_error(uid, kind);
    }
    // 只有 Server（上游 5xx / 未知流内帧）是模型/上游故障：账号级
    // （401/429/并发名额）与请求级（400 参数/role）都不该冷却模型
    if kind == ErrKind::Server {
        note_model_failure(model);
    }
}


// ==================== 慢请求竞速对冲（对齐 wb_route::race_first_byte）====================

/// 对冲账号的上下文租约：在途计数 + CodeArts 会话名额（后者是码道独有）。
/// 构造即登记（计数 +1 + heartbeat busy），Drop 即归还（计数 -1 + idle）——
/// 建连失败（闭包内 `?` 提前返回）、双败、竞速胜出移交后 settle 三条路径都
/// 恰好释放一次（对齐 wb_route::HedgeLease 的 P0 泄漏修复模式）。
struct CodeArtsHedgeLease {
    uid: String,
    counter: Arc<std::sync::atomic::AtomicU32>,
    /// 对冲请求的会话名额；竞速败者路径随租约立即 idle 注销，接管路径被
    /// settle 取出移交调用方持有到流结束（流中保持 busy 登记，推理完成才 idle——
    /// 此前 settle 无条件 Drop 会给正在流式输出中的会话提前注销名额）
    slot: Option<SessionSlot>,
}

impl Drop for CodeArtsHedgeLease {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 竞速胜者：生效 uid + 行源 + 对冲租约 + 败者标记
struct CodeArtsRaceWin {
    lines: Box<dyn Iterator<Item = String> + Send>,
    uid: String,
    hedge: Option<CodeArtsHedgeLease>,
    primary_failed: bool,
    hedge_failed: bool,
    read_slot: wb_upstream::ReadErrSlot,
}

/// 首字竞速（阈值 0 关闭 = 与纯首字超时语义一致）。
///
/// 与 WB 的关键差异：对冲请求必须**独立登记会话名额**（SessionSlot），否则
/// 上游按无主会话处理、名额只靠超时回收，几轮就撞 TM.00001041。affinity
/// 沿用主请求的值保 prompt cache；session_id 必须独立（idle 是注销语义）。
#[allow(clippy::too_many_arguments)]
fn race_codearts_first_byte(
    state: &Arc<ApiSharedState>,
    primary_uid: &str,
    body: &[u8],
    affinity: &str,
    reader: Box<dyn std::io::Read + Send>,
    hedge_ms: u64,
) -> Result<CodeArtsRaceWin, ()> {
    if hedge_ms == 0 || body.len() > super::routes::HEDGE_SKIP_BODY_BYTES {
        let read_slot = wb_upstream::new_read_err_slot();
        return wb_upstream::lines_with_first_byte_timeout_tracked(reader, read_slot.clone())
            .map_err(|_| ()) // CodeArts 无 TTFT 降级：Timeout/Dead 均按原故障语义
            .map(|lines| CodeArtsRaceWin {
                lines,
                uid: primary_uid.to_string(),
                hedge: None,
                primary_failed: false,
                hedge_failed: false,
                read_slot,
            });
    }
    let state2 = state.clone();
    let body2 = body.to_vec();
    let affinity2 = affinity.to_string();
    let data_dir2 = state.data_dir.clone();
    let spawn_backup = move || -> Option<(Box<dyn std::io::Read + Send>, CodeArtsHedgeLease)> {
        // 取第二账号（主账号在 inflight 中，pick_excluding 自然排除）
        let picked = match state2.codearts_pool.pick_excluding_constrained(
            &[primary_uid.to_string()].into_iter().collect(), None, None,
        ) {
            Some(p) => p,
            None => {
                // 无第二候选：对标 [SCHED] 落一行，避免「对冲没发生」完全不可见
                state2.logger.log_sched_event(&format!(
                    "hedge_skip primary={} reason=no_second_account", primary_uid
                ));
                return None;
            }
        };
        // 并发名额复核（TOCTOU 收紧）：取号快照到此刻可能已有别的请求占满名额。
        // 不复核就 fetch_add 会直接突破上游硬上限（每账号 3 个），换来一条
        // TM.00001041 反而更糟——拒绝本次对冲，退回主请求纯首字超时路径。
        let limit = state2.codearts_pool.concurrency_limit();
        let counter = state2.codearts_pool.inflight_handle(&picked.uid);
        let inflight = counter.load(std::sync::atomic::Ordering::Relaxed);
        if limit > 0 && inflight >= limit {
            state2.logger.log_sched_event(&format!(
                "hedge_skip primary={} hedge={} reason=hedge_busy inflight={inflight} limit={limit}",
                primary_uid, picked.uid
            ));
            return None;
        }
        // 对冲账号的 AK/SK 按 uid 重新解析（不能复用主账号的 identity）；
        // 解析失败直接放弃对冲（Err(..) 也按 None 处理：对冲本就是可选增益）
        let hedge_identity = identity_of(&state2, &picked.uid).ok()?;
        // 会话名额：对冲独有，绝不复用主请求的 session_id
        let slot = SessionSlot::acquire(&hedge_identity, &data_dir2)?;
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // 构造即登记：建连失败随闭包局部租约 Drop（计数 -1 + slot idle）。
        // 此前租约在 send 成功后才构造，`?` 早退路径 fetch_add 无对应 fetch_sub，
        // 上游抖动期间每次对冲建连失败都给该账号永久 +1 在途计数（静默缩池）。
        let lease = CodeArtsHedgeLease {
            uid: picked.uid,
            counter,
            slot: Some(slot),
        };
        let reader = send_signed_request(
            &codearts_agent(), &hedge_identity, &body2, lease.slot.as_ref().map(|s| s.id()), Some(&affinity2),
        )
        .ok()?;
        state2.logger.log_sched_event(&format!(
            "hedge_spawn primary={} hedge={}", primary_uid, lease.uid
        ));
        Some((reader, lease))
    };
    let out = wb_upstream::lines_with_first_byte_hedged(reader, hedge_ms, spawn_backup)
        .map_err(|_| ())?;
    Ok(CodeArtsRaceWin {
        lines: out.lines,
        uid: if out.takeover {
            out.hedge.as_ref().map(|l| l.uid.clone()).unwrap_or_else(|| primary_uid.to_string())
        } else {
            primary_uid.to_string()
        },
        hedge: out.hedge,
        primary_failed: out.primary_failed,
        hedge_failed: out.hedge_failed,
        read_slot: out.read_slot,
    })
}

/// 竞速收尾：败者补记错误（primary_failed/hedge_failed），对冲租约释放，
/// 接管时把 in-flight guard 重绑到对冲账号（主账号 -1、对冲账号 +1，流计数随流
/// 存续——此前不重绑，胜者整段流式期间在途欠计数、并发上限对其失效）。接管路径
/// 把对冲会话名额交还调用方持有到流结束（流中 busy，完成才 idle）；败者路径名额
/// 立即 idle 注销。返回 (guard, 生效 uid, 是否接管, 接管时存活的对冲名额)。
fn settle_codearts_hedge(
    state: &Arc<ApiSharedState>,
    win: &mut CodeArtsRaceWin,
    primary_uid: &str,
    mut guard: InflightGuard,
) -> (InflightGuard, String, bool, Option<SessionSlot>) {
    let effective_uid = win.uid.clone();
    let takeover = effective_uid != primary_uid;
    if win.primary_failed {
        state.codearts_pool.note_error(primary_uid, ErrKind::Server);
    }
    if win.hedge_failed {
        if let Some(lease) = win.hedge.as_ref() {
            state.codearts_pool.note_error(&lease.uid, ErrKind::Server);
        }
    }
    // take 移交所有权：接管先重绑流计数再释放租约（竞速窗口计数 -1 恰好一次）。
    // 字段逐个取出（lease 实现 Drop 不能整体解构 move）：uid/counter/slot 拿走后
    // 剩空壳 Drop 只做 counter 减一——与接管路径语义一致（重绑后由 bind_account
    // 侧持有计数），败者路径 slot 随作用域 Drop 注销名额
    let Some(mut lease) = win.hedge.take() else {
        return (guard, effective_uid, takeover, None);
    };
    let hedge_uid = lease.uid.clone();
    let counter = lease.counter.clone();
    let slot = lease.slot.take();
    drop(lease);
    if takeover {
        state.logger.log_sched_event(&format!(
            "hedge_takeover primary={} hedge={}", primary_uid, hedge_uid
        ));
        guard = guard.bind_account(counter);
        (guard, effective_uid, true, slot)
    } else {
        state.logger.log_sched_event(&format!(
            "hedge_lost primary={} hedge={}", primary_uid, hedge_uid
        ));
        // 败者：会话名额立即 idle 注销（Drop slot）
        (guard, effective_uid, false, None)
    }
}

/// 请求阶段（观测口径）
fn stage_of(peek: &Value) -> &'static str {
    let tools = peek.get("tools").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    if tools > 0 { "tool" } else { "main" }
}

/// 末条 user 消息截断（日志/流水预览）
fn preview_of(peek: &Value) -> String {
    let text = peek
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("user")))
        .and_then(|m| m.get("content").and_then(Value::as_str))
        .unwrap_or("");
    text.chars().take(120).collect()
}

fn set_last_error(state: &ApiSharedState, msg: String) {
    *safe_lock(&state.last_error) = Some(msg);
}

fn internal_error_response() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(Body::from("{\"error\":{\"message\":\"internal error\"}}"))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// CodeArts 流式对话（routes.rs 各协议端点 TargetPool::CodeArts 分支调用）。
/// 签名与 qoder_route::qoder_stream_chat 完全一致（encoded/fallback 仅透传，
/// CodeArts 自身不消费编码工具名；fallback 未接线，保留参数以统一签名）。
#[allow(clippy::too_many_arguments)]
pub fn codearts_stream_chat(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    start_ts: Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
    encoded: HashSet<String>,
    fallback: Vec<super::dispatch::PoolCandidate>,
) -> Response {
    let _ = (&encoded, &fallback); // 精简版暂不消费，保留签名统一
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    super::stream_runtime().spawn_blocking(move || {
        let chat_id = chat_id_for(proto);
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
        run_codearts_stream(&state, &body_vec, &model, proto, &key_id, &chat_id, &tx, start_ts, guard);
    });
    let stream = ReceiverStream::new(rx);
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| internal_error_response())
}

/// 流式执行核心
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_codearts_stream(
    state: &Arc<ApiSharedState>,
    body_vec: &[u8],
    model: &str,
    proto: Protocol,
    key_id: &str,
    chat_id: &str,
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    start_ts: Instant,
    mut guard: InflightGuard,
) {
    let key_name = super::api_keys::key_name_for(&state.data_dir, key_id);
    let peek = parse_body_once(body_vec);
    let _stage = stage_of(&peek);
    let preview = preview_of(&peek);
    let session_ctx = super::usage::CodeartsSessionCtx {
        request_id: uuid::Uuid::new_v4().to_string(),
        session_id: String::new(),
        ts: chrono::Local::now().timestamp(),
        preview: preview.clone(),
    };
    // 目录条目（upstream_key/model_id）：调度命中后目录刷新导致条目消失按 404 透传
    let Some((upstream_key, model_id)) = crate::tasks::codearts_catalog::resolve(model) else {
        let msg = format!("model {model} not in CodeArts catalog");
        state.logger.log_request("codearts", "POST", proto.log_path(), model, true, 404, "-",
            start_ts.elapsed().as_millis() as u64, &key_name, "", Some(&msg));
        send_stream_error(tx, proto, 404, &msg);
        return;
    };
    let core = peek.clone();
    let prepared = rebuild_body(&core, &model_id, &upstream_key);
    // 对话亲和 id：同一对话多轮稳定（prompt cache 命中），与名额 id 解耦
    let affinity = affinity_of(&core);
    let (allowed, dedicated) = super::api_keys::constraints_for(&state.data_dir, key_id)
        .and_then(|k| k.pool_constraints("codearts"))
        .map_or((None, None), |c| (c.allowed, c.dedicated));
    // 会话粘性（对齐 WB/Qoder）：同一对话绑定到同一账号，保住上游 prompt cache。
    // 与 affinity_of（x-session-affinity 头）正交：前者是本地账号绑定，后者是
    // 上游会话亲和头。开关默认关，字段/命名空间/TTL 均已就绪，纯接线。
    let sticky_key = SessionKey::from_body(&core);
    let sticky_uid: Option<(String, bool)> = if state
        .codearts_sticky_enabled
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        state.codearts_sticky.resolve(&sticky_key, now_ts()).and_then(|b| {
            // 子 Key 白名单不含绑定账号 → 忽略粘性
            if allowed.as_ref().is_some_and(|a| !a.contains(&b.uid)) {
                return None;
            }
            // 账号仍在池中且可选才沿用（账号被删/冷却则忽略）；explicit 一并
            // 透传给 pick_sticky_yield（显式绑定不让位，与 Trae 池口径一致）
            state.codearts_pool.pick_by_uid(&b.uid, false).map(|_| (b.uid, b.explicit))
        })
    } else {
        None
    };
    let mut tried: HashSet<String> = HashSet::new();
    // 汇总账：本轮轮换实际失败过的账号名（耗尽日志用，见 tried_note）
    let mut attempted: Vec<String> = Vec::new();
    // 本轮因令牌桶限流（81114 族，非排队）失败的账号次数——池耗尽时才据此
    // 把「短窗软提示」升级为「全局模型冷却」
    let mut rate_limited_hits: u32 = 0;
    // 每账号同号重试计数（retry_plan 的 attempt 入参，控制退避轮次上限）
    let mut attempts: HashMap<String, u32> = HashMap::new();
    let mut last_err = String::from("CodeArts 池无可用账号");
    // 轮换耗尽时的对客户端状态码：优先透传上游真实归因（并发上限 429 /
    // 请求级 400-404），未记录过具体错误才回落 503「池无可用账号」。
    // 修复前一律 503，客户端把瞬时限流当成网关故障无限重试同一条请求。
    let mut exhausted_status: i64 = 503;
    loop {
        // 首轮优先粘性账号（busy 自动让位并记录 [SCHED]），其后按常规调度
        let picked = if tried.is_empty() {
            sticky_uid.as_ref().and_then(|(uid, explicit)| {
                state.codearts_pool.pick_sticky_yield(uid, allowed.as_ref(), false, *explicit).map(|(p, ev)| {
                    if let Some(ev) = ev {
                        state.logger.log_sched_event(&ev);
                    }
                    p
                })
            })
        } else {
            None
        }
        .or_else(|| state.codearts_pool.pick_excluding_constrained(
            &tried, allowed.as_ref(), dedicated.as_deref(),
        ));
        let Some(picked) = picked else {
            // 池耗尽：此前只上报 last_err（最后一条上游原文），日志看着像单个
            // 账号的上游错误，实际是「整池轮换耗尽」——最需要定位的时刻反而
            // 定位不到。补上本轮真正试过的账号名。
            let detail = format!("{last_err}{}", tried_note(&attempted));
            escalate_rate_limit_if_exhausted(model, rate_limited_hits);
            state.record_usage_codearts(model, "-", key_id, false, true,
                start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
            state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                exhausted_status as u16, "-", start_ts.elapsed().as_millis() as u64,
                &key_name, "", Some(&detail));
            send_stream_error(tx, proto, exhausted_status, &detail);
            return;
        };
        tried.insert(picked.uid.clone());
        // F-77 账号在途绑定（CAS 复核并发上限）。
        //
        // CodeArts **不做 over_limit 无条件放行**：上游每账号硬性只给 3 个会话
        // 名额，超配会直接换来一条 `TM.00001041`，比本地拒绝更糟（还会连带
        // 惩罚账号）。故 busy 全满时由 CAS 一律拒绝，交外层换号或耗尽收尾。
        {
            let acct = state.codearts_pool.inflight_handle(&picked.uid);
            if !guard.bind_account_cas(acct, state.codearts_pool.concurrency_limit()) {
                continue;
            }
        }
        // 模型级冷却早退（对齐 qoder_route）：模型已被判定繁忙/故障时，不再
        // 逐账号把整池硬打一遍。dispatch 预检通常已经挡住，但执行期跨池移交与
        // 并发请求仍可能进到这里——每次硬打都要付一次上游往返 + 会话名额，
        // 换号对模型级现象也无效。
        if let Some(remain) = model_cooling_remaining_secs(model) {
            let msg = format!(
                "upstream 429 error: model {model} cooling down, retry after {remain}s（模型级繁忙/故障冷却中，换号无效）"
            );
            state.record_usage_codearts(model, "-", key_id, false, true,
                start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
            state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                429, "-", start_ts.elapsed().as_millis() as u64, &key_name, "",
                Some(&format!("{msg}{}", tried_note(&attempted))));
            send_stream_error(tx, proto, 429, &msg);
            return;
        }
        let identity = match identity_of(state, &picked.uid) {
            Ok(id) => id,
            Err(e) => {
                // 分类结论在 identity_of 内定格（改写文案前）：暂态（vault 抖动/
                // 续期网络错误）不标记账号永久失效，仅换号重试；凭证解析永久失败
                // 才记 SessionDead，避免一次抖动禁用健康账号
                if e.permanent {
                    state.codearts_pool.note_error(&picked.uid, ErrKind::SessionDead);
                    // 账号永久失效：解绑会话粘性，让后续请求改选其他账号
                    if state.codearts_sticky_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                        state.codearts_sticky.unbind_uid(&picked.uid);
                        state.codearts_sticky.save(&state.data_dir);
                    }
                }
                last_err = e.msg;
                attempted.push(state.codearts_pool.name_of(&picked.uid));
                continue;
            }
        };
        // 登记会话名额（RAII：本循环迭代结束时自动 idle 注销）。
        // 必须在取号之后、发请求之前——名额是**按账号**算的。
        // 声明为 mut：排队等待期间必须先归还名额（drop）再睡，醒来重新登记。
        let mut slot = SessionSlot::acquire(&identity, &state.data_dir);
        // 本账号本轮已排队重试次数（与 attempts 的 HTTP 层退避计数独立）
        let mut queue_same: u32 = 0;
        // 排队总预算：从本轮首次进入排队等待起算，超预算即收尾回 429
        let mut queue_deadline: Option<Instant> = None;
        let reader0 = match send_signed_request(&codearts_agent(), &identity, &prepared,
            slot.as_ref().map(|s| s.id()), Some(&affinity)) {
            Err((status, resp_body)) => {
                // 同号重试计数：retry_plan 以 attempt 递增判断「退避是否耗尽」，
                // 恒传 0 会让 429/503 永远返回 RetrySame（要么死循环，要么因
                // 账号已进 tried 而假重试 → 直接退化成池耗尽 503）
                let attempt = attempts.entry(picked.uid.clone()).or_insert(0);
                match retry_decision(status, &resp_body, *attempt) {
                    RetryAction::RetrySame { delay_ms } => {
                        *attempt += 1;
                        // 先归还上游会话名额再退避入睡（对齐下方排队路径的 drop(slot.take())）：
                        // 名额每账号仅 3 个，握着睡等于替上游占着并发槽，还会把同账号
                        // 其他请求挤成 TM.00001041
                        drop(slot.take());
                        std::thread::sleep(Duration::from_millis(delay_ms.min(60_000)));
                        // 不在此处重新登记名额（对齐聚合路径）：循环顶部会 acquire，
                        // 此处多取一次 = 每次退避多做 busy→idle 两次心跳且瞬时多占
                        // 一个并发名额
                        // 同号重试：把账号移出 tried 才可能被再次选中
                        tried.remove(&picked.uid);
                        continue;
                    }
                    RetryAction::SwitchKey => {
                        let (client_status, kind) = codearts_failure(status, &resp_body);
                        // 本机网络故障：同号阶梯退避 3 次仍未通，说明断的确实是
                        // 本机网络。此时遍历池内其余账号毫无意义（同一张网卡），
                        // 只会让用户干等「池内每个账号各试 3 次」，且掩盖真实原因。
                        // 直接以 503 + 明确文案终止，客户端网络恢复后重试即可。
                        if is_local_network_fault(&resp_body) {
                            let msg = format!(
                                "upstream 503 error: 本机网络不可达（断网/换网/DNS 抖动），非账号或上游故障；\
                                 网络恢复后重试即可（{status}）");
                            state.record_usage_codearts(model, &picked.uid, key_id, false, true,
                                start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                            state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                                client_status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                &key_name, &state.codearts_pool.name_of(&picked.uid), Some(&msg));
                            set_last_error(state, format!("codearts uid={} model={} 本机网络故障: {}",
                                picked.uid, model, resp_body.chars().take(200).collect::<String>()));
                            send_stream_error(tx, proto, client_status as i64, &msg);
                            return;
                        }
                        // 并发名额满：先补一次 idle 回收再换号。上游名额只按超时
                        // 回收，本地任何一次漏发的 idle 都会长期吃槽位，表现出来
                        // 就是「这个账号没在跑请求却一直 1041」。
                        if is_concurrency_full(&resp_body) {
                            if let Some(s) = slot.take() {
                                s.reclaim();
                            }
                        }
                        if is_rate_limited(&resp_body) && !is_queue_code(&resp_body) {
                            rate_limited_hits = rate_limited_hits.saturating_add(1);
                        }
                        note_failure(state, model, &picked.uid, kind, Some(&resp_body));
                        let msg = format!("upstream status={status}");
                        attempted.push(state.codearts_pool.name_of(&picked.uid));
                        set_last_error(state, format!("codearts uid={} model={} status={} body={}",
                            picked.uid, model, status, resp_body.chars().take(200).collect::<String>()));
                        state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                            status, &picked.uid, start_ts.elapsed().as_millis() as u64, &key_name,
                            &state.codearts_pool.name_of(&picked.uid), Some(&msg));
                        exhausted_status = client_status as i64;
                        last_err = msg;
                        continue;
                    }
                    RetryAction::Fatal => {
                        // 终态：请求级错误（参数/模型/审核）换号无意义，也不冷却账号
                        let (client_status, kind) = codearts_failure(status, &resp_body);
                        note_failure(state, model, &picked.uid, kind, Some(&resp_body));
                        let msg = format!("upstream {status} error: {}",
                            resp_body.chars().take(300).collect::<String>());
                        state.record_usage_codearts(model, &picked.uid, key_id, false, true,
                            start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                        state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                            client_status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                            &key_name, &state.codearts_pool.name_of(&picked.uid), Some(&msg));
                        send_stream_error(tx, proto, client_status as i64, &msg);
                        return;
                    }
                }
            }
            Ok(reader) => reader,
        };
        // ── 排队等待内层循环 ──
        // 排队是模型级现象：换账号仍在同一队（排队维度里没有账号身份），
        // 所以正确处置是「同号退避后原样重发」。循环直到：内容已流出 /
        // 预算或次数耗尽 / 客户端断连 / 命中非排队类错误，才落回外层换号。
        let mut cur = reader0;
        loop {
            // 首字竞速对冲（阈值 0 关闭，与纯首字超时同语义）：主请求慢时
            // 对第二账号发对冲请求（独立 SessionSlot 登记名额），先出首字者胜
            let hedge_ms = state.codearts_hedge_threshold_ms.load(std::sync::atomic::Ordering::Relaxed);
            // 模型已在繁忙冷却时关闭对冲：排队期间换号不改排队位置，却会
            // 多占一个账号的会话名额（每账号仅 3 个），把并发更快推到上限。
            let hedge_ms = if model_cooling_remaining_secs(model).is_some() { 0 } else { hedge_ms };
            let mut win = match race_codearts_first_byte(
                state, &picked.uid, &prepared, &affinity, cur, hedge_ms,
            ) {
                Ok(w) => w,
                Err(()) => {
                    // 首字超时 ≠ 上游故障：CodeArts 推理路径没有排队错误码，
                    // 「模型繁忙/排队」唯一可观测的表现就是首字迟迟不来
                    // （实测 `queue/status` 会给出 waiting + 位次，但推理请求
                    // 本身只表现为慢）。记 Server 会触发 pool.rs 的 30 分钟
                    // 指数熔断，几次排队就能把健康账号打成不可用——与
                    // concurrency_limit_is_transient_not_account_fault 修掉的
                    // 事故同型。故只记模型级繁忙短窗，不动账号。
                    note_model_busy(model, QUEUE_BACKOFF_MAX_SECS);
                    last_err = "CodeArts 上游 10 秒内未响应（可能是模型排队，非账号故障）".into();
                    state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                        504, &picked.uid, start_ts.elapsed().as_millis() as u64, &key_name,
                        &state.codearts_pool.name_of(&picked.uid), Some(&last_err));
                    break;
                }
            };
            // 竞速收尾：败者补记错误、释放对冲租约；接管时生效 uid 切到对冲账号，
            // guard 重绑对冲账号（流计数随流存续），对冲名额由 hedge_slot 持有到流结束
            let (guard2, win_uid, _took_over, hedge_slot) =
                settle_codearts_hedge(state, &mut win, &picked.uid, guard);
            guard = guard2;
            let read_slot = win.read_slot.clone();
            // 竞速胜者行源是 Box<dyn Iterator>，桥接为 InterruptibleLines
            // 供 stream_forward_ex 消费（读错误经 read_slot 单独合并）
            let lines = wb_upstream::InterruptibleLines::from_iterator(win.lines);
            let (error_info, sent_any, failed_inline, up_usage) = wb_sse::stream_forward_ex(
                lines, tx, proto, chat_id, &model_id, &HashSet::new(), None,
            );
            // 流结束：接管路径的对冲会话名额在此 idle 注销（stream_forward_ex 同步
            // 消费完行源，此后名额不再承载推理；排队退避等路径不再占用对冲名额）
            drop(hedge_slot);
            // 胜者行源读错误（h2 RST 等掐断）合并进错误归因
            let cut = super::transport_cut_from_slot(&read_slot);
            let error_info = match (cut, error_info) {
                (Some(cut), None) => Some(cut),
                (Some(cut), Some((c, m))) if super::is_empty_completion(c, &m) => Some(cut),
                (_, other) => other,
            };
            let duration_ms = start_ts.elapsed().as_millis() as u64;
            let ok = error_info.is_none() && !failed_inline;
            let (pt, ct) = up_usage.as_ref().map(wb_sse::u64_pair).unwrap_or((0, 0));
            // 记账按生效账号（对冲接管时为 win_uid，不能记到主账号头上）
            state.record_usage_codearts(&model, &win_uid, key_id, ok, true,
                duration_ms, pt, ct, None, &session_ctx);
            if ok {
                state.codearts_pool.note_success(&win_uid);
                clear_model_failure(model);
                // 成功后写入会话粘性绑定（conv_id 用 affinity 留档：CodeArts
                // 的上游会话由 affinity/session-id 决定，绑定真正生效的是 uid）
                if state.codearts_sticky_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                    state.codearts_sticky.bind(&sticky_key, &win_uid, &affinity, now_ts());
                    state.codearts_sticky.save(&state.data_dir);
                }
                state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                    200, &win_uid, duration_ms, &key_name,
                    &state.codearts_pool.name_of(&win_uid), None);
                return;
            }
            if failed_inline {
                state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                    200, &win_uid, duration_ms, &key_name,
                    &state.codearts_pool.name_of(&win_uid), Some("流内失败已透传客户端"));
                return;
            }
            if let Some((code, msg)) = error_info {
                // 归因按真实错误码分轨（并发上限 / 请求级错误不冷却账号）：
                // 修复前一律 Server → 账号熔断 30 分钟 → 整池 no_healthy_account
                let detail = format!("{code} {msg}");
                let (client_status, kind) = codearts_failure(0, &detail);

                // ── 排队等待：同号退避后原样重发 ──
                // 判定用 is_queue_code 而非 is_model_busy：81114 令牌桶限流也属
                // 模型繁忙，但它的既有路径（账号 SoftRate 短冷却 + 换号）工作
                // 良好且被 token_bucket_limit_* 测试锁定，不该混进「同号硬等」。
                // 内容已流出（sent_any）时重发会向同一 SSE 流拼接第二份完整
                // 响应，故只允许在内容未流出时等待。
                if is_queue_code(&detail) && !sent_any {
                    let deadline = *queue_deadline.get_or_insert_with(||
                        Instant::now() + Duration::from_secs(QUEUE_BUDGET_SECS));
                    if queue_same < QUEUE_RETRY_LIMIT && Instant::now() < deadline {
                        let secs = queue_backoff_secs(None);
                        note_model_busy(model, secs);
                        queue_same += 1;
                        // 先归还上游会话名额再睡：名额每账号仅 3 个，握着睡
                        // 等于替上游占着并发槽，重试越多越排不上，还会把同
                        // 账号其他请求挤成 TM.00001041。
                        drop(slot.take());
                        if !sleep_in_slices(Duration::from_secs(secs), Some(tx)) {
                            // 客户端已断连：请求终局
                            state.record_usage_codearts(&model, &win_uid, key_id, false, true,
                                start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                            return;
                        }
                        // 重新登记名额后原样重发（同请求体、同亲和头）。身份必须
                        // 跟随生效账号：首字对冲接管后 win_uid ≠ picked.uid，修复
                        // 前仍用主账号 identity 签名重发——签名账号与流量记账账号
                        // （win_uid）错位，重发请求实际打在主账号上却记到对冲账号。
                        let resend_identity = if win_uid == picked.uid {
                            identity.clone()
                        } else {
                            match identity_of(state, &win_uid) {
                                Ok(id) => id,
                                Err(e) => {
                                    // 与主路径 identity 解析失败同处置：永久失效
                                    // 记 SessionDead 并解绑粘性；本轮落回外层换号
                                    if e.permanent {
                                        state.codearts_pool
                                            .note_error(&win_uid, ErrKind::SessionDead);
                                        if state.codearts_sticky_enabled
                                            .load(std::sync::atomic::Ordering::Relaxed)
                                        {
                                            state.codearts_sticky.unbind_uid(&win_uid);
                                            state.codearts_sticky.save(&state.data_dir);
                                        }
                                    }
                                    last_err = e.msg;
                                    attempted.push(state.codearts_pool.name_of(&win_uid));
                                    break;
                                }
                            }
                        };
                        slot = SessionSlot::acquire(&resend_identity, &state.data_dir);
                        match send_signed_request(&codearts_agent(), &resend_identity, &prepared,
                            slot.as_ref().map(|s| s.id()), Some(&affinity)) {
                            Ok(r) => { cur = r; continue; }
                            Err((st, body)) => {
                                // 重发在 HTTP 层失败：按既有归因收尾，落回外层换号
                                let (cs, k) = codearts_failure(st, &body);
                                note_failure(state, model, &win_uid, k, Some(&body));
                                set_last_error(state, format!(
                                    "codearts uid={} model={} status={} body={}",
                                    win_uid, model, st, body.chars().take(200).collect::<String>()));
                                exhausted_status = cs as i64;
                                last_err = format!("upstream status={st}");
                                attempted.push(state.codearts_pool.name_of(&win_uid));
                                break;
                            }
                        }
                    }
                    // 次数/预算耗尽：如实回 429（语义是「排队中，稍后重试」，
                    // 不是「无健康账号」）。文案前缀必须是 upstream 429 error:
                    // ——非流式状态映射靠该前缀取码，否则会被降级成 503。
                    let secs = model_cooling_remaining_secs(model)
                        .unwrap_or(QUEUE_DEFAULT_BACKOFF_SECS);
                    let text = format!(
                        "upstream 429 error: 上游模型排队中（不是登录态或额度问题），建议 {secs}s 后重试");
                    state.record_usage_codearts(&model, &win_uid, key_id, false, true,
                        start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                    state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                        429, &win_uid, start_ts.elapsed().as_millis() as u64, &key_name,
                        &state.codearts_pool.name_of(&win_uid), Some(&text));
                    send_stream_error(tx, proto, 429, &text);
                    return;
                }

                // 内容已流出：SSE 铁律——不能再换号重发（会向同一流拼接第二份
                // 完整响应，客户端会看到重复/错乱内容）。不论是网络中断还是上游
                // 掐断，都只能就地收尾：把真实原因作为错误帧发给客户端，然后结束。
                // 这是断网场景的正确处置：用户已看到部分内容，此时静默换号重发
                // 比直接报错更有害。
                if sent_any {
                    let text = format!("upstream {client_status} error: {msg}");
                    // 网络中断不冷却账号/模型（与本函数开头归因一致）
                    if !is_local_network_fault(&detail) {
                        note_failure(state, model, &win_uid, kind, Some(&detail));
                    }
                    set_last_error(state, format!("codearts uid={} model={} code={} msg={} (已流出部分内容)",
                        win_uid, model, code, msg));
                    state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                        client_status, &win_uid, duration_ms, &key_name,
                        &state.codearts_pool.name_of(&win_uid), Some(&text));
                    send_stream_error(tx, proto, client_status as i64, &text);
                    return;
                }

                // 并发名额满：补一次 idle 回收再换号（见 SwitchKey 分支同款说明）
                if is_concurrency_full(&detail) {
                    if let Some(s) = slot.take() {
                        s.reclaim();
                    }
                }
                if is_rate_limited(&detail) && !is_queue_code(&detail) {
                    rate_limited_hits = rate_limited_hits.saturating_add(1);
                }
                note_failure(state, model, &win_uid, kind, Some(&detail));
                // 请求级错误即刻终局（issue #317）：走到这里的 ErrKind::None 只剩
                // request_level_status 命中族（参数/模型权益/护栏拒答）——同一模型
                // 同一护栏，换号必然重演同一拒绝。此前 break 交外层换号，全池每个
                // 账号各真实打一遍（~2s/个）后仍以同码收尾；Agent 类负载高频触发
                // 拒答时每请求白等十余秒。终局时拒答原文随 upstream 前缀透传客户端。
                if kind == ErrKind::None {
                    let text = format!("upstream {client_status} error: {msg}");
                    state.record_usage_codearts(model, &win_uid, key_id, false, true,
                        duration_ms, 0, 0, None, &session_ctx);
                    state.logger.log_request("codearts", "POST", proto.log_path(), model, true,
                        client_status, &win_uid, duration_ms, &key_name,
                        &state.codearts_pool.name_of(&win_uid), Some(&text));
                    send_stream_error(tx, proto, client_status as i64, &text);
                    return;
                }
                attempted.push(state.codearts_pool.name_of(&win_uid));
                set_last_error(state, format!("codearts uid={} model={} code={} msg={}",
                    win_uid, model, code, msg));
                // 保留真实状态码与原因，轮换耗尽时按此透传（不再一律 503）
                exhausted_status = client_status as i64;
                last_err = msg;
                // 非排队类错误：跳出排队内层循环，交外层换号（账号槽位型 /
                // 凭据 / 请求级错误的正确处置都是换号或终局，不是继续等）
                break;
            }
            // error_info 为 None 但走到这里（例如空响应）：跳出内层循环换号
            break;
        }
    }
}

/// CodeArts 非流式对话（上游只回 SSE → 本地聚合；签名与 qoder_aggregate_chat 一致）
#[allow(clippy::too_many_arguments)]
pub async fn codearts_aggregate_chat(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    stream: bool,
    start_ts: Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
) -> Response {
    let model_out = model.clone();
    let result = super::stream_runtime().spawn_blocking(move || {
        let mut guard = guard;
        let key_name = super::api_keys::key_name_for(&state.data_dir, &key_id);
        let peek = parse_body_once(&body_vec);
        let session_ctx = super::usage::CodeartsSessionCtx {
            request_id: uuid::Uuid::new_v4().to_string(),
            session_id: String::new(),
            ts: chrono::Local::now().timestamp(),
            preview: preview_of(&peek),
        };
        let Some((upstream_key, model_id)) = crate::tasks::codearts_catalog::resolve(&model) else {
            return Err(format!("upstream 404 error: model {model} not in CodeArts catalog"));
        };
        let prepared = rebuild_body(&peek, &model_id, &upstream_key);
        let affinity = affinity_of(&peek);
        let (allowed, dedicated) = super::api_keys::constraints_for(&state.data_dir, &key_id)
            .and_then(|k| k.pool_constraints("codearts"))
            .map_or((None, None), |c| (c.allowed, c.dedicated));
        // 会话粘性（同流式路径）：同一对话绑定同一账号，保住上游 prompt cache
        let sticky_key = SessionKey::from_body(&peek);
        let sticky_uid: Option<(String, bool)> = if state
            .codearts_sticky_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            state.codearts_sticky.resolve(&sticky_key, now_ts()).and_then(|b| {
                if allowed.as_ref().is_some_and(|a| !a.contains(&b.uid)) {
                    return None;
                }
                // explicit 一并透传（显式绑定不让位，与流式路径口径一致）
                state.codearts_pool.pick_by_uid(&b.uid, false).map(|_| (b.uid, b.explicit))
            })
        } else {
            None
        };
        let mut tried: HashSet<String> = HashSet::new();
        // 汇总账：本轮轮换实际失败过的账号名 + 限流失败计数（同流式口径）
        let mut attempted: Vec<String> = Vec::new();
        let mut rate_limited_hits: u32 = 0;
        let mut attempts: HashMap<String, u32> = HashMap::new();
        let mut last_err = String::from("CodeArts 池无可用账号");
        // 轮换耗尽时的对客户端状态码（同流式口径：优先透传真实归因）
        let mut exhausted_status: i64 = 503;
        loop {
            // 首轮优先粘性账号（busy 自动让位）
            let picked = if tried.is_empty() {
                sticky_uid.as_ref().and_then(|(uid, explicit)| {
                    state.codearts_pool.pick_sticky_yield(uid, allowed.as_ref(), false, *explicit).map(|(p, ev)| {
                        if let Some(ev) = ev {
                            state.logger.log_sched_event(&ev);
                        }
                        p
                    })
                })
            } else {
                None
            }
            .or_else(|| state.codearts_pool.pick_excluding_constrained(
                &tried, allowed.as_ref(), dedicated.as_deref(),
            ));
            let Some(picked) = picked else {
                // 池耗尽：补上本轮真正试过的账号名（同流式口径，见 tried_note）
                let detail = format!("{last_err}{}", tried_note(&attempted));
                escalate_rate_limit_if_exhausted(&model, rate_limited_hits);
                state.record_usage_codearts(&model, "-", &key_id, false, stream,
                    start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                return Err(format!("upstream {exhausted_status} error: {detail}"));
            };
            tried.insert(picked.uid.clone());
            // CodeArts 不做 over_limit 无条件放行（上游每账号硬上限 3 个名额）：
            // busy 全满由 CAS 一律拒绝，交外层换号或耗尽收尾
            {
                let acct = state.codearts_pool.inflight_handle(&picked.uid);
                if !guard.bind_account_cas(acct, state.codearts_pool.concurrency_limit()) {
                    continue;
                }
            }
            // 模型级冷却早退（同流式口径）：模型级现象换号无效，
            // 逐账号硬打整池只是徒付上游往返 + 会话名额
            if let Some(remain) = model_cooling_remaining_secs(&model) {
                // 记账口径对齐流式早退分支：失败也落用量桶，否则看板该模型少计一次
                state.record_usage_codearts(&model, "-", &key_id, false, stream,
                    start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                return Err(format!(
                    "upstream 429 error: model {model} cooling down, retry after {remain}s（模型级繁忙/故障冷却中，换号无效）"
                ));
            }
            let identity = match identity_of(&state, &picked.uid) {
                Ok(id) => id,
                Err(e) => {
                    // 分类结论在 identity_of 内定格：暂态仅换号重试，永久才记 SessionDead
                    if e.permanent {
                        state.codearts_pool.note_error(&picked.uid, ErrKind::SessionDead);
                        if state.codearts_sticky_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                            state.codearts_sticky.unbind_uid(&picked.uid);
                            state.codearts_sticky.save(&state.data_dir);
                        }
                    }
                    last_err = e.msg;
                    attempted.push(state.codearts_pool.name_of(&picked.uid));
                    continue;
                }
            };
            // 登记会话名额（RAII：离开本轮迭代自动 idle 注销）
            // 声明为 mut：排队等待期间必须先归还名额（drop）再睡，醒来重新登记。
            let mut slot = SessionSlot::acquire(&identity, &state.data_dir);
            // 本账号本轮已排队重试次数（与 attempts 的 HTTP 层退避计数独立）
            let mut queue_same: u32 = 0;
            // 排队总预算：从本轮首次进入排队等待起算，超预算即收尾回 429
            let mut queue_deadline: Option<Instant> = None;
            let reader0 = match send_signed_request(&codearts_agent(), &identity, &prepared,
                slot.as_ref().map(|s| s.id()), Some(&affinity)) {
                Err((status, resp_body)) => {
                    let attempt = attempts.entry(picked.uid.clone()).or_insert(0);
                    match retry_decision(status, &resp_body, *attempt) {
                        RetryAction::RetrySame { delay_ms } => {
                            *attempt += 1;
                            // 先归还上游会话名额再退避入睡（对齐流式路径）：
                            // 名额每账号仅 3 个，握着睡等于替上游占着并发槽，
                            // 还会把同账号其他请求挤成 TM.00001041
                            drop(slot.take());
                            std::thread::sleep(Duration::from_millis(delay_ms.min(60_000)));
                            tried.remove(&picked.uid);
                            continue;
                        }
                        RetryAction::SwitchKey => {
                            let (client_status, kind) = codearts_failure(status, &resp_body);
                            // 本机网络故障：同号阶梯退避 3 次仍未通 = 断的确实是
                            // 本机网络，遍历池内其余账号毫无意义（同一张网卡），
                            // 直接以 503 + 明确文案终止，网络恢复后重试即可。
                            if is_local_network_fault(&resp_body) {
                                let msg = format!(
                                    "upstream 503 error: 本机网络不可达（断网/换网/DNS 抖动），\
                                     非账号或上游故障；网络恢复后重试即可（{status}）");
                                state.record_usage_codearts(&model, &picked.uid, &key_id, false, stream,
                                    start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                                state.logger.log_request("codearts", "POST", proto.log_path(), &model,
                                    stream, client_status, &picked.uid,
                                    start_ts.elapsed().as_millis() as u64, &key_name,
                                    &state.codearts_pool.name_of(&picked.uid), Some(&msg));
                                set_last_error(&state, format!(
                                    "codearts uid={} model={} 本机网络故障: {}",
                                    picked.uid, model,
                                    resp_body.chars().take(200).collect::<String>()));
                                return Err(msg);
                            }
                            // 并发名额满：补一次 idle 回收再换号（同流式口径）
                            if is_concurrency_full(&resp_body) {
                                if let Some(s) = slot.take() {
                                    s.reclaim();
                                }
                            }
                            if is_rate_limited(&resp_body) && !is_queue_code(&resp_body) {
                                rate_limited_hits = rate_limited_hits.saturating_add(1);
                            }
                            note_failure(&state, &model, &picked.uid, kind, Some(&resp_body));
                            attempted.push(state.codearts_pool.name_of(&picked.uid));
                            set_last_error(&state, format!("codearts uid={} model={} status={} body={}",
                                picked.uid, model, status,
                                resp_body.chars().take(200).collect::<String>()));
                            state.logger.log_request("codearts", "POST", proto.log_path(), &model,
                                stream, status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                &key_name, &state.codearts_pool.name_of(&picked.uid),
                                Some(&format!("upstream status={status}")));
                            exhausted_status = client_status as i64;
                            last_err = format!("upstream status={status}");
                            continue;
                        }
                        RetryAction::Fatal => {
                            // 终态：请求级错误（参数/模型/审核）换号无意义，也不冷却账号
                            let (client_status, kind) = codearts_failure(status, &resp_body);
                            note_failure(&state, &model, &picked.uid, kind, Some(&resp_body));
                            let msg = format!("upstream {client_status} error: {}",
                                resp_body.chars().take(300).collect::<String>());
                            state.record_usage_codearts(&model, &picked.uid, &key_id, false, stream,
                                start_ts.elapsed().as_millis() as u64, 0, 0, None, &session_ctx);
                            return Err(msg);
                        }
                    }
                }
                Ok(reader) => reader,
            };
            // ── 排队等待内层循环（非流式镜像）──
            // 排队是模型级现象，换账号无效，只能同号退避后原样重发。
            // 非流式无下行通道（handler 返回 Response 前没有断连通知），
            // 因此等待不可被客户端中断，靠 queue_deadline 总预算兜底。
            let mut cur = reader0;
            loop {
                    let lines = match wb_upstream::lines_with_first_byte_timeout_interruptible(cur) {
                        Ok(l) => l,
                        Err(()) => {
                            // 首字超时归因为模型级繁忙（同流式路径）：不动账号，
                            // 避免排队场景把健康账号指数熔断。
                            note_model_busy(&model, QUEUE_BACKOFF_MAX_SECS);
                            last_err = "CodeArts 上游 10 秒内未响应（可能是模型排队，非账号故障）".into();
                            break;
                        }
                    };
                    let agg_chat_id = format!("chatcmpl-{}", now_ts());
                    let (resp, error) = wb_sse::aggregate(lines, &agg_chat_id, None);
                    let duration_ms = start_ts.elapsed().as_millis() as u64;
                    match (resp, error) {
                        (Some(mut r), None) => {
                            r["model"] = json!(model);
                            let (pt, ct) = r.get("usage").map(wb_sse::u64_pair).unwrap_or((0, 0));
                            state.record_usage_codearts(&model, &picked.uid, &key_id, true, stream,
                                duration_ms, pt, ct, None, &session_ctx);
                            state.codearts_pool.note_success(&picked.uid);
                            clear_model_failure(&model);
                            // 成功后写入会话粘性绑定（同流式路径）
                            if state.codearts_sticky_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                state.codearts_sticky.bind(&sticky_key, &picked.uid, &affinity, now_ts());
                                state.codearts_sticky.save(&state.data_dir);
                            }
                            state.logger.log_request("codearts", "POST", proto.log_path(), &model,
                                stream, 200, &picked.uid, duration_ms, &key_name,
                                &state.codearts_pool.name_of(&picked.uid), None);
                            return Ok(r);
                        }
                        (_, Some((code, msg))) => {
                            // 归因按真实错误码分轨（与非流式同口径）：并发上限与
                            // 请求级错误不得按 Server 熔断账号
                            let detail = format!("{code} {msg}");
                            let (client_status, kind) = codearts_failure(0, &detail);

                            // 排队等待：同号退避后原样重发（与流式同口径）
                            if is_queue_code(&detail) {
                                let deadline = *queue_deadline.get_or_insert_with(||
                                    Instant::now() + Duration::from_secs(QUEUE_BUDGET_SECS));
                                if queue_same < QUEUE_RETRY_LIMIT && Instant::now() < deadline {
                                    let secs = queue_backoff_secs(None);
                                    note_model_busy(&model, secs);
                                    queue_same += 1;
                                    // 先归还名额再睡（名额每账号仅 3 个）
                                    drop(slot.take());
                                    sleep_in_slices(Duration::from_secs(secs), None);
                                    slot = SessionSlot::acquire(&identity, &state.data_dir);
                                    match send_signed_request(&codearts_agent(), &identity, &prepared,
                                        slot.as_ref().map(|s| s.id()), Some(&affinity)) {
                                        Ok(r) => { cur = r; continue; }
                                        Err((st, body)) => {
                                            let (cs, k) = codearts_failure(st, &body);
                                            note_failure(&state, &model, &picked.uid, k, Some(&body));
                                            exhausted_status = cs as i64;
                                            last_err = format!("upstream status={st}");
                                            attempted.push(state.codearts_pool.name_of(&picked.uid));
                                            break;
                                        }
                                    }
                                }
                                // 次数/预算耗尽：如实回 429。文案前缀必须是
                                // upstream 429 error:，否则非流式状态映射会降级成 503。
                                let secs = model_cooling_remaining_secs(&model)
                                    .unwrap_or(QUEUE_DEFAULT_BACKOFF_SECS);
                                state.record_usage_codearts(&model, &picked.uid, &key_id, false, stream,
                                    duration_ms, 0, 0, None, &session_ctx);
                                state.logger.log_request("codearts", "POST", proto.log_path(), &model,
                                    stream, 429, &picked.uid, duration_ms, &key_name,
                                    &state.codearts_pool.name_of(&picked.uid), Some("上游模型排队中"));
                                return Err(format!(
                                    "upstream 429 error: 上游模型排队中（不是登录态或额度问题），建议 {secs}s 后重试"));
                            }

                            // 并发名额满：补一次 idle 回收再换号（同流式口径）
                            if is_concurrency_full(&detail) {
                                if let Some(s) = slot.take() {
                                    s.reclaim();
                                }
                            }
                            if is_rate_limited(&detail) && !is_queue_code(&detail) {
                                rate_limited_hits = rate_limited_hits.saturating_add(1);
                            }
                            note_failure(&state, &model, &picked.uid, kind, Some(&detail));
                            // 请求级错误即刻终局（同流式口径，issue #317）：
                            // ErrKind::None 只剩 request_level_status 命中族，
                            // 换号必然重演同一拒绝，不再烧剩余账号的重试预算
                            if kind == ErrKind::None {
                                let text = format!("upstream {client_status} error: {detail}");
                                state.record_usage_codearts(&model, &picked.uid, &key_id, false, stream,
                                    duration_ms, 0, 0, None, &session_ctx);
                                state.logger.log_request("codearts", "POST", proto.log_path(), &model,
                                    stream, client_status, &picked.uid, duration_ms, &key_name,
                                    &state.codearts_pool.name_of(&picked.uid), Some(&text));
                                return Err(text);
                            }
                            attempted.push(state.codearts_pool.name_of(&picked.uid));
                            state.record_usage_codearts(&model, &picked.uid, &key_id, false, stream,
                                duration_ms, 0, 0, None, &session_ctx);
                            set_last_error(&state, format!("codearts uid={} model={} code={} msg={}",
                                picked.uid, model, code, msg));
                            last_err = format!("upstream {client_status} error: {detail}");
                            exhausted_status = client_status as i64;
                        }
                        (None, None) => {
                            note_failure(&state, &model, &picked.uid, ErrKind::Server, None);
                            // 空响应轮次补记账（L2，对齐上方错误分支口径）：此前漏记，
                            // 该账号该轮上游尝试不进用量统计
                            state.record_usage_codearts(&model, &picked.uid, &key_id, false, stream,
                                duration_ms, 0, 0, None, &session_ctx);
                            last_err = "CodeArts 上游返回空响应".into();
                        }
                    }
                    break;
            }
        }
    }).await;

    match result {
        Ok(Ok(resp)) => {
            let body = match proto {
                Protocol::Anthropic => wb_sse::completion_to_anthropic(
                    &resp, &format!("msg_{}", now_ts()), &model_out, None,
                ),
                Protocol::OpenAiText => wb_sse::completion_to_text(&resp, &model_out),
                Protocol::Responses => super::wb_responses::completion_to_responses(
                    &resp, &format!("resp_{}", now_ts()), &model_out, &HashSet::new(),
                ),
                Protocol::OpenAi => resp,
            };
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap_or_else(|_| internal_error_response())
        }
        Ok(Err(msg)) => {
            let upstream_status = msg
                .strip_prefix("upstream ")
                .and_then(|rest| rest.split(' ').next())
                .and_then(|s| s.parse::<u16>().ok());
            let status = match upstream_status {
                Some(s) if (400..500).contains(&s) && !matches!(s, 401 | 403) => {
                    StatusCode::from_u16(s).unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
                }
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            match proto {
                Protocol::Anthropic => anthropic_error(status, "api_error", &msg),
                _ => openai_error(status, "upstream_error", &msg),
            }
        }
        Err(e) => openai_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error",
            &format!("task join error: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_anchored_to_snap_host() {
        assert_eq!(chat_url(), "https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions");
    }

    #[test]
    fn rebuild_body_forces_stream_and_model() {
        let core = json!({"model": "old", "stream": false, "messages": [{"role":"user","content":"hi"}]});
        let body = rebuild_body(&core, "glm-5", "glm5-up");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["stream"], true);
        assert_eq!(v["model"], "glm-5");
    }

    /// max_tokens 夹取：超上游声明上限必须收敛，否则 001001005 整条失败。
    /// 目录未注册（测试进程未注入 data_dir）时必须原样保留，不得凭空猜值。
    /// 空 role 是 001001044 的直接成因：客户端（尤其带历史/工具消息时）可能
    /// 产出 role 为空或非字符串的消息，上游严格校验直接 400。修复前原样透传
    /// → 用户侧「处理失败」，还会被误判成 Server 熔断账号。
    #[test]
    fn rebuild_body_normalizes_empty_roles() {
        let core = json!({
            "model": "x",
            "messages": [
                {"role": "", "content": "空 role"},
                {"content": "缺 role"},
                {"role": 123, "content": "非字符串 role"},
                {"role": "DEVELOPER", "content": "大写 developer"},
                {"role": "user", "content": "正常"},
                {"role": "assistant", "content": "正常助手"}
            ],
            "stream": false
        });
        let v: Value = serde_json::from_slice(&rebuild_body(&core, "glm-5", "u")).unwrap();
        let roles: Vec<&str> = v["messages"].as_array().unwrap()
            .iter().map(|m| m["role"].as_str().unwrap_or("")).collect();
        assert_eq!(
            roles,
            vec!["user", "user", "user", "system", "user", "assistant"],
            "空/缺失/非字符串 role 补 user，developer→system，其余归一"
        );
    }

    #[test]
    fn rebuild_body_preserves_max_tokens_without_catalog() {
        let core = json!({"model": "m", "max_tokens": 128000, "messages": []});
        let v: Value = serde_json::from_slice(&rebuild_body(&core, "glm-5", "u")).unwrap();
        assert_eq!(v["max_tokens"], json!(128000), "无目录声明时不得猜上限");
        // 客户端未给 max_tokens：保持缺失（交上游默认），不注入虚构值
        let core2 = json!({"model": "m", "messages": []});
        let v2: Value = serde_json::from_slice(&rebuild_body(&core2, "glm-5", "u")).unwrap();
        assert!(v2.get("max_tokens").is_none());
    }

    /// 并发会话上限是瞬时限流：必须短退避可重试，且**不得**按 Server 熔断账号。
    /// 修复前该帧被当成空完成 → ErrKind::Server × 3 → 账号熔断 30 分钟 →
    /// 全池 no_healthy_account（用户侧就是「codearts 反代一直失败」）。
    #[test]
    fn concurrency_limit_is_transient_not_account_fault() {
        let (status, kind) = codearts_failure(
            200,
            "TM.00001041 并发会话数已达上限(3个)，请关闭部分会话后重试。",
        );
        assert_eq!(status, 429, "并发上限应回 429 让客户端退避");
        assert_eq!(kind, ErrKind::SoftRate, "只能是短冷却，不能熔断 30 分钟");
        // HTTP 400 形态（上游偶发直接把该错误挂在状态码上）同样处理
        assert_eq!(
            codearts_failure(400, r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限"}"#),
            (429, ErrKind::SoftRate)
        );
    }

    /// 请求级错误（参数不合法 / 非多模态 / 内容审核）与账号健康无关：
    /// 换号重试不会变，冷却账号只会白白缩小可用池 → ErrKind::None。
    #[test]
    fn request_level_errors_do_not_penalize_account() {
        for (text, want_status) in [
            ("InferHub.001001005.400 The request param is invalid", 400u16),
            ("InferHub.001001020.406 The request model is not multimodal", 400),
            ("TM.00001054 内容安全审核未通过", 400),
            ("InferHub.001001044.400 Message role cannot empty", 400),
            ("InferHub.002002009.404 model is not registered", 404),
            ("InferHub.4004.200 benefit not found", 404),
        ] {
            let (status, kind) = codearts_failure(200, text);
            assert_eq!(kind, ErrKind::None, "{text} 不得冷却账号");
            assert_eq!(status, want_status, "{text} 状态码");
        }
    }

    /// 凭据失效与上游 5xx 仍按原口径归因（换号 / 熔断），不得被上面两条吃掉
    #[test]
    fn credential_and_server_errors_keep_existing_semantics() {
        assert_eq!(
            codearts_failure(401, "APIG.0301 verify ak sk signature fail").1,
            ErrKind::SessionDead
        );
        assert_eq!(codearts_failure(200, "APIG.0203 Backend timeout").1, ErrKind::Server);
        assert_eq!(codearts_failure(503, "service unavailable").1, ErrKind::Server);
    }

    /// 会话 id 形状：32 位十六进制（对齐官方 UUIDv4 去连字符），且每次生成不重复
    #[test]
    fn session_id_shape_and_uniqueness() {
        let a = new_session_id();
        let b = new_session_id();
        assert_eq!(a.len(), 32, "会话 id 必须是 32 位十六进制: {a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "必须是十六进制: {a}");
        assert_ne!(a, b, "每次必须生成新会话 id（复用会互相注销名额）");
    }

    /// 心跳端点形态锚定：status 必须走 query（放 body 会被上游 400）
    #[test]
    fn heartbeat_url_puts_status_in_query() {
        assert_eq!(
            heartbeat_url("busy"),
            "https://snap-access.cn-north-4.myhuaweicloud.com/snap-manager/v1/chat-session/heartbeat?status=busy"
        );
        assert_eq!(
            heartbeat_url("idle"),
            "https://snap-access.cn-north-4.myhuaweicloud.com/snap-manager/v1/chat-session/heartbeat?status=idle"
        );
        // 路径不能带 snap-manager 之外的变体（参考实现踩过的坑）
        assert!(heartbeat_url("busy").contains("/snap-manager/v1/chat-session/heartbeat"));
    }

    /// 模型渐进冷却（`note_model_failure`）：10→20→40s 渐进退避 + 成功清除。
    ///
    /// 只覆盖 Server 类这条来源；模型繁忙的短窗走 `note_model_busy`（另一函数，
    /// 见 `model_busy_marks_model_not_account`）。两者共用同一张表但语义不同：
    /// 这里由连续失败计数驱动，那里由上游明示的繁忙时长驱动。
    #[test]
    fn model_cooldown_is_server_only_and_clearable() {
        let m = "__test_model_cooldown__";
        clear_model_failure(m);
        assert!(model_cooling_remaining_secs(m).is_none());

        note_model_failure(m);
        let first = model_cooling_remaining_secs(m).expect("首次失败应冷却");
        assert!((1..=10).contains(&first), "首次 10s: {first}");

        // 同片段内再次失败（窗口未过期）不递增窗口
        note_model_failure(m);
        let again = model_cooling_remaining_secs(m).unwrap();
        assert!(again <= first + 1, "同片段不递增: {first} -> {again}");

        clear_model_failure(m);
        assert!(model_cooling_remaining_secs(m).is_none(), "成功后应清除");
        // 不同模型互不干扰（失败域隔离的关键：与 WB 池表也不能串）
        note_model_failure("__other_model__");
        assert!(model_cooling_remaining_secs(m).is_none());
        clear_model_failure("__other_model__");
    }

    /// 并发名额满是**容量信号**，不是速率信号：让位冷却必须是秒级，绝不能
    /// 落到令牌桶的分钟级窗口。
    ///
    /// 回归背景：多账号池上，一次 `1041` 曾把该账号冻结 60s，池内剩下的账号
    /// 很快被同一条 1041 逐个带走（实测 4 个健康账号在 12 秒内全被打冷），
    /// 换号这条路被自己堵死，客户端连续重试全部 429。
    #[test]
    fn concurrency_full_uses_short_yield_not_minute_window() {
        // 让位窗口必须是秒级且远小于令牌桶窗口
        assert!(
            (1..=10).contains(&CONCURRENCY_FULL_COOLDOWN_SECS),
            "并发满让位应为秒级：{CONCURRENCY_FULL_COOLDOWN_SECS}"
        );
        assert!(
            CONCURRENCY_FULL_COOLDOWN_SECS < 60,
            "绝不能复用令牌桶的 60s 窗口"
        );

        // 归因仍是 429 + SoftRate（不改既有契约，token_bucket_limit_* 依赖它），
        // 但冷却时长由 note_failure 按 is_concurrency_full 分流，不走
        // rate_limit_cooldown_secs
        let conc = "TM.00001041 并发会话数已达上限(3个)，请关闭部分会话后重试。";
        assert!(is_concurrency_full(conc));
        assert_eq!(codearts_failure(200, conc), (429, ErrKind::SoftRate));

        // 令牌桶文案的分钟级窗口不受影响（两条口径互不干扰）
        let bucket = "the rate limit is 300000000 tokens per minute.";
        assert!(is_rate_limited(bucket));
        assert!(!is_concurrency_full(bucket));
        assert!(rate_limit_cooldown_secs(bucket) != CONCURRENCY_FULL_COOLDOWN_SECS);
    }

    /// 81114（共享令牌桶）在**多账号**池上只做短窗软提示：一次撞桶不能推断
    /// 「整个模型都满了」——其余账号的桶可能是空的。故它对模型表只落一个够
    /// 换号重试的窗口，真正升级为全局模型冷却由「池耗尽」统一判定。
    #[test]
    fn rate_limit_is_soft_hint_until_pool_exhausted() {
        // 软提示窗口：短到不冻结全池，长到够换号重试
        assert!(
            (1..=QUEUE_BACKOFF_MAX_SECS).contains(&RATE_LIMIT_SOFT_HINT_SECS),
            "软提示窗口应在 1..={QUEUE_BACKOFF_MAX_SECS}s：{RATE_LIMIT_SOFT_HINT_SECS}"
        );
        assert!(
            RATE_LIMIT_SOFT_HINT_SECS < QUEUE_BACKOFF_MAX_SECS,
            "软提示必须显著短于池耗尽后的升级窗口"
        );

        let m = "__test_rate_soft_hint__";
        clear_model_failure(m);

        // 零命中：不升级（单次撞桶不足以判模型满）
        escalate_rate_limit_if_exhausted(m, 0);
        assert!(
            model_cooling_remaining_secs(m).is_none(),
            "无账号因限流失败时不得冻结模型"
        );

        // 有命中（池耗尽）：升级为满窗冷却，供 dispatch 预检快速回退
        escalate_rate_limit_if_exhausted(m, 2);
        let escalated = model_cooling_remaining_secs(m).expect("池耗尽应升级模型冷却");
        assert!(
            escalated + 1 >= RATE_LIMIT_SOFT_HINT_SECS,
            "升级窗口应覆盖软提示：{escalated}"
        );
        clear_model_failure(m);
    }

    /// 池耗尽日志必须带上本轮真正试过的账号——否则日志里只有最后一条上游
    /// 原文，看着像单个账号的上游错误，实际是「整池轮换耗尽」。
    #[test]
    fn tried_note_lists_attempted_accounts() {
        assert_eq!(tried_note(&[]), "", "未试过账号时不产生噪音");
        let note = tried_note(&["gt-185".into(), "csdn-185".into()]);
        assert!(note.contains("tried_accounts=2/"), "{note}");
        assert!(note.contains("gt-185") && note.contains("csdn-185"), "{note}");
        // 空串不得让调用方拼出多余分隔符
        let combined = format!("pool exhausted{}", tried_note(&[]));
        assert_eq!(combined, "pool exhausted");
    }

    /// 会话头必须进签名集合：上游按 SignedHeaders 校验，头进请求但不进签名 → 401。
    /// 这里锚定「带 session_id 时 SignedHeaders 含 user-session-id 与 x-session-affinity」。
    #[test]
    fn session_headers_participate_in_signature() {
        let id = codearts_sign::CodeartsIdentity::new("AK_TEST123", "SK_TEST456");
        let url = chat_url();
        let body = br#"{"model":"m","messages":[]}"#;
        let sid = "0123456789abcdef0123456789abcdef";
        let aff = "fedcba9876543210fedcba9876543210";
        let signed = codearts_sign::sign_with_date(
            &id, "POST", &url, body,
            &[("user-session-id", sid), ("x-session-affinity", aff)],
            "20261119T120000Z",
        )
        .unwrap();
        assert!(
            signed.authorization.contains("user-session-id"),
            "会话 id 必须参与签名: {}", signed.authorization
        );
        assert!(
            signed.authorization.contains("x-session-affinity"),
            "会话粘性头必须参与签名: {}", signed.authorization
        );
        // extra 里必须仍有这两条（发送时逐条 set）
        assert!(signed.extra.iter().any(|(k, _)| k == "user-session-id"));
        assert!(signed.extra.iter().any(|(k, _)| k == "x-session-affinity"));
    }

    /// 亲和 id：**同一对话多轮稳定**（prompt cache 命中的前提），
    /// 而名额 id 每轮必须不同（名额按在途请求计数，不是按对话）。
    #[test]
    fn affinity_is_stable_per_conversation_but_slot_id_is_not() {
        // 显式 conversation_id 优先，且跨轮稳定（history 变了也不变）
        let c1 = json!({"conversation_id": "abc-123", "messages": [{"role":"user","content":"x"}]});
        let c1b = json!({"conversation_id": "abc-123", "messages": [{"role":"user","content":"y"}]});
        let a1 = affinity_of(&c1);
        assert_eq!(a1.len(), 32, "亲和 id 需为 32 位 hex: {a1}");
        assert!(a1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a1, affinity_of(&c1b), "同 conversation_id 必须稳定");

        // 无显式 id：按 messages 指纹，不同对话不得撞
        let conv2 = json!({"messages": [{"role":"user","content":"完全不同的提问"}]});
        assert_ne!(a1, affinity_of(&conv2), "不同对话应得到不同亲和 id");

        // 名额 id 每请求独立
        assert_ne!(new_session_id(), new_session_id(), "名额 id 每请求必须不同");
    }

    /// 不带会话 id 时签名集合不得凭空多出会话头（未登记请求不得伪装成已登记）
    #[test]
    fn no_session_headers_when_session_absent() {
        let id = codearts_sign::CodeartsIdentity::new("AK_TEST123", "SK_TEST456");
        let signed = codearts_sign::sign_with_date(
            &id, "POST", &chat_url(), br#"{"model":"m"}"#, &[], "20261119T120000Z",
        )
        .unwrap();
        assert!(!signed.authorization.contains("user-session-id"));
        assert!(!signed.authorization.contains("x-session-affinity"));
    }

    /// 上游令牌桶限流（`InferHub.ModelArts.81114.429`）与「并发会话数超限」
    /// 是两回事：前者按**令牌/分钟**速率重置，后者按**在途会话条数**释放。
    /// 两者都短冷却（SoftRate），但归因必须分开——此前混为一谈会把上游
    /// 令牌桶 429 报成「并发会话数已达上限」，排障方向被带偏。
    #[test]
    fn token_bucket_limit_is_distinct_from_concurrency_limit() {
        let bucket = "InferHub.ModelArts.81114.429 Too many requests, the rate limit is 300000000 tokens per minute.";
        // 令牌桶：命中限流分支，但不命中并发上限判定
        assert!(is_rate_limited(bucket), "令牌桶文案应命中限流判定");
        assert!(
            !is_concurrency_full(bucket),
            "令牌桶不得被误判为并发会话数超限"
        );
        // 归因：429 + 短冷却（不熔断账号）
        let (status, kind) = codearts_failure(200, bucket);
        assert_eq!(status, 429, "限流应回 429");
        assert_eq!(kind, ErrKind::SoftRate, "限流只短冷却，不熔断");

        // 并发上限：只命中并发判定，不命中令牌桶判定
        let conc = "TM.00001041 并发会话数已达上限(3个)，请关闭部分会话后重试。";
        assert!(is_concurrency_full(conc));
        assert!(
            !is_rate_limited(conc),
            "并发上限不应被误判为令牌桶限流"
        );
        assert_eq!(codearts_failure(200, conc), (429, ErrKind::SoftRate));

        // 无文案可判的裸 429：仍按限流短冷却（不落 4xx 兜底的不冷却口径，
        // 否则限流账号会被持续选中反复 429）
        assert_eq!(codearts_failure(429, ""), (429, ErrKind::SoftRate));
    }

    /// 令牌桶冷却时长按「到下一个自然分钟边界 + 3s 余量」计算：
    /// 固定 60s 可能跨过下一个窗口仍不放行（白等），也可能刚过窗口就
    /// 放行随即再 429（反复撞）。
    #[test]
    fn rate_limit_cooldown_aligns_to_next_minute_window() {
        let bucket = "the rate limit is 300000000 tokens per minute.";
        let secs = rate_limit_cooldown_secs(bucket);
        // 落点：下一个分钟边界 + 3s 余量 → 距今 4..=63s
        assert!(
            (4..=63).contains(&secs),
            "分钟桶冷却应落在 4..63s，实际 {secs}"
        );
        // 文案未声明分钟粒度 → 退回固定 60s
        assert_eq!(rate_limit_cooldown_secs("Too many requests"), 60);
    }

    /// `is_rate_limited` 曾用裸 `contains("429")` 判定：任何带「429」三个数字的
    /// 报错（request_id、行号、模型快照名）都会被误判成限流并冷却账号。
    /// 现改为只认真实的限流信号：ModelArts.811 族、InferHub 002002010.429 族、
    /// rate limit / too many requests 关键词。
    #[test]
    fn bare_429_digits_do_not_trigger_rate_limit() {
        // 这些都不是限流，不得命中
        for text in [
            r#"{"error_code":"001001005","error_msg":"param is invalid","request_id":"abc429def"}"#,
            "model is not registered, model_id=deepseek-v4.1-flash-1429-snapshot",
            "APIG.0101 The API does not exist, trace 91429",
            "context_length exceeded: 1048577 > 1048576 (line 429)",
            r#"{"error_msg":"内容安全审核未通过","request_id":"x429"}"#,
        ] {
            assert!(
                !is_rate_limited(text),
                "非限流报错不得被误判：{text}"
            );
        }

        // 真实限流族必须命中（两种错误码族各一例）
        assert!(is_rate_limited(
            "InferHub.ModelArts.81114.429 Too many requests, the rate limit is 300000000 tokens per minute."
        ));
        assert!(
            is_rate_limited(r#"InferHub.002002010.429 {"type":"TPM"}"#),
            "InferHub 限流族（error_msg 带 type）必须命中"
        );
        assert!(is_rate_limited("ModelArts.81101 Too many requests"));
        assert!(is_rate_limited("the rate limit is 60 times per minute"));
    }

    /// 排队码（`TM.00001045` / `TM.000010051`）必须归为「不碰账号」。
    ///
    /// 回归背景：这两个码此前落到 `codearts_failure` 的流内兜底
    /// （HTTP 200 无已知码 → `(502, ErrKind::Server)`），经 `note_failure` 触发
    /// 账号 30 分钟指数熔断——一个纯排队信号就能把健康账号打死。
    /// 线上实测 `queue/status` 确认排队是模型属性（同刻不同模型排队位次各异），
    /// 换账号仍在同一队，因此正确处置是 429 + `ErrKind::None`（不冷却账号）。
    #[test]
    fn queue_codes_are_not_account_faults() {
        for text in [
            r#"{"error_code":"TM.00001045","error_msg":"queue busy"}"#,
            r#"{"error_code":"TM.000010051","error_msg":"queue busy"}"#,
            "TM.00001045",
        ] {
            assert!(is_queue_code(text), "排队码应命中 is_queue_code：{text}");
            // HTTP 400 与流内 200 两条路径都必须是不碰账号
            assert_eq!(
                codearts_failure(400, text),
                (429, ErrKind::None),
                "排队码（HTTP 400）不得冷却账号：{text}"
            );
            assert_eq!(
                codearts_failure(200, text),
                (429, ErrKind::None),
                "排队码（流内帧）不得被判 Server 熔断：{text}"
            );
        }

        // 排队码不得被并发上限/令牌桶判定吞掉（三档归因互不串味）
        let conc = r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限(3个)"}"#;
        assert!(!is_queue_code(conc), "并发上限不是排队码");
        assert_eq!(codearts_failure(200, conc), (429, ErrKind::SoftRate));

        // 非排队码不得误命中（1045 与 1041 前缀相同，必须整码匹配）
        assert!(!is_queue_code(r#"{"error_code":"TM.00001041"}"#));
        assert!(!is_queue_code("TM.00001045x"));
    }

    /// 模型繁忙（排队/限流族）记**模型**表，不记账号表。
    ///
    /// 两次 81114 事件的硬证据：窗口内零请求的账号也在几秒后被同一 81114 命中，
    /// 且用量仅占宣称 3 亿 TPM 的 0.23%~0.27%——「忙」是模型属性。
    #[test]
    fn model_busy_marks_model_not_account() {
        let m = "__test_model_busy__";
        clear_model_failure(m);
        assert!(model_cooling_remaining_secs(m).is_none());

        // 排队码与限流族都算「模型繁忙」
        assert!(is_model_busy("TM.00001045"));
        assert!(is_model_busy(
            "InferHub.ModelArts.81114.429 Too many requests, the rate limit is 300000000 tokens per minute."
        ));
        // 并发上限（账号级名额）不算模型繁忙
        assert!(!is_model_busy(
            r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限(3个)"}"#
        ));

        note_model_busy(m, 30);
        let left = model_cooling_remaining_secs(m).expect("模型繁忙应写模型表");
        assert!((1..=30).contains(&left), "繁忙冷却应 <=30s，实际 {left}");

        // 缩短式写入不得覆盖既有更长窗口
        note_model_busy(m, 5);
        let after = model_cooling_remaining_secs(m).unwrap();
        assert!(after + 1 >= left, "短窗不得缩短既有窗口：{left} -> {after}");

        // 上限钳制：异常大的建议值收敛到 QUEUE_BACKOFF_MAX_SECS
        note_model_busy(m, 99999);
        let capped = model_cooling_remaining_secs(m).unwrap();
        assert!(capped <= QUEUE_BACKOFF_MAX_SECS + 1, "应钳制到 {QUEUE_BACKOFF_MAX_SECS}s，实际 {capped}");

        clear_model_failure(m);
        assert!(model_cooling_remaining_secs(m).is_none(), "成功后应清除");
    }

    /// 繁忙记账不得污染 `note_model_failure` 的渐进退避计数。
    ///
    /// 两者共用一张表但 fails 语义不同：繁忙写 `fails=0` 且不递增，
    /// Server 失败依赖 fails 递增算 10→20→40s。若繁忙把它改成 0 之后再走
    /// note_model_failure，`(*fails - 1)` 曾会下溢。
    #[test]
    fn busy_window_does_not_break_progressive_backoff() {
        let m = "__test_busy_then_server__";
        clear_model_failure(m);

        // 先落一条繁忙条目（fails=0），直接注入「已过期」截止时刻——
        // 不用真实 sleep 等窗口过期（全量并行高负载下墙钟断言会偶发越界）
        let before = Instant::now();
        codearts_cooldown_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(m.to_string(), (before - Duration::from_secs(1), 0));
        assert!(
            model_cooling_remaining_secs(m).is_none(),
            "已过期条目应无冷却"
        );

        // 再走 Server 渐进：过期繁忙条目 fails=0 → 递增到 1，不得下溢 panic，
        // 且按新失败片段设满 10s 基准窗口（用单调时钟差值断言，不受读侧停顿影响）
        note_model_failure(m);
        {
            let map = codearts_cooldown_map().lock().unwrap_or_else(|e| e.into_inner());
            let (until, fails) = map.get(m).expect("Server 失败应写入冷却条目");
            assert_eq!(*fails, 1, "繁忙条目 fails=0 应递增到 1（不下溢、不复用 0）");
            assert!(
                until.duration_since(before) >= Duration::from_secs(9),
                "过期片段应设新窗口 ≈10s，实际剩 {until:?}"
            );
        }

        clear_model_failure(m);
    }

    /// 排队退避秒数：缺省 5s、显式建议值原样、越界钳到 1..=30。
    ///
    /// 5s 不是随手取的：上游官方轮询间隔就是 5s，比这更快地重试只会给已经
    /// 繁忙的模型加负担且拿不到新状态；上限 30s 防止异常大的建议值把模型
    /// 长时间锁死。
    #[test]
    fn queue_backoff_is_bounded_and_defaults_to_poll_interval() {
        assert_eq!(queue_backoff_secs(None), QUEUE_DEFAULT_BACKOFF_SECS);
        assert_eq!(QUEUE_DEFAULT_BACKOFF_SECS, 5, "缺省退避应等于上游轮询间隔 5s");
        assert_eq!(queue_backoff_secs(Some(12)), 12, "合理建议值应原样采用");
        assert_eq!(queue_backoff_secs(Some(0)), 1, "下界钳到 1s");
        assert_eq!(queue_backoff_secs(Some(9999)), QUEUE_BACKOFF_MAX_SECS, "上限钳到 30s");
        // 预算必须覆盖最坏情况又不突破客户端读超时
        assert_eq!(QUEUE_BUDGET_SECS, 45);
        assert!(QUEUE_BUDGET_SECS >= QUEUE_DEFAULT_BACKOFF_SECS * QUEUE_RETRY_LIMIT as u64,
            "预算应至少容纳 {QUEUE_RETRY_LIMIT} 次缺省退避");
    }

    /// 分片等待必须真的等够时长，且能按分片粒度观察下行状态。
    #[test]
    fn sleep_in_slices_waits_full_duration_without_channel() {
        let started = Instant::now();
        assert!(
            sleep_in_slices(Duration::from_millis(600), None),
            "无下行通道时应返回 true（整段等完）"
        );
        assert!(started.elapsed() >= Duration::from_millis(600), "应真的等满时长");
    }

    /// 客户端已断连时，分片等待必须提前返回 false，不再空等。
    ///
    /// 这是排队场景的体验底线：用户关掉对话后，网关不该继续握着请求
    /// 睡满几十秒退避才收尾。
    #[test]
    fn sleep_in_slices_exits_early_on_closed_channel() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
        drop(rx); // 模拟客户端已断连
        let started = Instant::now();
        assert!(
            !sleep_in_slices(Duration::from_secs(5), Some(&tx)),
            "下行通道已关闭时必须返回 false"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "应在第一个 500ms 分片后就退出，实际 {:?}",
            started.elapsed()
        );
    }

    /// 只有排队码进「同号等待」分支；并发上限与令牌桶限流都不得混入。
    ///
    /// 这是本改动的核心边界：`is_model_busy` 比 `is_queue_code` 宽（含 81114），
    /// 若拿它做等待判定，令牌桶限流会被改成"同号硬等 30s×3"——而它的正确
    /// 处置是账号短冷却 + 换号（换号对令牌桶有效，对排队无效）。
    #[test]
    fn only_queue_codes_enter_queue_wait() {
        // 排队码：进等待
        assert!(is_queue_code("TM.00001045"));
        assert!(is_queue_code(r#"{"error_code":"TM.000010051"}"#));

        // 并发会话上限：账号级名额耗尽，换号有效，不进等待
        let conc = r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限(3个)"}"#;
        assert!(!is_queue_code(conc));
        assert!(is_model_busy(conc) == false, "并发上限不是模型繁忙");

        // 令牌桶限流：属模型繁忙但**不是**排队码，不得进同号硬等
        let bucket = "InferHub.ModelArts.81114.429 Too many requests, \
                      the rate limit is 300000000 tokens per minute.";
        assert!(is_model_busy(bucket), "限流族应记模型冷却");
        assert!(!is_queue_code(bucket), "限流族不得进排队等待分支");
    }

    /// 本机网络故障必须归为「不碰账号、不碰模型」的可重试错误。
    ///
    /// 回归背景：断网/换网时 `send_signed_request` 返回 `Err((502, "…传输错误…"))`，
    /// 此前落 `codearts_failure` 的 5xx 分支 → `ErrKind::Server` → 账号 30 分钟
    /// 指数熔断 + 模型渐进冷却。网络恢复后客户端每次重试都撞 `model_cooldown`
    /// （实测 34s），表现为「网关跟着网络一起挂」。
    #[test]
    fn local_network_faults_do_not_poison_pool() {
        // 判定覆盖：建连/DNS/读写中断/流内掐断哨兵
        for text in [
            "CodeArts 上游传输错误: Network Error: connection refused",
            "CodeArts 上游传输错误: timed out",
            "CodeArts 上游传输错误: dns error: failed to lookup address information",
            "CodeArts 上游传输错误: Connection reset by peer (os error 104)",
            "CodeArts 上游传输错误: broken pipe",
            "-9902 transport cut: connection reset by peer",
            "transport cut: http2 error",
        ] {
            assert!(is_local_network_fault(text), "应识别为本机网络故障：{text}");
            // 关键：不得冷却账号，不得写模型表
            assert_eq!(
                codearts_failure(502, text),
                (503, ErrKind::None),
                "网络故障不得归为 Server：{text}"
            );
        }

        // 上游业务错误不得被误判为网络故障（否则真故障永不熔断）
        for text in [
            "InferHub.ModelArts.81114.429 Too many requests",
            r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限(3个)"}"#,
            "InferHub.001001005.400 The request param is invalid",
            "internal server error from upstream",
            // APIG.0203 是网关层「后端超时」= 上游真实故障，不是本机网络问题。
            // 误判成网络故障会让真故障永不被熔断，池一直重试坏掉的上游。
            "APIG.0203 Backend timeout",
        ] {
            assert!(!is_local_network_fault(text), "业务错误不得误判为网络故障：{text}");
        }
        // APIG.0203 必须仍按 Server 熔断（既有语义，不得被网络口径吃掉）
        assert_eq!(
            codearts_failure(200, "APIG.0203 Backend timeout").1,
            ErrKind::Server,
            "上游后端超时必须仍熔断，不能当成网络抖动"
        );
    }

    /// 护栏拒答（ModelArts.81011 族）必须归为请求级 400，不得打冷账号与模型。
    ///
    /// 回归背景（issue #317）：模型对非编程提示词以 HTTP 200 流内错误帧礼貌
    /// 拒绝（`code=1 msg=InferHub.ModelArts.81011.403 抱歉，我无法提供…`）。
    /// 此前落到流内兜底 `(502, Server)` → 账号 30 分钟指数熔断 + 模型
    /// 10→20→40s 冷却，一次拒答连锁打掉健康账号（Agent 类负载高发）。
    #[test]
    fn guardrail_refusal_is_request_level_not_server() {
        // 真实拒答帧形态（流内 code=1，detail = "{code} {msg}"）与 HTTP 层形态
        for text in [
            "1 InferHub.ModelArts.81011.403 抱歉，我无法提供关于您提问内容的建议。作为 AI 编程助手，我更擅长协助您处理代码编写、代码调试、架构设计或技术实现",
            "InferHub.ModelArts.81011.403 抱歉，我无法提供关于您提问内容的建议。",
            r#"{"error_code":"InferHub.ModelArts.81011.403","error_msg":"抱歉，我无法提供关于您提问内容的建议。"}"#,
        ] {
            assert!(is_guardrail_refusal(text), "应识别为护栏拒答：{text}");
            assert_eq!(
                codearts_failure(0, text),
                (400, ErrKind::None),
                "护栏拒答必须归为请求级 400，不得熔断账号/冻结模型：{text}"
            );
            assert_eq!(
                codearts_failure(200, text).1,
                ErrKind::None,
                "HTTP 200 流内形态同样不得归 Server：{text}"
            );
        }

        // 边界：更长的码不得被误命中（810110 ≠ 81011）；限流族 811 不受影响
        assert!(!is_guardrail_refusal("InferHub.ModelArts.810110.403 oops"));
        assert!(!is_guardrail_refusal("InferHub.ModelArts.81114.429 Too many requests"));
        assert_eq!(
            codearts_failure(0, "InferHub.ModelArts.81114.429 Too many requests"),
            (429, ErrKind::SoftRate),
            "限流族口径不得被拒答识别改变"
        );
        assert_eq!(
            codearts_failure(0, "InferHub.ModelArts.81003.401 unauthorized"),
            (502, ErrKind::Server),
            "其他 ModelArts 码口径不变"
        );

        // HTTP 层形态（审查 Low-1）：拒答可能带真实 400/403 状态码——
        // retry_decision 必须前置请求级判定即刻 Fatal 终局，不得先被
        // 401/403 分支判 SwitchKey 烧完整池轮换（归因侧 (400, None) 不记账，
        // 纯浪费预算）
        let refusal_body = "InferHub.ModelArts.81011.403 抱歉，我无法提供关于您提问内容的建议。";
        assert_eq!(
            retry_decision(403, refusal_body, 0),
            RetryAction::Fatal,
            "HTTP 403 + 拒答 body 必须即刻终局，不得换号烧池"
        );
        assert_eq!(
            retry_decision(400, refusal_body, 0),
            RetryAction::Fatal
        );
        // 401/403 的既有 SwitchKey 口径不受影响（非请求级码）
        assert_eq!(retry_decision(403, "APIG.0301 verify ak sk signature fail", 0), RetryAction::SwitchKey);
    }

    /// 网络故障必须同号重试，不得立刻换号。
    ///
    /// 同一张网卡出问题，换账号只是把同一个失败重演一遍，还白白消耗其他
    /// 健康账号的重试预算（每个账号都会各吃一次失败）。
    #[test]
    fn local_network_fault_retries_same_account_with_backoff() {
        let net = "CodeArts 上游传输错误: timed out";
        // 阶梯退避 2s / 5s / 10s，且都是 RetrySame（不是 SwitchKey）
        assert_eq!(
            retry_decision(502, net, 0),
            RetryAction::RetrySame { delay_ms: 2_000 }
        );
        assert_eq!(
            retry_decision(502, net, 1),
            RetryAction::RetrySame { delay_ms: 5_000 }
        );
        assert_eq!(
            retry_decision(502, net, 2),
            RetryAction::RetrySame { delay_ms: 10_000 }
        );
        // 3 次耗尽后才换号（让池状态反映"全都失败过"，不死盯一个账号）
        assert_eq!(retry_decision(502, net, 3), RetryAction::SwitchKey);

        // 对照：普通 502（非网络故障）仍是既有口径（重试 1 次后换号）
        assert_eq!(
            retry_decision(502, "upstream bad gateway", 0),
            RetryAction::RetrySame { delay_ms: 500 }
        );
        assert_eq!(retry_decision(502, "upstream bad gateway", 1), RetryAction::SwitchKey);
    }

    /// 网络故障不写模型冷却表——这是 `model_cooldown` 报错的直接来源。
    #[test]
    fn local_network_fault_writes_no_model_cooldown() {
        let m = "__test_net_fault_model__";
        clear_model_failure(m);

        let text = "CodeArts 上游传输错误: connection refused";
        let (_, kind) = codearts_failure(502, text);
        // 模拟 note_failure 的模型繁忙分支判定：网络故障不得命中
        assert!(!is_model_busy(text), "网络故障不是模型繁忙");
        assert_eq!(kind, ErrKind::None, "网络故障不冷却账号");
        // 因此模型表应保持干净
        assert!(
            model_cooling_remaining_secs(m).is_none(),
            "网络故障不得在模型表留下冷却"
        );

        clear_model_failure(m);
    }

    /// 真实网络故障文本必须被识别（用真实 ureq 调用触发，不靠手写样例）。
    ///
    /// 手写样例只能证明「我以为的错误文本能命中」；这里真发一个必然失败的
    /// 连接，取 ureq 实际 Display 文本喂给判定，验证关键词表覆盖真实输出。
    /// 断网兜底：本机若意外能连通（如代理接管），跳过而非失败。
    #[test]
    fn real_ureq_network_error_text_is_recognized() {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(800))
            .timeout_read(Duration::from_millis(800))
            .build();
        // 127.0.0.1:1 是保留端口，正常机器上必然连接被拒绝
        let err = match agent.get("http://127.0.0.1:1/").call() {
            Err(ureq::Error::Status(_, _)) => return, // 意外拿到 HTTP 响应，跳过
            Err(e) => e,
            Ok(_) => return,
        };
        let text = err.to_string();
        assert!(
            is_local_network_fault(&text),
            "ureq 真实网络错误文本未被识别为网络故障，实际输出: {text}"
        );
        // 且必须归为不冷却账号/模型
        assert_eq!(
            codearts_failure(502, &text),
            (503, ErrKind::None),
            "真实网络错误必须归 503+None（不冷却），实际文本: {text}"
        );
    }

    /// 网络故障判定必须能区分「本机传输失败」与「上游明确答复」。
    ///
    /// 这两类在客户端侧都表现为"连不上"，但处置完全相反：前者不该冷却任何
    /// 东西（等网络恢复即可），后者必须熔断（否则池一直重试坏掉的上游）。
    #[test]
    fn network_fault_is_disjoint_from_upstream_verdicts() {
        // 本机传输失败：归 503 + 不冷却
        let local = [
            "CodeArts 上游传输错误: Network Error: connection refused",
            "transport cut: connection reset by peer",
        ];
        for t in local {
            assert!(is_local_network_fault(t));
            assert_eq!(codearts_failure(502, t), (503, ErrKind::None));
            // 且不得被判成排队/限流（那会把网络问题记成模型繁忙）
            assert!(!is_queue_code(t), "网络故障不是排队：{t}");
            assert!(!is_rate_limited(t), "网络故障不是限流：{t}");
            assert!(!is_model_busy(t), "网络故障不是模型繁忙：{t}");
        }

        // 上游明确答复：不是网络故障，按各自口径处置
        let upstream = [
            "APIG.0203 Backend timeout",
            "InferHub.ModelArts.81114.429 Too many requests",
            r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限(3个)"}"#,
            r#"{"error_code":"TM.00001045","error_msg":"queue busy"}"#,
        ];
        for t in upstream {
            assert!(!is_local_network_fault(t), "上游答复不得判为网络故障：{t}");
        }
        // APIG.0203 仍熔断；排队码仍不碰账号
        assert_eq!(codearts_failure(200, "APIG.0203 Backend timeout").1, ErrKind::Server);
        assert_eq!(codearts_failure(200, "TM.00001045").1, ErrKind::None);
    }
}

/// 真实链路验证（`cargo test -- --ignored --nocapture` 显式触发）。
///
/// 不依赖安装版 exe：直接读本机 vault 里的真实 AK/SK，走**修复后的**签名 +
/// 请求体构造 + `wb_sse` 解析链路打真实码道上游，断言错误帧被如实归因而
/// 不是退化成 -9901。图片用真 base64 载荷（默认 1×1 PNG，可用环境变量
/// `CODEARTS_LIVE_IMAGE` 指定图片路径替换）。
///
/// 凭据缺失（无 CodeArts 账号/换机/CI）时**跳过**而非失败——它不该污染常规回归。
#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::tasks::codearts_common;
    use crate::tasks::codearts_sign;

    /// 生产 data 目录（安装版与 CLI 任务共用）
    fn real_data_dir() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("CODEARTS_LIVE_DATA_DIR") {
            return std::path::PathBuf::from(p);
        }
        std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default())
            .join("AIWorkAssistant")
    }

    /// 取池内第一个可用账号的 (uid, 凭据)。无账号/无 vault → None（跳过）
    fn first_account() -> Option<(String, codearts_common::CodeartsCreds)> {
        let data_dir = real_data_dir();
        // 注入 data_dir：让 codearts_catalog::resolve / max_tokens_of 读到
        // 真实目录缓存（否则 resolve 空表 → 404，测不出真实链路）
        crate::tasks::codearts_catalog::set_data_dir(&data_dir);
        let db = crate::store::db(&data_dir);
        let pool = crate::store::docs::codearts_pool_load(&db);
        let accounts = pool.get("accounts").and_then(Value::as_array)?;
        for a in accounts {
            let Some(uid) = a.get("id").and_then(Value::as_str) else {
                continue;
            };
            match codearts_common::ensure_fresh_creds(&data_dir, uid) {
                Ok(creds) if creds.is_valid() => return Some((uid.to_string(), creds)),
                Ok(_) => {}
                Err(e) => eprintln!("[skip] uid={uid} 凭据不可用: {e}"),
            }
        }
        None
    }

    /// 真实图片 base64：默认 1×1 PNG（最小合规载荷），环境变量可替换成
    /// 真实截图，验证多模态整条链路（大图是最容易触发上游帧内错误的场景）
    fn image_b64() -> String {
        use base64::Engine as _;
        if let Ok(path) = std::env::var("CODEARTS_LIVE_IMAGE") {
            if let Ok(bytes) = std::fs::read(&path) {
                return base64::engine::general_purpose::STANDARD.encode(&bytes);
            }
        }
        // 1×1 透明 PNG
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
            .to_string()
    }

    /// 真实上游调用：用修复后的 `/api/v2/chat/completions` 请求构造 + 签名 +
    /// 帧解析链路，返回 (是否拿到真实正文, 归因结果, 原始首帧样本)
    fn call_live(model: &str, body: &Value) -> (bool, String, String) {
        let Some((uid, creds)) = first_account() else {
            panic!("本机无 CodeArts 凭据（应在上层 skip）");
        };
        let identity = codearts_sign::identity_from_creds(&creds, &uid);
        // 修复后的构造：强制 stream + 模型名对齐 + max_tokens 夹取
        let prepared = rebuild_body(body, model, model);
        let affinity = affinity_of(body);
        // 修复后的会话名额登记：busy → 推理（带同一 id）→ idle
        let slot = SessionSlot::acquire(&identity, &real_data_dir());
        let session_id = slot.as_ref().map(|s| s.id());
        let reader = match send_signed_request(
            &codearts_agent(), &identity, &prepared, session_id, Some(&affinity),
        ) {
            Ok(r) => r,
            Err((status, text)) => {
                // HTTP 层错误同样走修复后的归因（不得误熔断账号）
                let (client_status, kind) = codearts_failure(status, &text);
                return (
                    false,
                    format!("HTTP {status} → 对客户端 {client_status} / 账号处置 {kind:?} / {text}"),
                    text.chars().take(200).collect(),
                );
            }
        };
        let lines = match wb_upstream::lines_with_first_byte_timeout_interruptible(reader) {
            Ok(l) => l,
            Err(()) => return (false, "首字超时（10s）".into(), String::new()),
        };
        // 非流式聚合：与生产 aggregate 同一条修复后的解析路径
        let (resp, err) = wb_sse::aggregate(lines, "live-chat", None);
        match (resp, err) {
            (Some(r), None) => {
                let text = r
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let reasoning = r
                    .pointer("/choices/0/message/reasoning_content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let sample = format!(
                    "content={:?} reasoning_len={} usage={}",
                    text.chars().take(80).collect::<String>(),
                    reasoning.chars().count(),
                    r.get("usage").map(|u| u.to_string()).unwrap_or_default()
                );
                (!text.is_empty() || !reasoning.is_empty(), format!("uid={uid} 正常完成"), sample)
            }
            (_, Some((code, msg))) => {
                // 关键断言点：带 choices 之外的错误帧必须给出真实归因
                let (client_status, kind) = codearts_failure(0, &format!("{code} {msg}"));
                let verdict = format!(
                    "帧内错误 → 对客户端 {client_status} / 账号处置 {kind:?} / 原文 {msg}"
                );
                (false, verdict, msg.chars().take(200).collect())
            }
            (None, None) => (false, "零内容零错误（空完成哨兵路径）".into(), String::new()),
        }
    }

    /// 真实图片输入：走修复后的完整链路，断言「要么拿到真实正文，要么拿到
    /// 真实错误归因」，绝不出现 -9901 空完成伪装。这是用户报障的原始场景。
    #[test]
    #[ignore = "真实上游调用：cargo test -- --ignored --nocapture"]
    fn live_image_request_never_degrades_to_empty_completion() {
        if first_account().is_none() {
            eprintln!("[skip] 本机无可用 CodeArts 凭据");
            return;
        }
        let model = std::env::var("CODEARTS_LIVE_MODEL")
            .unwrap_or_else(|_| "deepseek-v4.1-flash".to_string());
        let body = json!({
            "stream": false,
            "max_tokens": 128000,   // 故意超模型上限：验证夹取生效（否则 001001005）
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "用一句话描述这张图片。"},
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", image_b64())}}
                ]
            }]
        });
        let (ok, verdict, sample) = call_live(&model, &body);
        eprintln!("[live image] model={model} ok={ok} verdict={verdict}\n  sample={sample}");
        assert!(
            !verdict.contains("-9901") && !verdict.contains("empty completion"),
            "不得退化成空完成哨兵：{verdict}"
        );
        // 允许上游侧真实失败（并发上限/模型抖动），但归因必须是真实的
        assert!(
            ok || verdict.contains("429") || verdict.contains("Error") || verdict.contains("HTTP"),
            "失败时必须带真实归因，实际：{verdict}"
        );
    }

    /// 只读诊断：不触发刷新，打印 vault 里凭据的到期/续期材料状态（不打印密钥）
    #[test]
    #[ignore = "只读诊断：cargo test -- --ignored --nocapture codearts_cred_state"]
    fn codearts_cred_state() {
        let data_dir = real_data_dir();
        let db = crate::store::db(&data_dir);
        let pool = crate::store::docs::codearts_pool_load(&db);
        let accounts = pool.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default();
        eprintln!("[state] accounts={}", accounts.len());
        for a in &accounts {
            let uid = a.get("id").and_then(Value::as_str).unwrap_or("");
            let creds = codearts_common::effective_creds(&data_dir, uid);
            match creds {
                Ok(c) => {
                    let now = chrono::Local::now().timestamp();
                    let left = c.expires_at - now;
                    eprintln!(
                        "[state] uid={uid} valid={} oauth={} ak_len={} sk_len={} st_len={} \
                         has_refresh={} has_verifier={} has_dpop={} expires_at={} left_secs={} needs_refresh_30m={}",
                        c.is_valid(), c.is_oauth(), c.ak.len(), c.sk.len(),
                        c.security_token.len(), !c.refresh_token.is_empty(),
                        !c.code_verifier.is_empty(), !c.dpop_key_pem.is_empty(),
                        c.expires_at, left, c.needs_refresh(30 * 60)
                    );
                }
                Err(e) => eprintln!("[state] uid={uid} effective_creds Err: {e}"),
            }
        }
    }

    /// 真实复现用户报障：客户端带空 role 消息时，修复前上游直接报
    /// `InferHub.001001044.400 Message role cannot empty`。这里用真实凭据 +
    /// 真实上游验证 rebuild_body 的 role 规范化确实让请求成功。
    #[test]
    #[ignore = "真实上游调用：cargo test -- --ignored --nocapture"]
    fn live_empty_role_request_succeeds() {
        if first_account().is_none() {
            eprintln!("[skip] 本机无可用 CodeArts 凭据");
            return;
        }
        let model = std::env::var("CODEARTS_LIVE_MODEL")
            .unwrap_or_else(|_| "deepseek-v4.1-flash".to_string());
        // 故意构造用户报障时的消息形状：含空 role / 缺 role / developer 大写
        let body = json!({
            "stream": false,
            "max_tokens": 100,
            "messages": [
                {"role": "", "content": "空 role 消息（修复前会 001001044）"},
                {"content": "缺 role 消息"},
                {"role": "DEVELOPER", "content": "developer 会被转成 system"},
                {"role": "user", "content": "请只回复 OK"}
            ]
        });
        let (ok, verdict, sample) = call_live(&model, &body);
        eprintln!("[live empty-role] ok={ok} {verdict}\n  {sample}");
        assert!(ok, "role 规范化后请求必须成功：{verdict} / {sample}");
        assert!(!verdict.contains("001001044"), "不得再报空 role：{verdict}");
        assert!(!verdict.contains("-9901"), "不得退化成空完成：{verdict}");
    }

    /// 用户报障的原始场景：**同一个对话里连续发起的多个串行请求**
    /// 被上游各自当成新会话，第 2 个起必撞 TM.00001041（并发会话数已达上限），
    /// 而实际上是串行的、根本没并发。
    ///
    /// 修复后：每个请求登记会话名额并带同一 user-session-id，收尾 idle 注销，
    /// 所以串行请求必须全部成功。这是本 bug 的**决定性验证**。
    #[test]
    #[ignore = "真实上游调用：cargo test -- --ignored --nocapture"]
    fn live_serial_requests_do_not_exhaust_session_quota() {
        if first_account().is_none() {
            eprintln!("[skip] 本机无可用 CodeArts 凭据");
            return;
        }
        let model = std::env::var("CODEARTS_LIVE_MODEL")
            .unwrap_or_else(|_| "deepseek-v4.1-flash".to_string());
        let mut ok_count = 0;
        let mut limit_hits = 0;
        let mut verdicts = Vec::new();
        // 串行 5 次（严格一个一个来，绝不并发）——修复前第 2 次就会撞上限
        for i in 0..5 {
            let body = json!({
                "stream": false,
                "max_tokens": 200,
                "messages": [{"role": "user", "content": format!("只回复数字 {i}，不要别的内容。")}]
            });
            let (ok, verdict, sample) = call_live(&model, &body);
            eprintln!("[serial #{i}] ok={ok} {verdict}\n  {sample}");
            if ok {
                ok_count += 1;
            }
            if verdict.contains("TM.00001041") || verdict.contains("并发会话") {
                limit_hits += 1;
            }
            verdicts.push(verdict);
        }
        eprintln!("[serial] ok={ok_count}/5 limit_hits={limit_hits}");
        assert_eq!(
            limit_hits, 0,
            "串行请求不得撞并发上限（会话名额未归还）：{verdicts:?}"
        );
        assert_eq!(ok_count, 5, "5 次串行请求必须全部成功：{verdicts:?}");
    }

    /// 并发会话上限（TM.00001041）必须被归因为 429 + SoftRate，
    /// **不得**触发账号 30 分钟熔断。用并发压测主动撞该限制。
    #[test]
    #[ignore = "真实上游调用：cargo test -- --ignored --nocapture"]
    fn live_concurrency_limit_is_classified_as_rate_limit() {
        if first_account().is_none() {
            eprintln!("[skip] 本机无可用 CodeArts 凭据");
            return;
        }
        let model = std::env::var("CODEARTS_LIVE_MODEL")
            .unwrap_or_else(|_| "deepseek-v4.1-flash".to_string());
        let body = json!({
            "stream": false,
            "messages": [{"role": "user", "content": "请写一段 300 字的技术说明。"}]
        });
        let mut saw_limit = false;
        let mut saw_success = false;
        let mut verdicts = Vec::new();
        // 连打 6 次：单账号只有 3 个并发会话名额，必然撞上限
        for i in 0..6 {
            let (ok, verdict, _) = call_live(&model, &body);
            eprintln!("[live #{i}] ok={ok} {verdict}");
            if ok {
                saw_success = true;
            }
            if verdict.contains("TM.00001041") || verdict.contains("429") {
                saw_limit = true;
                // 核心断言：上限必须归为瞬时限流，不得判成账号故障
                assert!(
                    verdict.contains("SoftRate"),
                    "并发上限必须归 SoftRate（短冷却），实际：{verdict}"
                );
                assert!(
                    !verdict.contains("Server"),
                    "并发上限不得归 Server（会熔断 30 分钟打死整池），实际：{verdict}"
                );
            }
            verdicts.push(verdict);
        }
        eprintln!("[live] saw_success={saw_success} saw_limit={saw_limit}");
        // 至少要有一次真实结果（成功或真实错误归因），不能全是空完成
        assert!(
            saw_success || saw_limit,
            "6 次调用既无成功也未撞上限，链路可疑：{verdicts:?}"
        );
        for v in &verdicts {
            assert!(!v.contains("-9901"), "出现空完成伪装：{v}");
        }
    }

    /// 上游令牌桶限流（`InferHub.ModelArts.81114.429 Too many requests, the
    /// rate limit is N tokens per minute`）的真实链路归因验证。
    ///
    /// 修复前：该文案被 `is_concurrency_full` 吞成「并发会话数已达上限」，
    /// 且令牌桶是**服务商级**的（同一账号体系的账号会同时撞），两个账号一起
    /// 被 60s 短冷却 → 池内无可选账号 → 网关回 503「无健康账号」——
    /// 瞬时限流被报成网关故障。
    ///
    /// 修复后：归因为 429 + SoftRate（与并发上限分轨），冷却时长按分钟窗口
    /// 计算；池全冷时回 429 + 退避秒数而非 503。
    #[test]
    #[ignore = "真实上游调用：cargo test -- --ignored --nocapture"]
    fn live_token_bucket_limit_is_not_reported_as_no_healthy_account() {
        if first_account().is_none() {
            eprintln!("[skip] 本机无可用 CodeArts 凭据");
            return;
        }
        let model = std::env::var("CODEARTS_LIVE_MODEL")
            .unwrap_or_else(|_| "deepseek-v4.1-flash".to_string());
        // 反复打大请求，主动撞上游令牌桶（每分钟令牌上限）
        let body = json!({
            "stream": false,
            "max_tokens": 60000,
            "messages": [{"role": "user", "content": "请写一篇 3000 字的技术长文。"}]
        });
        let mut verdicts = Vec::new();
        for i in 0..4 {
            let (ok, verdict, sample) = call_live(&model, &body);
            eprintln!("[bucket #{i}] ok={ok} {verdict}\n  {sample}");
            verdicts.push(verdict.clone());
            if verdict.contains("ModelArts.811") || verdict.contains("rate limit") {
                // 撞到令牌桶：核心断言——不得被判成「并发会话数已达上限」
                // （文案与归因码都不同），且必须是 429 + SoftRate
                assert!(
                    !verdict.contains("TM.00001041") && !verdict.contains("并发会话"),
                    "令牌桶限流不得被误报为并发会话数超限：{verdict}"
                );
                assert!(
                    verdict.contains("429"),
                    "令牌桶限流应回 429：{verdict}"
                );
                assert!(
                    verdict.contains("SoftRate"),
                    "令牌桶限流应归 SoftRate（短冷却）：{verdict}"
                );
                assert!(
                    !verdict.contains("Server"),
                    "令牌桶限流不得归 Server（会熔断 30 分钟打死整池）：{verdict}"
                );
                return;
            }
        }
        eprintln!("[bucket] 本轮未撞上令牌桶（上游窗口未满），归因链静态断言已由单测覆盖");
        // 未撞上限也算通过：不能出现空完成伪装或 503 误报
        for v in &verdicts {
            assert!(!v.contains("-9901"), "出现空完成伪装：{v}");
            assert!(
                !v.contains("no healthy account"),
                "限流场景不得报「无健康账号」：{v}"
            );
        }
    }
}
