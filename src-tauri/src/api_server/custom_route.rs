//! 自定义模型上游执行路径（OpenAI 兼容直通）
//!
//! 与 WB 上游同策略：请求体强制 `stream:true`，上游只回 OpenAI 风格 SSE——
//! - 流式：wb_sse::stream_forward_ex 按客户端协议转发（含 failed_inline 就地收尾）；
//! - 非流式：wb_sse::aggregate 本地聚合为单个 OpenAI completion 后按协议转换。
//!
//! P2 上游组语义（custom_lb.rs）：入参为同名多条构成的上游组（Vec<CustomModel>）——
//! 组内加权轮询选路（粘性优先），所选上游失败且未向客户端产出任何字节
//! （`!sent_any`）时换组内下一上游重试（≤ min(N, 3) 轮，对齐 wb/qoder 轮换
//! 上限口径）；`sent_any` 后就地收尾不轮换（SSE 铁律：不拼第二份响应）。
//! 每次失败经 custom_lb 记账熔断（401/403/402 长窗，其余渐进冷却），
//! 成功即清熔断并记录会话粘上游（TTL 60s）。
//!
//! 快速失败参数：custom 专用 agent 连接超时 3s（wb_agent 为 10s，对快速失败
//! 太长）——连接拒绝/3s 连接超时立即进入组内轮换；首字超时 10s、空闲读 300s。
//!
//! 用量记账：独立 custom_days 桶（与 Trae/WB 侧分账，uid 固定 "custom"）；
//! 每次 attempt 各记一条（成功/失败如实落账），请求日志 acct_name 带
//! `name#id前4` 区分同组多条。

use std::collections::HashSet;
use std::time::Instant;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::custom_lb::{self, FailKind};
use super::custom_models::{self, CustomModel};
use super::routes::{anthropic_error, openai_error, send_stream_error, Protocol};
use super::wb_sse;
use super::wb_upstream;
use super::{ApiSharedState, InflightGuard};
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use std::sync::Arc;
use tokio_stream::wrappers::ReceiverStream;

/// 请求体解析（loop 外一次）：JSON 解析失败按空对象处理（与旧 prep_body 同口径）
fn parse_body_once(body_vec: &[u8]) -> Value {
    serde_json::from_slice(body_vec).unwrap_or_else(|_| json!({}))
}

/// 按所选条目重建请求体（每次 attempt 调用）：强制 stream:true + 模型名对齐
/// 该条目自身的 name 原文——同名组内各条目 canonical 相同但原文大小写/空白
/// 可能不同（如 `GLM-5.3` 与 `glm-5.3`），部分上游对模型名大小写敏感
fn rebuild_body(core: &Value, cm: &CustomModel) -> Vec<u8> {
    let mut v = core.clone();
    v["stream"] = json!(true);
    if !cm.name.is_empty() {
        v["model"] = json!(cm.name);
    }
    v.to_string().into_bytes()
}

/// custom 专用 agent（快速失败参数）：连接超时 3s（快速失败切换——连接拒绝/
/// 3s 超时立即进入组内轮换）/ 写 30s / 空闲读 300s（与 wb_agent 同读口径）。
/// 审查修复（M-1）：静态复用（OnceLock）——Agent 即连接池宿主，每次请求新建
/// 会让 max_idle_connections 等池参数形同虚设、每次 attempt 全新 TCP/TLS 握手
fn custom_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_read(std::time::Duration::from_secs(300))
            .timeout_write(std::time::Duration::from_secs(30))
            .timeout_connect(std::time::Duration::from_secs(3))
            .max_idle_connections(20)
            .max_idle_connections_per_host(20)
            .build()
    })
}

/// 发起自定义上游请求（Bearer 鉴权；agent 由调用方指定——主路径 custom_agent
/// 快速失败参数，probe 独立短超时 agent，两池连接互不干扰）
fn send_request(
    agent: &ureq::Agent,
    cm: &CustomModel,
    body: &[u8],
) -> Result<Box<dyn std::io::Read + Send>, (u16, String)> {
    let url = custom_models::chat_url(&cm.base_url);
    let mut req = agent.post(&url);
    req = req.set("content-type", "application/json");
    req = req.set("accept", "text/event-stream");
    if !cm.api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", cm.api_key));
    }
    match req.send_bytes(body) {
        Ok(r) => Ok(Box::new(r.into_reader())),
        Err(ureq::Error::Status(code, resp)) => {
            let body_text = resp.into_string().unwrap_or_default();
            Err((code, body_text))
        }
        Err(e) => Err((502, format!("自定义上游传输错误: {e}"))),
    }
}

/// 主路径请求入口（custom 专用 agent）
fn make_custom_request(cm: &CustomModel, body: &[u8]) -> Result<Box<dyn std::io::Read + Send>, (u16, String)> {
    send_request(&custom_agent(), cm, body)
}

/// probe 专用 agent（B3）：独立连接池 + 全程短超时，不复用主路径 custom_agent
/// （空闲读 300s 的连接池宿主——探测借用会受慢上游陈旧连接拖累，且命令层
/// 30s 外部超时仅兜底不精准）。连接 5s / 读 10s（对齐网关首字超时口径）/ 写 10s；
/// 整体请求超时 20s（审查 #10）：分项超时拦不住「慢滴上游」——每次读取都在
/// 读超时窗口内滴出字节则永不超时，聚合线程残留超过命令层 30s 外部超时
/// （阻塞线程无法被 kill），整体超时确保探测必然收敛
fn probe_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .timeout_read(std::time::Duration::from_secs(10))
        .timeout_write(std::time::Duration::from_secs(10))
        .timeout_connect(std::time::Duration::from_secs(5))
        .build()
}

/// 失败类别判定（熔断记账口径）：401/403/402 = 配置/账户错误落 600s 长窗，
/// 其余（传输错误/5xx/429 等）走渐进冷却表
fn classify_failure(status: u16) -> FailKind {
    if matches!(status, 401 | 403 | 402) {
        FailKind::Auth
    } else {
        FailKind::Server
    }
}

/// 请求日志 acct_name：`name#id第4~7字节` 区分同组多条（同名不同上游日志可读性；
/// id 形如 `cm-<12hex>`，非标 id 安全回退 name）
fn acct_display(cm: &CustomModel) -> String {
    match cm.id.get(3..7) {
        Some(s) if !s.is_empty() => format!("{}#{}", cm.name, s),
        _ => cm.name.clone(),
    }
}

// ==================== 请求阶段分类与会话分组（issue #149 P1/P2） ====================

/// 请求阶段分类（custom 池请求日志 stage 字段与会话流水 stage 列的统一口径）：
/// - 末条消息 role=tool → "tool"（Agent 工具轮回传结果再问）
/// - 末条 user 且历史无 assistant/tool → "main_first"（主对话首轮）
/// - 末条 user 其他 → "main"（主对话续轮）
/// - 其余（空 messages / system 开场等）→ "unknown"
fn classify_stage(core: &Value) -> &'static str {
    let Some(msgs) = core.get("messages").and_then(Value::as_array) else {
        return "unknown";
    };
    match msgs.last().and_then(|m| m.get("role")).and_then(Value::as_str) {
        Some("tool") => "tool",
        Some("user") => {
            let has_history = msgs.iter().any(|m| {
                matches!(m.get("role").and_then(Value::as_str), Some("assistant") | Some("tool"))
            });
            if has_history { "main" } else { "main_first" }
        }
        _ => "unknown",
    }
}

/// 消息 content 文本提取：字符串直取；数组形态（多模态 parts）拼接各 part 的
/// text 字段（非文本部件忽略）
fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// 会话分组键（issue #149 P2）：取前 2 条消息（role|content| 拼接）SHA256 前
/// 8 字节 hex，"cv|" 前缀（3.8.5 审查 L1 由 4 字节升级，降碰撞误归并）。不复用
/// sticky 指纹（pool_session_key 取前 3 条窗口，
/// 轮 2+ 起 assistant/tool 消息挤入后跨轮不稳定）；前 2 条为对话开场白，多轮间
/// 稳定不变。
fn conversation_key(core: &Value) -> String {
    let empty: Vec<Value> = Vec::new();
    let msgs = core.get("messages").and_then(Value::as_array).unwrap_or(&empty);
    let mut feed = String::new();
    for m in msgs.iter().take(2) {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let text = m.get("content").map(content_text).unwrap_or_default();
        feed.push_str(role);
        feed.push('|');
        feed.push_str(&text);
        feed.push('|');
    }
    let digest = Sha256::digest(feed.as_bytes());
    // 3.8.5 审查 L1：取 8 字节（64-bit）——4 字节生日碰撞约 6.5 万条开场白即过半，
    // 碰撞会把两个不同会话在保留期窗口内永久归并且无法拆分。升级边界说明：存量
    // 行仍是 4 字节键，跨升级边界的同一会话会拆成两条展示，90 天保留期内自愈
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("cv|{hex}")
}

/// 末条用户消息预览（会话明细展示用）：倒序找首条 user 消息，content 文本截
/// 前 200 字符（与 qoder preview 口径一致）
fn last_user_preview(core: &Value) -> String {
    let empty: Vec<Value> = Vec::new();
    let msgs = core.get("messages").and_then(Value::as_array).unwrap_or(&empty);
    msgs.iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|m| m.get("content"))
        .map(content_text)
        .map(|t| t.chars().take(200).collect::<String>())
        .unwrap_or_default()
}

/// 组内选下一上游：粘性命中优先（跳过计数器；粘住条目已 tried 或被 Key 白名单
/// 排除时忽略重选），否则组内加权轮询（pick_with_state，熔断中/已试/白名单外
/// 条目排除——A1/M-2 与预检侧 dispatch::pool_health 同口径）
fn pick_next(
    state: &Arc<ApiSharedState>,
    group: &[CustomModel],
    tried: &HashSet<String>,
    session_key: Option<&String>,
    canonical: &str,
    allowed: Option<&HashSet<String>>,
) -> Option<CustomModel> {
    if let Some(sk) = session_key {
        if let Some(id) = custom_lb::sticky_upstream(state, sk) {
            if !tried.contains(&id) && allowed.map_or(true, |set| set.contains(&id)) {
                if let Some(cm) = group.iter().find(|m| m.id == id) {
                    return Some(cm.clone());
                }
            }
        }
    }
    custom_lb::pick_with_state(state, canonical, group, tried, allowed)
}

/// 命中 Key 的 custom 池白名单（A1/M-2 路由侧口径）。与 dispatch::key_allowed_for
/// 对 custom 池结果等价：未绑定且非 mixed 的旧 Key，pool_constraints("custom")
/// 因 constrains_pool 仅认绑定池/buddy 而天然返回 None，无需再走门控。
/// None = 不感知白名单；Some(集) = 白名单外 cm.id 一律不选。
fn key_allowed_for_custom(state: &Arc<ApiSharedState>, key_id: &str) -> Option<HashSet<String>> {
    super::api_keys::constraints_for(&state.data_dir, key_id)
        .and_then(|rk| rk.pool_constraints("custom"))
        .and_then(|c| c.allowed)
}

/// 连通性探活（custom_model_test 命令底层）：向自定义上游发一条最小 chat 请求
/// （max_tokens=16 + stream:true，与网关同款 SSE 处理），返回成功摘要 / 失败原因。
/// 阻塞调用——调用方需放入 spawn_blocking 并外加超时（命令层 30s）。
/// B3 审查修复：走 probe_agent 独立短超时（20s），命令层超时后不再有长残留线程
pub fn probe(cm: &CustomModel) -> Result<String, String> {
    let body = json!({
        "model": cm.name,
        "messages": [{"role": "user", "content": "ping"}],
        "max_tokens": 16,
        "stream": true,
    })
    .to_string()
    .into_bytes();
    let reader = send_request(&probe_agent(), cm, &body).map_err(|(status, resp_body)| {
        let preview: String = resp_body.chars().take(200).collect();
        if preview.is_empty() {
            format!("上游返回 status {status}（无响应体；请检查 API 地址与 Key）")
        } else {
            format!("上游返回 status {status}：{preview}")
        }
    })?;
    let lines = wb_upstream::lines_with_first_byte_timeout(reader)
        .map_err(|_| "10 秒内未收到上游响应（首字超时）".to_string())?;
    let (resp, error_info, _eof_truncated) =
        wb_sse::aggregate(lines, &format!("probe-{}", now_ts()), None);
    match (resp, error_info) {
        (Some(r), None) => {
            let content = r
                .pointer("/choices/0/message/content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let preview: String = content.chars().take(40).collect();
            if preview.is_empty() {
                Ok("连通成功（上游返回空内容）".to_string())
            } else {
                Ok(format!("连通成功：{preview}"))
            }
        }
        (None, Some((code, msg))) => Err(format!("上游流内错误 code={code}：{msg}")),
        _ => Err("上游返回为空（未产出任何 completion）".to_string()),
    }
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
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

fn set_last_error(state: &Arc<ApiSharedState>, msg: String) {
    *state.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
}

// ==================== 流式（上游组轮换） ====================

#[allow(clippy::too_many_arguments)]
pub fn custom_stream_chat(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    group: Vec<CustomModel>,
    start_ts: Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel(64);

    // 批次 D-1 线程隔离：流任务迁入专用阻塞池（见 mod.rs stream_runtime 注释）
    super::stream_runtime().spawn_blocking(move || {
        let _inflight = guard; // 随后台任务存续至流结束（§4.5）
        let chat_id = chat_id_for(proto);
        // 请求日志附带：API Key 展示名 + 自定义模型名（即"账号"，匿名 → "-"）
        let key_name = super::api_keys::key_name_for(&state.data_dir, &key_id);

        // SSE keep-alive 15s：防中间层回收长流（与 WB/solo 路径同策略）。
        // P1 修复：与 routes.rs 同款 watch + DoneSignal 方案，替换旧 AtomicBool
        // 15s 轮询（流终结最多被拖延 15s）；主任务结束（Drop，含 panic 展开）
        // → ticker select! 退出 → sender 全部关闭 → 流正常终结
        let (done_tx, mut done_rx) = tokio::sync::watch::channel(false);
        let _done = super::routes::DoneSignal(done_tx);
        {
            let tx2 = tx.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            if tx2
                                .send(Ok(bytes::Bytes::from(": keep-alive\n\n")))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        // 主任务已结束：ticker 退出，放行流终结
                        _ = done_rx.changed() => break,
                    }
                }
            });
        }

        // 组执行骨架：loop 外解析 body 一次（每次 attempt 按所选条目重建）；
        // 轮换上限 min(N, 3)（与 wb/qoder 轮换耗尽口径一致）
        let prepared_core = parse_body_once(&body_vec);
        let session_key = super::dispatch::pool_session_key(&prepared_core);
        // issue #149 P1/P2：请求阶段分类 + 会话上下文（loop 外一次，全 attempt 共用；
        // 组内轮换重发同一请求体，阶段/会话键/预览不随 attempt 变化）
        let stage = classify_stage(&prepared_core);
        let session_ctx = super::usage::CustomSessionCtx {
            session_id: conversation_key(&prepared_core),
            stage,
            uid: key_id.clone(),
            key_name: key_name.clone(),
            preview: last_user_preview(&prepared_core),
        };
        let canonical = super::unified_catalog::canonical_id(&model);
        let mut tried: HashSet<String> = HashSet::new();
        let max_attempts = group.len().min(3);
        let mut attempt = 0usize;
        let mut last_err = String::from("自定义上游组内无可用条目");
        // A1/M-2：命中 Key 的 custom 白名单 loop 外解析一次（constraints_for 缓存读）
        let allowed = key_allowed_for_custom(&state, &key_id);

        loop {
            let Some(cm) = pick_next(&state, &group, &tried, session_key.as_ref(), &canonical, allowed.as_ref())
            else {
                // 组内全熔断/已试尽/白名单排除（pool_health 前置下理论不可达，防御性兜底）
                set_last_error(&state, format!("custom model={} group exhausted", model));
                state.logger.log_request_stage(
                    "custom", "POST", proto.log_path(), &model, true, 503, "custom",
                    start_ts.elapsed().as_millis() as u64, &key_name, "-", Some(stage), Some(&last_err),
                );
                state.logger.log_debug_line(format!(
                    "[DEBUG] UPSTREAM_GROUP_EXHAUSTED tried={} pool=custom model={} 组内无可用上游（全熔断或已试尽）",
                    tried.len(),
                    model,
                ));
                send_stream_error(&tx, proto, 503, &last_err);
                break;
            };
            tried.insert(cm.id.clone());
            let acct_name = acct_display(&cm);
            let prepared = rebuild_body(&prepared_core, &cm);

            match make_custom_request(&cm, &prepared) {
                Err((status, resp_body)) => {
                    // HTTP 层失败（连接拒绝/3s 超时在 send_bytes 即返回）——
                    // 未向客户端产出任何字节，可轮换
                    custom_lb::note_circuit_failure(&cm.id, classify_failure(status));
                    let duration_ms = start_ts.elapsed().as_millis() as u64;
                    state.record_usage_custom(&model, &key_id, false, true, duration_ms, 0, 0, &session_ctx);
                    let preview: String = resp_body.chars().take(200).collect();
                    last_err = format!("自定义上游错误（status {}）：{}", status, preview);
                    set_last_error(&state, format!("custom model={} status={} body={}", model, status, preview));
                    state.logger.log_request_stage(
                        "custom", "POST", proto.log_path(), &model, true, status, "custom",
                        duration_ms, &key_name, &acct_name, Some(stage), Some(&format!("upstream status={}", status)),
                    );
                    attempt += 1;
                    if attempt >= max_attempts {
                        state.logger.log_debug_line(format!(
                            "[DEBUG] UPSTREAM_GROUP_EXHAUSTED tried={} pool=custom model={} reasons=[status={}]",
                            tried.len(),
                            model,
                            status,
                        ));
                        send_stream_error(&tx, proto, status as i64, &last_err);
                        break;
                    }
                    // 换组内下一上游
                }
                Ok(reader) => match wb_upstream::lines_with_first_byte_timeout_interruptible(reader) {
                    Err(()) => {
                        // 首字超时（F-34 语义）：10s 内上游未产出任何字节 → 可轮换
                        custom_lb::note_circuit_failure(&cm.id, FailKind::Server);
                        let duration_ms = start_ts.elapsed().as_millis() as u64;
                        state.record_usage_custom(&model, &key_id, false, true, duration_ms, 0, 0, &session_ctx);
                        state.logger.log_request_stage(
                            "custom", "POST", proto.log_path(), &model, true, 504, "custom",
                            duration_ms, &key_name, &acct_name, Some(stage), Some("first byte timeout"),
                        );
                        last_err = "自定义上游 10 秒内未响应（首字超时）".into();
                        attempt += 1;
                        if attempt >= max_attempts {
                            state.logger.log_debug_line(format!(
                                "[DEBUG] UPSTREAM_GROUP_EXHAUSTED tried={} pool=custom model={} reasons=[first byte timeout]",
                                tried.len(),
                                model,
                            ));
                            send_stream_error(&tx, proto, 504, &last_err);
                            break;
                        }
                    }
                    Ok(lines) => {
                        // 可中断行源：stream_forward_ex 停滞期间周期性检查客户端断连。
                        // 自定义上游无 namespace 展平编码 → 空集合禁用编码名拆分（审查 F4）
                        // B1：迁 stream_forward_ex——failed_inline = 流内失败
                        // （response.failed / error 帧）已就地透传客户端，此时 error_info
                        // 恒 None，旧三元组仅凭 is_none() 会把流内失败误判成功；
                        // eof_truncated 沿用 macos_main（审查 #6，记账/日志标注截断）
                        let (error_info, sent_any, failed_inline, up_usage, eof_truncated) =
                            wb_sse::stream_forward_ex(
                                lines, &tx, proto, &chat_id, &model, &std::collections::HashSet::new(), None,
                            );
                        let duration_ms = start_ts.elapsed().as_millis() as u64;
                        // 记账成功口径（对齐 wb_route）：无流内错误且未流内失败
                        let ok = error_info.is_none() && !failed_inline;
                        {
                            // 宽口径提取（别名 + 字符串数字形态，审查 P2）
                            let (pt, ct) = up_usage.as_ref().map(wb_sse::u64_pair).unwrap_or((0, 0));
                            // M4 审查修复：缓存读 tokens 旁路入账（未下发得 0 不入账）
                            state.record_usage_cached(
                                super::usage::UsageBucket::Custom,
                                up_usage.as_ref().map(wb_sse::cached_tokens_of).unwrap_or(0),
                            );
                            // B1 审查修复：failed_inline 时 error_info=None 但非成功
                            state.record_usage_custom(
                                &model, &key_id, ok, true,
                                duration_ms, pt, ct, &session_ctx,
                            );
                        }
                        if failed_inline {
                            // 流内失败已透传客户端（wb_route 同口径）：不重试、不清熔断、
                            // 不绑粘性、亦不记账熔断——错误已原样给到客户端，内容类失败
                            // 计入冷却会造成上游过度冷却
                            state.logger.log_request_stage(
                                "custom", "POST", proto.log_path(), &model, true, 200, "custom",
                                duration_ms, &key_name, &acct_name, Some(stage), Some("流内失败已透传客户端"),
                            );
                            break;
                        }
                        match error_info {
                            None => {
                                // （合并清理：此臂内原残留一段 failed_inline 处理——已在
                                // 上方 failed_inline 分支 break，永不可达，属两侧同名修复
                                // 叠加残留；wb_route.rs 的同名块无提前 break，非死代码，
                                // 勿连带删除）
                                // 成功：清熔断 + 记会话粘上游
                                custom_lb::clear_circuit(&cm.id);
                                if let Some(sk) = &session_key {
                                    custom_lb::record_sticky_upstream(&state, sk, &cm.id);
                                }
                                state.logger.log_request_stage(
                                    "custom", "POST", proto.log_path(), &model, true, 200, "custom",
                                    duration_ms, &key_name, &acct_name, Some(stage),
                                    // B1 审查修复：EOF 截断的成功行标注截断（与上游原貌不符，排障可观测）
                                    eof_truncated.then(|| "上游 EOF 截断（未收到 Done），已按协议补齐终止帧"),
                                );
                                break;
                            }
                            Some((code, msg)) => {
                                // P2-2：传输层掐断（账号无关传输故障，wb_sse 直连
                                // InterruptibleLines 哨兵上抛）——不熔断该上游；未流出 →
                                // 换组内下一上游；已流出 → 就地收尾（终止帧已由
                                // stream_forward_ex EOF-with-content 分支补发）
                                if super::is_transport_cut(code, &msg) {
                                    last_err = format!("code={code} msg={msg}");
                                    // 观测口径对齐业务错误分支：掐断同样写 last_error，
                                    // 管理端「最后错误」不因错误类别分裂
                                    set_last_error(&state, format!("custom model={} code={} msg={}", model, code, msg));
                                    state.logger.log_request_stage(
                                        "custom", "POST", proto.log_path(), &model, true, 200, "custom",
                                        duration_ms, &key_name, &acct_name, Some(stage), Some(&msg),
                                    );
                                    attempt += 1;
                                    if sent_any || attempt >= max_attempts {
                                        if !sent_any {
                                            send_stream_error(&tx, proto, code, &msg);
                                        }
                                        break;
                                    }
                                    continue; // 换组内下一上游
                                }
                                custom_lb::note_circuit_failure(&cm.id, FailKind::Server);
                                last_err = format!("code={code} msg={msg}");
                                set_last_error(&state, format!("custom model={} code={} msg={}", model, code, msg));
                                state.logger.log_request_stage(
                                    "custom", "POST", proto.log_path(), &model, true, 200, "custom",
                                    duration_ms, &key_name, &acct_name, Some(stage),
                                    // 审查修复（M-3）：失败 attempt 错误标注带上游业务码
                                    Some(&format!("upstream code={} msg={}", code, msg)),
                                );
                                // SSE 铁律：sent_any 后就地收尾，不轮换（不拼第二份响应）
                                attempt += 1;
                                if sent_any || attempt >= max_attempts {
                                    if !sent_any {
                                        state.logger.log_debug_line(format!(
                                            "[DEBUG] UPSTREAM_GROUP_EXHAUSTED tried={} pool=custom model={} reasons=[stream error code={}]",
                                            tried.len(),
                                            model,
                                            code,
                                        ));
                                        send_stream_error(&tx, proto, code, &msg);
                                    }
                                    break;
                                }
                                // !sent_any → 换组内下一上游
                            }
                        }
                    }
                },
            }
        }
    });

    let stream = ReceiverStream::new(rx);
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("internal server error"))
                .unwrap()
        })
}

// ==================== 非流式（上游组轮换） ====================

#[allow(clippy::too_many_arguments)]
pub async fn custom_aggregate_chat(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    group: Vec<CustomModel>,
    stream: bool,
    start_ts: Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
) -> Response {
    // 闭包 move 后外层协议转换仍需模型名，提前克隆
    let model_outer = model.clone();
    // P2 修复：非流式聚合为长阻塞上游读取（首字超时 10s + 全量读入），
    // 与 WB/solo 聚合同口径迁入 stream_runtime 专用阻塞池，不占主池短任务槽
    let result = super::stream_runtime().spawn_blocking(move || {
        let _inflight = guard; // 随聚合完成释放（§4.5）
        // 请求日志附带：API Key 展示名 + 自定义模型名（即"账号"，匿名 → "-"）
        let key_name = super::api_keys::key_name_for(&state.data_dir, &key_id);
        // A1 审查修复：Key 白名单约束传入组内选路（含粘性命中过滤）
        let allowed = key_allowed_for_custom(&state, &key_id);
        let prepared_core = parse_body_once(&body_vec);
        let session_key = super::dispatch::pool_session_key(&prepared_core);
        // issue #149 P1/P2：请求阶段分类 + 会话上下文（loop 外一次，全 attempt 共用）
        let stage = classify_stage(&prepared_core);
        let session_ctx = super::usage::CustomSessionCtx {
            session_id: conversation_key(&prepared_core),
            stage,
            uid: key_id.clone(),
            key_name: key_name.clone(),
            preview: last_user_preview(&prepared_core),
        };
        let canonical = super::unified_catalog::canonical_id(&model);
        let mut tried: HashSet<String> = HashSet::new();
        let max_attempts = group.len().min(3);
        let mut attempt = 0usize;
        let mut last_err = String::from("自定义上游组内无可用条目");
        // 终态 HTTP 状态码（审查修复 M-2：与流式路径口径对齐——组耗尽 503 /
        // 上游 HTTP 错误透传 status / 首字超时 504 / 空响应与流内错误 502，
        // 不再一律 502，客户端可按状态码区分失败类别）
        let mut last_status = 503u16;

        loop {
            let Some(cm) = pick_next(&state, &group, &tried, session_key.as_ref(), &canonical, allowed.as_ref())
            else {
                // 组内全熔断/已试尽/白名单排除（pool_health 前置下理论不可达，防御性兜底）；
                // [DEBUG] 排障行由 loop 后收尾统一落（此处 break 即达，不重复）
                set_last_error(&state, format!("custom model={} group exhausted", model));
                state.logger.log_request_stage(
                    "custom", "POST", proto.log_path(), &model, stream, 503, "custom",
                    start_ts.elapsed().as_millis() as u64, &key_name, "-", Some(stage), Some(&last_err),
                );
                break;
            };
            tried.insert(cm.id.clone());
            let acct_name = acct_display(&cm);
            let prepared = rebuild_body(&prepared_core, &cm);

            let reader = match make_custom_request(&cm, &prepared) {
                Ok(r) => r,
                Err((status, resp_body)) => {
                    custom_lb::note_circuit_failure(&cm.id, classify_failure(status));
                    let duration_ms = start_ts.elapsed().as_millis() as u64;
                    state.record_usage_custom(&model, &key_id, false, stream, duration_ms, 0, 0, &session_ctx);
                    let preview: String = resp_body.chars().take(200).collect();
                    last_err = format!("自定义上游错误（status {}）：{}", status, preview);
                    set_last_error(&state, format!("custom model={} status={} body={}", model, status, preview));
                    state.logger.log_request_stage(
                        "custom", "POST", proto.log_path(), &model, stream, status, "custom",
                        duration_ms, &key_name, &acct_name, Some(stage), Some(&format!("upstream status={}", status)),
                    );
                    attempt += 1;
                    if attempt >= max_attempts {
                        last_status = status;
                        break;
                    }
                    continue; // 换组内下一上游
                }
            };
            // P2-2：tracked 行源 + 槽——聚合 EOF 掐断可识别，截断响应不得当成功交付
            let read_slot = wb_upstream::new_read_err_slot();
            let lines = match wb_upstream::lines_with_first_byte_timeout_tracked(reader, read_slot.clone()) {
                Ok(l) => l,
                Err(fail) => {
                    custom_lb::note_circuit_failure(&cm.id, FailKind::Server);
                    let duration_ms = start_ts.elapsed().as_millis() as u64;
                    state.record_usage_custom(&model, &key_id, false, stream, duration_ms, 0, 0, &session_ctx);
                    // 3.9.7 审查修复：按 FirstByteFail 分类报错——Dead（首行前
                    // IO/EOF，连接即败）此前笼统报「10 秒内未响应」，误导排障方向
                    let (stage_note, err_text) = match fail {
                        wb_upstream::FirstByteFail::Timeout =>
                            ("first byte timeout", "自定义上游 10 秒内未响应（首字超时）"),
                        wb_upstream::FirstByteFail::Dead => (
                            "connection dead before first byte",
                            "自定义上游连接失败（首行前 IO 错误/EOF，连接即败）",
                        ),
                    };
                    state.logger.log_request_stage(
                        "custom", "POST", proto.log_path(), &model, stream, 504, "custom",
                        duration_ms, &key_name, &acct_name, Some(stage), Some(stage_note),
                    );
                    last_err = err_text.into();
                    attempt += 1;
                    if attempt >= max_attempts {
                        last_status = 504;
                        break;
                    }
                    continue;
                }
            };
            let (resp, error_info, _eof_truncated) =
                wb_sse::aggregate(lines, &format!("chatcmpl-{}", now_ts()), None);
            // P2-2：读错误槽合并——掐断丢弃部分响应，换组内下一上游。空完成
            // 哨兵同样覆盖（审查修复，与 wb_route::aggregate_with_transport_cut
            // 同口径：零内容掐断不得计入空完成指纹，否则轮换耗尽可误判
            // CHANNEL_FINGERPRINT_BLOCK）；业务错误保留
            let (resp, error_info) = match super::transport_cut_from_slot(&read_slot) {
                Some(cut) => match error_info {
                    None => (None, Some(cut)),
                    Some((c, m)) if super::is_empty_completion(c, &m) => (None, Some(cut)),
                    other => (resp, other),
                },
                None => (resp, error_info),
            };
            let duration_ms = start_ts.elapsed().as_millis() as u64;
            match (resp, error_info) {
                (Some(mut r), None) => {
                    r["model"] = json!(model);
                    // 宽口径提取（别名 + 字符串数字形态，审查 P2）
                    let (pt, ct) = r.get("usage").map(wb_sse::u64_pair).unwrap_or((0, 0));
                    // M4 审查修复：缓存读 tokens 旁路入账（未下发得 0 不入账）
                    state.record_usage_cached(
                        super::usage::UsageBucket::Custom,
                        r.get("usage").map(wb_sse::cached_tokens_of).unwrap_or(0),
                    );
                    state.record_usage_custom(&model, &key_id, true, stream, duration_ms, pt, ct, &session_ctx);
                    state.logger.log_request_stage(
                        "custom", "POST", proto.log_path(), &model, stream, 200, "custom", duration_ms,
                        &key_name, &acct_name, Some(stage), None,
                    );
                    // 成功：清熔断 + 记会话粘上游
                    custom_lb::clear_circuit(&cm.id);
                    if let Some(sk) = &session_key {
                        custom_lb::record_sticky_upstream(&state, sk, &cm.id);
                    }
                    return Ok(r);
                }
                (None, Some((code, msg))) => {
                    // P2-2：传输层掐断（账号无关传输故障）——不熔断该上游（模型
                    // 服务本身健康）；丢弃部分响应（已在上方合并时置 None），
                    // 换组内下一上游重试
                    if super::is_transport_cut(code, &msg) {
                        state.record_usage_custom(&model, &key_id, false, stream, duration_ms, 0, 0, &session_ctx);
                        // 观测口径对齐业务错误分支（同流式掐断分支）
                        set_last_error(&state, format!("custom model={} code={} msg={}", model, code, msg));
                        state.logger.log_request_stage(
                            "custom", "POST", proto.log_path(), &model, stream, 200, "custom",
                            duration_ms, &key_name, &acct_name, Some(stage), Some(&msg),
                        );
                        last_err = msg;
                        attempt += 1;
                        if attempt >= max_attempts {
                            break;
                        }
                        continue;
                    }
                    custom_lb::note_circuit_failure(&cm.id, FailKind::Server);
                    state.record_usage_custom(&model, &key_id, false, stream, duration_ms, 0, 0, &session_ctx);
                    set_last_error(&state, format!("custom model={} code={} msg={}", model, code, msg));
                    state.logger.log_request_stage(
                        "custom", "POST", proto.log_path(), &model, stream, 200, "custom",
                        duration_ms, &key_name, &acct_name, Some(stage),
                        // 审查修复（M-3）：失败 attempt 错误标注带上游业务码，
                        // 排障时不被 200（上游 HTTP 层真实状态）误导
                        Some(&format!("upstream code={} msg={}", code, msg)),
                    );
                    // 本地聚合未向客户端产出任何字节 → 可安全轮换
                    last_err = msg;
                    attempt += 1;
                    if attempt >= max_attempts {
                        // 流内业务码非 HTTP 状态语义 → 终态按 502 报客户端
                        last_status = 502;
                        break;
                    }
                }
                _ => {
                    custom_lb::note_circuit_failure(&cm.id, FailKind::Server);
                    state.record_usage_custom(&model, &key_id, false, stream, duration_ms, 0, 0, &session_ctx);
                    state.logger.log_request_stage(
                        "custom", "POST", proto.log_path(), &model, stream, 502, "custom",
                        duration_ms, &key_name, &acct_name, Some(stage), Some("empty response"),
                    );
                    last_err = "自定义上游返回为空".into();
                    attempt += 1;
                    if attempt >= max_attempts {
                        last_status = 502;
                        break;
                    }
                }
            }
        }
        // 组内全试完仍失败 → [DEBUG] 排障摘要（§8，对齐 Trae 耗尽 [DEBUG] 口径）
        state.logger.log_debug_line(format!(
            "[DEBUG] UPSTREAM_GROUP_EXHAUSTED tried={} pool=custom model={} stream={} last={}",
            tried.len(),
            model,
            stream,
            last_err,
        ));
        Err((last_status, last_err))
    })
    .await;

    match result {
        Ok(Ok(resp)) => {
            let body = match proto {
                Protocol::Anthropic => wb_sse::completion_to_anthropic(
                    &resp,
                    &format!("msg_{}", now_ts()),
                    &model_outer,
                    None,
                ),
                Protocol::OpenAiText => wb_sse::completion_to_text(&resp, &model_outer),
                Protocol::Responses => super::wb_responses::completion_to_responses(
                    &resp,
                    &format!("resp_{}", now_ts()),
                    &model_outer,
                ),
                Protocol::OpenAi => resp,
            };
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap_or_else(|_| {
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("internal server error"))
                        .unwrap()
                })
        }
        Ok(Err((status, msg))) => {
            // 审查修复（M-2）：终态状态码与流式路径口径对齐（组耗尽 503 / 上游
            // HTTP 错误透传 / 首字超时 504 / 空响应与流内错误 502），不再一律 502
            let sc = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            match proto {
                Protocol::Anthropic => anthropic_error(sc, "api_error", &msg),
                _ => openai_error(sc, "upstream_error", &msg),
            }
        }
        Err(e) => openai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &format!("task join error: {}", e),
        ),
    }
}

// ==================== 测试（§5.3 验收：轮换端到端） ====================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// 本地 mock OpenAI 兼容 SSE 上游：首个连接回 401，第二个连接回 200 SSE
    /// （单上游 401、另一上游 200 → 组内轮换客户端无感，方案 §5.3 验收用例）
    fn mock_upstream() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for (i, conn) in listener.incoming().enumerate() {
                let Ok(mut s) = conn else { break };
                // 读完整个请求（头部 + content-length 指定的 body）：单次 read 可能只
                // 收到头部，写完响应立即 drop 会因接收缓冲残留未读数据触发 RST，与
                // 响应竞争 → 客户端偶发「远程主机强迫关闭」（Windows 回环，全量跑
                // 时偶现 flaky）。收齐后再响应 + FIN 关闭，竞态消除
                let mut req: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                while !read_request_complete(&req) {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&chunk[..n]),
                    }
                }
                let resp: &[u8] = if i == 0 {
                    b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
                      data: {\"id\":\"cmock\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n\
                      data: {\"id\":\"cmock\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                      data: [DONE]\n\n"
                };
                let _ = s.write_all(resp);
                let _ = s.flush();
                if i >= 1 {
                    break; // 只服务两个连接（两个 attempt）
                }
            }
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    /// 请求是否收齐：见到头部结束标记且累计字节数达到 content-length（无 body 视为收齐）
    fn read_request_complete(req: &[u8]) -> bool {
        let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4) else {
            return false;
        };
        let content_length = std::str::from_utf8(&req[..end])
            .ok()
            .and_then(|h| {
                h.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(0);
        req.len() >= end + content_length
    }

    fn cm(id: &str, base_url: &str) -> CustomModel {
        CustomModel {
            id: id.into(),
            name: "mock-model".into(),
            base_url: base_url.into(),
            api_key: format!("key-{id}"),
            enabled: true,
            ..Default::default()
        }
    }

    /// 端到端轮换（§5.3 验收「一条 401 时请求自动落到另一条且客户端无感」）：
    /// 组 = [401 上游, 200 上游] → 客户端收到 200 与内容 "ok"；401 条目落 Auth 长窗；
    /// 200 条目熔断被清除且记会话粘上游
    #[tokio::test]
    async fn t01_rotation_401_then_200_client_unaware() {
        let dir = std::env::temp_dir().join(format!("twa_custom_route_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = std::sync::Arc::new(super::super::test_shared_state(dir.clone()));
        let base = mock_upstream();
        let group = vec![cm("cm-mock00000001", &base), cm("cm-mock00000002", &base)];

        let resp = custom_aggregate_chat(
            state.clone(),
            br#"{"model":"mock-model","messages":[{"role":"user","content":"hi"}]}"#.to_vec(),
            "mock-model".into(),
            group,
            false,
            Instant::now(),
            Protocol::OpenAi,
            "kid".into(),
            state.inflight_guard(),
        )
        .await;

        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(
            status,
            StatusCode::OK,
            "401 后必须轮换到第二上游成功；响应体：{}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            body.pointer("/choices/0/message/content").and_then(Value::as_str),
            Some("ok"),
            "客户端无感拿到第二上游内容"
        );
        // 首选条目必须进入熔断表（全量并行下首连可能偶发传输层失败 → Server
        // 30s 窗而非 Auth 600s 窗；Auth 分类由 t02 纯函数断言 + custom_lb::t05
        // 覆盖，此处只断言「失败已记账、冷却中」这一轮换前提）
        let snap = custom_lb::circuit_snapshot();
        let hit = snap
            .iter()
            .find(|(id, _, _)| id == "cm-mock00000001")
            .expect("失败条目必须进入熔断表");
        assert!(hit.2 > 0 && hit.2 <= 600, "冷却窗口合理，实际 {}s", hit.2);
        // 成功条目熔断清除
        assert!(!custom_lb::circuit_open("cm-mock00000002"), "成功即清熔断");
        custom_lb::clear_circuit("cm-mock00000001");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 失败分类纯函数（§5.2 约束 3）：401/403/402 → Auth（长窗），其余 → Server
    #[test]
    fn t02_classify_failure_matrix() {
        assert!(matches!(classify_failure(401), FailKind::Auth));
        assert!(matches!(classify_failure(403), FailKind::Auth));
        assert!(matches!(classify_failure(402), FailKind::Auth));
        assert!(matches!(classify_failure(429), FailKind::Server));
        assert!(matches!(classify_failure(500), FailKind::Server));
        assert!(matches!(classify_failure(502), FailKind::Server));
        assert!(matches!(classify_failure(504), FailKind::Server));
    }
}
