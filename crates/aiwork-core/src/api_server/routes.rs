use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{json, Value};
use tokio_stream::wrappers::ReceiverStream;

use super::custom_route;
use super::dispatch::{self, DispatchError, TargetPool};
use super::efforts;
use super::retry::{is_access_rejected_error, retry_plan, RetryAction};
use super::sse;
use super::unified_catalog;
use super::usage::{extract_tokens, KeyId};
use super::wb_catalog;
use super::wb_model_route;
use super::wb_route;
use super::wb_sticky::SessionKey;
use super::{classify_solo_error, classify_trae_error, streaming_agent, ApiSharedState, ErrKind,
            InflightGuard,
            AGENT_HOST, APP_ID, REFERER_BASE};

const MAX_ROTATE: usize = 3;
/// 请求体上限（issue #21/#138；issue #181 默认回调 32MiB）：axum `Bytes` 提取器
/// 受 DefaultBodyLimit 约束（默认 2MiB），build_router 已显式放开到本函数返回值，
/// 两处阈值必须一致。issue #138 曾默认 32MiB→8MiB，但 agent CLI（DSH 等）每轮
/// 全量重发会话历史 + 工具输出，大仓库场景稳定超 8MiB 被 413 拒绝且被客户端
/// 误判为「超出上下文窗口」（issue #181）——默认回调 32MiB（#138 引入环境变量前
/// 的历史默认）；可用 `AIWORK_MAX_BODY_BYTES` 环境变量覆盖，clamp [256KiB, 64MiB]；
/// OnceLock 缓存避免每请求重复读环境变量
pub(super) fn max_body_bytes() -> usize {
    static CACHE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        const DEFAULT: usize = 32 << 20;
        const MIN: usize = 256 << 10;
        const MAX: usize = 64 << 20;
        let Some(raw) = std::env::var("AIWORK_MAX_BODY_BYTES").ok() else {
            return DEFAULT;
        };
        let raw = raw.trim();
        match raw.parse::<usize>() {
            Ok(n) if n >= MIN && n <= MAX => n,
            Ok(n) => {
                let clamped = n.clamp(MIN, MAX);
                eprintln!(
                    "[aiwork] AIWORK_MAX_BODY_BYTES={raw} 超出 [{},{}]，已钳制为 {clamped} 字节",
                    fmt_size_human(MIN),
                    fmt_size_human(MAX)
                );
                clamped
            }
            Err(_) => {
                eprintln!("[aiwork] AIWORK_MAX_BODY_BYTES={raw} 非法，回退默认 {DEFAULT} 字节");
                DEFAULT
            }
        }
    })
}

/// 字节数人读格式（issue #138 审查修复）：整 MiB → "32MB"，否则 KiB；
/// 与 body_too_large_msg 既有口径一致（仅用于整 KiB 值）
fn fmt_size_human(n: usize) -> String {
    if n != 0 && n % (1 << 20) == 0 {
        format!("{}MB", n >> 20)
    } else {
        format!("{}KiB", n >> 10)
    }
}

/// 请求体超限文案（issue #21；issue #181 补自助指引）：由阈值推导，避免调整后
/// 文案脱节；非整 MiB 配置自适应 KiB 展示（如 256KiB → "256KiB"，避免右移截断成
/// "0MB"）。附环境变量指引——issue #181 实证 agent CLI 用户把 413
/// `request_too_large` 误判为「超出上下文窗口」，报错里给出自救路径可免开 issue
pub(super) fn body_too_large_msg() -> String {
    format!(
        "request body exceeds {} limit; set environment variable AIWORK_MAX_BODY_BYTES (bytes, up to {}) to raise it",
        fmt_size_human(max_body_bytes()),
        fmt_size_human(64 << 20),
    )
}

/// issue #138：首字对冲的大 body 门槛（Trae/WB/Qoder 三池共用）——超过该值时
/// 跳过对冲：对冲需全量快照 + 按对冲账号整包重建，超大请求下瞬时内存放大
/// 得不偿失；与 max_body_bytes 的 MIN 同值，正常对话远小于此，被跳过的恰是
/// 内存高风险请求
pub(super) const HEDGE_SKIP_BODY_BYTES: usize = 256 << 10;

/// 客户端协议：决定响应/流事件的输出格式（请求侧均已统一转为 OpenAI 内部格式）
#[derive(Clone, Copy, PartialEq)]
pub enum Protocol {
    OpenAi,
    /// OpenAI legacy text completions（/v1/completions）
    OpenAiText,
    Anthropic,
    /// Codex Responses API（/v1/responses，T4.1/F-40）
    Responses,
}

impl Protocol {
    pub(super) fn log_path(self) -> &'static str {
        match self {
            Protocol::OpenAi => "/v1/chat/completions",
            Protocol::OpenAiText => "/v1/completions",
            Protocol::Anthropic => "/v1/messages",
            Protocol::Responses => "/v1/responses",
        }
    }
}

/// 安全获取 Mutex 锁：若锁被毒化（panic 导致），仍恢复内部数据继续运行
fn safe_lock<'a, T>(m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// keep-alive 退出信号（P1 修复）：主任务（spawn_blocking）结束时 Drop 触发
/// watch 通知，ticker 收到后退出 → sender 全部关闭 → 流可正常终结。
/// Drop 兜底覆盖 panic 展开与提前 return 路径。
/// pub(super)：WB / Custom 流式路径（wb_route.rs / custom_route.rs）复用同一方案
pub(super) struct DoneSignal(pub(super) tokio::sync::watch::Sender<bool>);

impl Drop for DoneSignal {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// 聚合路径失败（P1 修复1）：区分「无健康账号」（维持原 503/格式）、
/// 「Fatal 上游错误透传」（携带上游状态码与错误体摘要）以及 Trae 池级拒绝移交
enum AggregateFail {
    NoHealthy(String),
    Upstream(u16, String),
    /// T6a：上下文长度超限（如 Trae SSE code=4026 / HTTP 400 context_length），
    /// 须返回 HTTP 400 + OpenAI `context_length_exceeded` / Anthropic `invalid_request_error`，
    /// 绝不冷却账号或落入 503 `no_healthy_account`
    ContextLength(String),
    /// F-81 跨池移交已成功（仅 Sse 出口）：剩余流生命周期已移交接收池，
    /// 调用方无需任何收尾（错误帧/HTTP 错误均不再发）
    Transferred,
    /// issue #327：Trae 池级策略拒绝（403 access_rejected [U002]，仅 Json 出口且
    /// 存在可同步移交的 WB 族候选时产出）——把请求体、候选链与 `guard` 原样归还给
    /// `aggregate_chat` 外层移交至接收池（本池不落终态用量，防双记账）
    PoolReject {
        status: u16,
        msg: String,
        body_vec: Vec<u8>,
        fallback: Vec<super::dispatch::PoolCandidate>,
        guard: InflightGuard,
    },
}

/// Trae 池级策略拒绝判定（issue #277 / #327）：HTTP 403 + `access_rejected`
/// 属上游端点/通道策略级拒绝，与单账号质量无关——不冷却账号、不熔断、不在 Trae
/// 池内换号轮烧；优先尝试跨池移交到后续可用候选池，无目标时再按 Fatal 透传。
/// **仅限 Trae 池路径调用**（不进入共享 `retry_plan`）
fn is_trae_pool_level_reject(status: u16, body: &str) -> bool {
    status == 403 && is_access_rejected_error(body)
}

/// Trae 池级拒绝（U002）流式/伪流式跨池移交预审（issue #327）：
/// 仅当命中池级拒绝且候选链中存在 `continue_stream_on_next_pool` 支持承接的目标池
/// （Buddy / BuddyAi / Qoder / CodeArts；跳过 Trae / Custom）时返回 true。
fn should_transfer_trae_pool_reject(
    status: u16,
    body: &str,
    fallback: &[super::dispatch::PoolCandidate],
) -> bool {
    is_trae_pool_level_reject(status, body)
        && super::cross_pool::has_transferable_stream_target(fallback)
}

/// 非流式 JSON 跨池移交候选挑选（issue #327）：从 `fallback` 中按序挑选首个
/// 具备现成同步 JSON 内核（`wb_route::wb_aggregate_core`）的 WB 族候选
/// （Buddy / BuddyAi）及其后续链切片；跳过 Qoder / CodeArts / Trae / Custom。
fn pick_json_handoff_wb_candidate(
    fallback: &[super::dispatch::PoolCandidate],
) -> Option<(&super::dispatch::PoolCandidate, &[super::dispatch::PoolCandidate])> {
    for (i, cand) in fallback.iter().enumerate() {
        if matches!(cand.pool, TargetPool::Buddy | TargetPool::BuddyAi) {
            return Some((cand, &fallback[i + 1..]));
        }
    }
    None
}

// ==================== Handlers ====================

/// WB 上游模型目录命中（T2.1 原始判定，保留供 /v1/models 与诊断复用）
#[allow(dead_code)]
fn wb_model_requested(state: &ApiSharedState, model: &str) -> bool {
    wb_catalog::find(&wb_catalog::load(&state.data_dir), model).is_some()
}

fn internal_error_response() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(Body::from("{\"error\":{\"message\":\"internal error\"}}"))
        .unwrap()
}

/// T5.2/F-61 四段模型路由解析（别名→规则→系列通配→后缀）+ T5.6③ 后台任务降级。
/// 返回 (最终模型, 路由级 effort 注入提示)；全未命中目录 → None（走 SOLO 上游）。
/// `model_lock`：issue #239 请求级逃生口（header/body 均在 responses_api 调用点
/// 解析后传入；responses_to_chat 投影会丢未知字段，锁判定不得依赖 chat_body）。
/// 锁定后跳过两个降档分支，指定模型刚性透传。
fn resolve_wb_target(
    state: &ApiSharedState,
    model: &str,
    body: &Value,
    model_lock: bool,
) -> Option<(String, Option<String>)> {
    let cfg = wb_model_route::load_config(&state.data_dir);
    let catalog = wb_catalog::load(&state.data_dir);
    // Intl 目录动态化（2026-10-15）：动态抓取结果优先，缺失回落内置静态表
    // 先于 resolve 加载：Intl 直连判定（⓪）需要它（见 resolve_with_intl 注释）
    let intl_catalog = wb_catalog::buddy_ai_load(&state.data_dir);
    let intl_on = state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let r = wb_model_route::resolve_with_intl(
        &cfg,
        &catalog,
        if intl_on { Some(&intl_catalog) } else { None },
        model,
    );
    // 审查修复：CN 目录未命中并查 Intl 目录（/v1/responses 同 dispatch 源判定，
    // Intl 专属 id 如 deepseek-v4.1-flash 不得 404）；Intl 专属命中跳过 CN 目录降级
    //（降级候选发往 buddy-ai 池上游不存在）
    let intl_only = wb_catalog::find(&catalog, &r.model).is_none()
        && (wb_catalog::find(&intl_catalog, &r.model).is_some()
            || wb_catalog::find(&intl_catalog, model).is_some());
    if wb_catalog::find(&catalog, &r.model).is_none()
        && wb_catalog::find(&intl_catalog, &r.model).is_none()
        && wb_catalog::find(&intl_catalog, model).is_none()
    {
        return None;
    }
    // T5.6③ 后台任务降级（显式开启才生效）：标题/摘要类短请求 → 目录最低倍率模型；
    // F-76④ 长上下文降档：输入粗估超阈值 → flash 档模型。
    // issue #26 白名单感知：降级候选 ∩ 白名单为空则跳过降级（原模型已过端点准入）
    let whitelist = unified_catalog::load_whitelist(&state.data_dir);
    let in_wl = |m: &str| unified_catalog::whitelist_allows(&whitelist, m);
    // 审查 #19 对齐 dispatch 口径（issue #239 批次审查补齐）：/v1/responses 在
    // wb 关 + 国际档开时整请求走 buddy-ai 池，双收录模型的降级候选若仅 CN 收录
    // （如 hy4-preview），发往国际上游模型不存在——国际档开启且路由模型双收录时
    // 候选须同时被 Intl 目录收录（t38/t38a 同语义：单收录路由模型不误伤，国际档
    // 关闭时 buddy-ai 池不可用、CN 专属低价候选不得被排除）
    let buddy_in_both = wb_catalog::find(&intl_catalog, &r.model).is_some()
        || wb_catalog::find(&intl_catalog, model).is_some();
    let in_wl_intl = |m: &str| {
        in_wl(m)
            && (!intl_on || !buddy_in_both || wb_catalog::find(&intl_catalog, m).is_some())
    };
    let (downgrade_reason, final_model) = if !intl_only
        && !model_lock
        && state.wb_bg_downgrade.load(std::sync::atomic::Ordering::Relaxed)
        && wb_model_route::is_background_task(body)
    {
        (
            "bg",
            wb_model_route::cheapest_catalog_model_filtered(&catalog, &in_wl_intl)
                .unwrap_or(r.model.clone()),
        )
    } else if !intl_only
        && !model_lock
        && state.wb_longctx_downgrade.load(std::sync::atomic::Ordering::Relaxed)
        && wb_model_route::estimate_input_tokens(body)
            >= wb_model_route::LONGCTX_TOKEN_THRESHOLD
    {
        (
            "longctx",
            wb_model_route::flash_catalog_model_filtered(&catalog, &in_wl_intl)
                .unwrap_or(r.model.clone()),
        )
    } else {
        ("", r.model.clone())
    };
    // issue #184 修复（可观测性）：与 dispatch.rs 降级日志同口径——/v1/responses
    // 路径降级改写同样落 app_log，此前仅 dispatch 路径有日志（审查补齐）
    if !downgrade_reason.is_empty() && final_model != r.model {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!(
                "dispatch downgrade: requested={} routed={} -> downgraded={} reason={}",
                model, r.model, final_model, downgrade_reason
            ),
        );
    }
    Some((final_model, r.effort_hint))
}

/// T5.3/F-62 默认深度思考：客户端未显式请求 effort 且无路由级提示时默认 high。
/// `explicit_effort` 由调用方按协议判定（OpenAI: reasoning_effort 字段；Anthropic: thinking 参数）
pub(crate) fn effective_effort_hint(
    state: &ApiSharedState,
    route_hint: Option<String>,
    explicit_effort: bool,
) -> Option<String> {
    if route_hint.is_some() {
        return route_hint;
    }
    if !explicit_effort
        && state
            .wb_default_thinking
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        return Some("high".to_string());
    }
    None
}

/// 注入 effort 提示到请求体字节流（T5.2④/T5.3）
pub(crate) fn apply_effort_hint(body_vec: Vec<u8>, hint: Option<String>) -> Vec<u8> {
    wb_model_route::inject_effort_hint(&body_vec, &hint)
}

/// Trae 出站 effort wire 字段名（issue #31 T0.2 待确认）：
/// 2026-09 客户端抓包仅实证档位值（light/high/extra_high，efforts::TRAE_EFFORTS_REF），
/// 字段名以 T0.2 抓包为准，确认后仅需修改本常量。注入依赖上游「未知字段忽略」
/// 惯例，且仅实证表内模型才产生 wire 值（表外不下发，不按名称猜测）
pub const TRAE_EFFORT_FIELD: &str = "reasoning_effort_level";

/// Trae 池 effort 解析（issue #31 T3.2/T3.3）：显式请求 > 路由级提示（后缀剥离
/// 所得）> 默认深度思考，三源合成为统一档位后转 Trae wire（efforts::trae_request_wire：
/// 实证表内精确命中或按降级链取兼容值）。
/// 实证表外模型（如档位仅 Buddy 侧声明、Trae 无实证）：显式客户端请求按统一→
/// Trae 映射填充默认下发（efforts::trae_request_wire_fill）；合成默认（路由提示/
/// 默认深度思考）不下发，保守走上游默认。
/// 显式关闭以空串编码（Anthropic thinking disabled）：短路默认思考与路由提示
fn trae_effort_wire(
    state: &ApiSharedState,
    route_hint: Option<String>,
    explicit: Option<String>,
    model: &str,
) -> Option<String> {
    let supported = efforts::trae_supported_wire(&unified_catalog::canonical_id(model));
    // 合成请求侧档位：显式 > 路由提示 > 全局默认思考（表外模型仅显式参与填充）。
    // 日志需记合成后的 requested 而非仅 explicit，否则 route_hint/默认思考生效时
    // 日志与实际出站不符
    let requested = if supported.is_empty() {
        explicit.clone()
    } else {
        explicit.clone().or(route_hint).or_else(|| {
            state
                .wb_default_thinking
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| "high".to_string())
        })
    };
    let wire = if supported.is_empty() {
        // 表外无实证：仅显式请求填充默认（统一→Trae 映射），合成默认不下发
        efforts::trae_request_wire_fill(explicit.as_deref())
    } else {
        requested
            .as_deref()
            .and_then(|req| efforts::trae_request_wire(Some(req), &supported))
    };
    // 可观测性（issue #38-5）：请求侧档位 → wire 档位映射落盘（脱敏，仅模型与档位），
    // 用于验证「档位到底有没有下发/映射成哪一档」
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!(
            "trae effort: model={} requested={:?} wire={:?}",
            model, requested, wire
        ),
    );
    wire
}

/// Trae 出站 Max Mode 字段名（issue #31 T4.2，T0.3 客户端实证）：请求级布尔门控。
/// 注入值用布尔 true（2026-09-26 真机实证 is_max_mode:true + pmt:168000 → 200）。
/// 注意：issue #38 报告的 4001 真机根因是 body model 字段未随 `-max` 剥离回写
/// （见 inject_trae_outbound），字段值类型并非根因。仅入口标志置位且模型在
/// 支持表内才注入（表外不冒进）
const TRAE_MAX_MODE_FIELD: &str = "is_max_mode";

/// Trae 出站注入（issue #31 T3.3/T4.2）：effort wire 与 Max Mode 两路合并为单次
/// parse/serialize（Max Mode 场景恰为大 body，避免重复往返）。同时回写 body 的
/// model 字段为剥离后基名（issue #38 真机根因：dispatch 剥离 `-max`/`-thinking`
/// 仅用于路由与日志，body 原样透传致 payload 生成 `xxx-max__dev` → 上游 4001
/// param invalid）。三者均未激活时零 parse 原样返回；非对象/非 JSON body 原样返回。
/// payload 层（prepare_llm_chat_body）为透传+增补模式，注入字段直达上游。
/// 注入结果落 app.log（issue #38-5：is_max_mode 是否注入此前无任何痕迹，
/// 无法区分「注入被拒」与「后缀未剥离」）
fn inject_trae_outbound(
    data_dir: &std::path::Path,
    body_vec: Vec<u8>,
    wire: Option<String>,
    max_mode_hint: bool,
    ctx_max: bool,
    requested_model: &str,
    model: &str,
) -> Vec<u8> {
    // Trae 页「长上下文」开关（context_window::trae_wants_max）与 `-max` 入口为「或」关系：
    // 开关只能开启、不关闭显式 -max；同受 Max Mode 支持表门控
    let inject_max = (max_mode_hint || ctx_max)
        && efforts::trae_max_mode_supported(&unified_catalog::canonical_id(model));
    let rewrite_model = requested_model != model;
    if wire.is_none() && !inject_max && !rewrite_model {
        return body_vec;
    }
    match serde_json::from_slice::<Value>(&body_vec) {
        Ok(Value::Object(mut obj)) => {
            if rewrite_model {
                obj.insert("model".into(), json!(model));
            }
            if let Some(w) = &wire {
                obj.insert(TRAE_EFFORT_FIELD.to_string(), json!(w));
            }
            if inject_max {
                obj.insert(TRAE_MAX_MODE_FIELD.to_string(), json!(true));
            }
            crate::fs_utils::app_log(
                data_dir,
                &format!(
                    "trae outbound: model={} requested_model={} effort_injected={} max_mode_injected={} ctx_max={}",
                    model,
                    requested_model,
                    wire.is_some(),
                    inject_max,
                    ctx_max,
                ),
            );
            serde_json::to_vec(&obj).unwrap_or(body_vec)
        }
        _ => body_vec,
    }
}

/// 模型级冷却快速失败（T2.7/F-34：优先级高于 Key 级）。
/// 审查 #21：剩余秒数按调用方档位视图取——此前固定走 CN wb 档便捷包装，
/// buddy-ai 模型冷却时（独立冷却表有值）客户端拿到 "retry after 0s"
/// issue #289：429 附带标准 `Retry-After` 头——秒数此前只在 message 里，
/// 标准 HTTP 客户端/Agent CLI 不解析响应体，1 秒级重试风暴打爆预检
///（#289 日志实证：0ms 429 每秒多条）；带头后标准客户端按剩余秒数退避。
fn model_cooling_response(view: &wb_route::WbView, model: &str, proto: Protocol) -> Response {
    let rem = wb_route::model_cooling_remaining(view, model).unwrap_or(0);
    let msg = format!("model {} cooling down, retry after {}s", model, rem);
    let resp = match proto {
        Protocol::Anthropic => anthropic_error(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", &msg),
        _ => openai_error(StatusCode::TOO_MANY_REQUESTS, "model_cooldown", &msg),
    };
    attach_retry_after(resp, rem.max(0) as u64)
}

/// issue #289：为 429 类响应附加 `Retry-After` 头（秒）。头部构造失败忽略
///（HeaderValue 解析仅在非法值失败，秒级数值恒合法）。
fn attach_retry_after(mut resp: Response, secs: u64) -> Response {
    if let Ok(v) = axum::http::HeaderValue::from_str(&secs.to_string()) {
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, v);
    }
    resp
}

/// 调度错误矩阵 → 按客户端协议格式化响应（§4.3/§4.5；统一调度分流点专用）。
/// issue #29 修复1：调度阶段失败同样落 API 请求日志——此前失败仅 app.log 有
/// dispatch exhausted，前端「API 请求日志」页无记录，用户无法自查失败原因。
/// pub(crate)：dispatch 测试模块经 Fixture 直测日志落盘（与 no_healthy_detail 同模式）
pub(crate) fn dispatch_error_response(
    state: &ApiSharedState,
    err: DispatchError,
    proto: Protocol,
    model: &str,
    stream: bool,
    key_str: &str,
    duration_ms: u64,
) -> Response {
    // issue #289：ModelCooling 429 附带标准 `Retry-After` 头（秒）——秒数此前
    // 只在 message 里，标准客户端不解析响应体导致 1 秒级重试风暴（#289 实证）；
    // rem 在下方 match 消耗 err 前提取。PoolCooling（CodeArts 池级冷却）同为
    // "retry after Ns" 形态的 429，同类同治（审查修复）
    let model_cooling_rem = match &err {
        // docker 变体字段顺序 = (TargetPool, i64, …)（池在前，与 main 相反）
        DispatchError::ModelCooling(pool, rem) => {
            let _ = pool;
            Some((*rem).max(0) as u64)
        }
        DispatchError::ModelCoolingWithCause(pool, rem, _) => {
            let _ = pool;
            Some((*rem).max(0) as u64)
        }
        DispatchError::PoolCooling(_, secs) => Some((*secs).max(0) as u64),
        _ => None,
    };
    // 单次 match：错误 → (状态码, 池标识, 消息, OpenAI 侧错误码, Anthropic 侧错误码)
    let (status, pool_str, msg, oa_code, anthro_code): (StatusCode, &str, String, &'static str, &'static str) =
        match err {
            DispatchError::WbDisabled => (
                StatusCode::BAD_REQUEST,
                "buddy",
                "该模型属 WorkBuddy 上游，但 WB 上游未启用（api_pool.json wb_enabled）：请在「Buddy · 资源调度」页「资源开关与调度参数」中勾选「启用 WB 上游」并保存".to_string(),
                "wb_upstream_disabled",
                "invalid_request_error",
            ),
            DispatchError::QoderDisabled => (
                StatusCode::BAD_REQUEST,
                "qoder",
                "该模型属 Qoder 上游，但 Qoder 上游未启用（api_pool.json qoder_enabled）：请在「Qoder · 资源调度」页「资源开关与调度参数」中勾选「启用 Qoder 上游」并保存".to_string(),
                "qoder_upstream_disabled",
                "invalid_request_error",
            ),
            DispatchError::CodeArtsDisabled => (
                StatusCode::BAD_REQUEST,
                "codearts",
                "该模型属 CodeArts 上游，但 CodeArts 上游未启用（api_pool.json codearts_enabled）：请在「CodeArts · 资源调度」页「资源开关与调度参数」中勾选「启用 CodeArts 上游」并保存".to_string(),
                "codearts_upstream_disabled",
                "invalid_request_error",
            ),
            DispatchError::TraeDisabled => (
                StatusCode::BAD_REQUEST,
                "trae",
                "该模型属 Trae 上游，但 Trae 资源池已停用（api_pool.json trae_enabled）：请在「Trae · 资源调度」页「资源开关与调度参数」中重新启用 Trae 上游并保存".to_string(),
                "trae_pool_disabled",
                "invalid_request_error",
            ),
            // 池标识随错误下行（审查修复）：buddy-ai / qoder 冷却曾恒记 "buddy"，
            // 致用量看板与 app_log 把国际池/Qoder 冷却归到国内 buddy 池
            DispatchError::ModelCooling(pool, rem) => (
                StatusCode::TOO_MANY_REQUESTS,
                pool.as_str(),
                // issue #158 P0-1：ModelCooling 到达客户端即意味着无跨池回退
                //（dispatch 层 can_fallback=false：单源/fallback 关闭/无后续可用源），
                // 响应体附加排障指引——日志评论区高频疑问「为啥 429 不自动换池」
                format!(
                    "model {model} cooling down, retry after {rem}s（当前无跨池回退可用：该模型仅此上游或无后续可用源；如需自动切池，可在 API 服务页「资源总览」的 per_model 模型绑定池中为该模型配置备用上游池）"
                ),
                "model_cooldown",
                "rate_limit_error",
            ),
            // issue #289：带归因变体（Qoder 池）——文案追加最近一次探测的成因/
            // 摘要/时刻，区分「上游排队/限流」「上游 5xx」「首字超时」与工具故障；
            // issue #158 P0-1 的「无跨池回退 + per_model 配置指引」必须保留（审查
            // 发现：初版实现只在归因里打转，丢了自助指引，单源用户不知道怎么切池）
            DispatchError::ModelCoolingWithCause(pool, rem, cause) => {
                let cause_note = cause
                    .as_ref()
                    .map(|(kind, detail, at)| {
                        let kind_cn = match kind.as_str() {
                            "queued" => "上游排队/限流（模型级现象，换账号无效）",
                            "server" => "上游服务异常",
                            "timeout" => "上游首字超时",
                            _ => "上游异常",
                        };
                        format!("最近探测 {at}：{kind_cn}，{detail}；")
                    })
                    .unwrap_or_else(|| "上游模型级故障冷却中；".to_string());
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    pool.as_str(),
                    format!(
                        "model {model} cooling down, retry after {rem}s（{cause_note}冷却到期后自动放行探测，上游恢复即自动解除；当前无跨池回退可用：该模型仅此上游或无后续可用源，如需自动切池，可在 API 服务页「资源总览」的 per_model 模型绑定池中为该模型配置备用上游池）"
                    ),
                    "model_cooldown",
                    "rate_limit_error",
                )
            }
            DispatchError::PoolCooling(pool, secs) => (
                StatusCode::TOO_MANY_REQUESTS,
                pool.as_str(),
                format!(
                    "pool {} accounts are temporarily rate-limited upstream, retry after {}s（上游限流，非账号故障；退避后重试即可）",
                    pool.as_str(),
                    secs
                ),
                "pool_cooling",
                "rate_limit_error",
            ),
            DispatchError::NoHealthy(pool, candidates) => (
                StatusCode::SERVICE_UNAVAILABLE,
                pool.as_str(),
                // issue #159：传模型名——503 归因可见「前置池因模型冷却被跳过」
                {
                    let mut msg = no_healthy_detail_with_model(state, pool, key_str, Some(model));
                    // issue #186：附加候选链摘要——此前只报最后失败的池，多源回退
                    // 耗尽时用户会误以为系统跳过了前面的健康池（如 Buddy 池健康
                    // 但不支持该模型，实际是该模型没有 Buddy 源）
                    if let Some(c) = &candidates {
                        msg.push_str(&candidates_note(c, pool));
                    }
                    msg
                },
                "no_healthy_account",
                "api_error",
            ),
        };
    // issue #29 修复1：uid/acct 置空（调度阶段未取号），error 携带失败原因
    let key_name = super::api_keys::key_name_for(&state.data_dir, key_str);
    state.logger.log_request(
        pool_str, "POST", proto.log_path(), model, stream, status.as_u16(), "-",
        duration_ms, &key_name, "", Some(&msg),
    );
    // issue #289：ModelCooling 429 附带标准 `Retry-After` 头（秒）；rem 已在
    // 函数头提取（err 被 match 消耗前）
    let resp = match proto {
        Protocol::Anthropic => anthropic_error(status, anthro_code, &msg),
        _ => openai_error(status, oa_code, &msg),
    };
    match model_cooling_rem {
        Some(secs) => attach_retry_after(resp, secs),
        None => resp,
    }
}

/// issue #186：候选链摘要——503 消息此前只报「最后失败的池」，用户会误以为
/// 系统跳过了前面的健康池。链内容来自 dispatch 逐池归因（switch_off / no_source /
/// no_healthy_account / model_cooldown），形如
/// `candidates=buddy=no_healthy_account,trae=no_healthy_account`；
/// 仅单池真正参与尝试且链中确有其他池被跳过时明示「无跨池回退」语义
/// （审查修复：tried.len()==1 不等价于模型单源——fallback=false 时首选池失败即
/// 提前终止，后续有源池未被遍历、链中不会有其跳过条目，此时按「单源」
/// 断言会误导；仅当链含跳过条目时「本次调度仅 {pool} 池可服务」在当次
/// 调度语义下恒成立。副作用：单源模型且其唯一池即首选池时不再提示——candidates
/// 链本身仍可见，保守不误报。审查 F-3 修复：跳过归因已由单值 unavailable 细分为
/// switch_off（开关未启用）/ no_source（无该模型源），本函数两者均视为跳过）
fn candidates_note(chain: &str, pool: TargetPool) -> String {
    let is_skipped = |s: &str| {
        ["=unavailable", "=switch_off", "=no_source"]
            .iter()
            .any(|suf| s.ends_with(suf))
    };
    let tried: Vec<&str> = chain
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_skipped(s))
        .collect();
    let mut note = format!(" candidates={chain}");
    let has_skipped = chain.split(',').any(|s| is_skipped(s.trim()));
    if tried.len() == 1 && has_skipped {
        note.push_str(&format!(
            "（单源：本次调度仅 {} 池可服务该模型，无跨池回退；如需由其他池服务，请启用对应池上游开关或选择其模型目录内的模型）",
            pool.as_str()
        ));
    }
    note
}

/// 轮换耗尽收尾文案（issue #57 后续可观测）：区分「渠道指纹拦截」与「账号池耗尽」。
/// 空完成（影子风控，HTTP 200 零内容）与账号无关，换号轮换打满整池后原文案
/// "no healthy account available" 会误导用户排查账号——现按 empty_hits 分流：
/// 空完成主导（过半轮换账号返回空完成，且最小样本量 ≥2）→ 明示指纹拦截语义
/// （账号/模型无关，提示更新清洗规则表）；混合失败（空完成仅零星出现、以
/// 限流/5xx 为主）或样本不足（issue #130：单号轮换 1 次空完成即宣判易误报，
/// 上游瞬时抖动同样返回空完成）时维持原文案，避免 "switching won't help"
/// 误导排障方向。返回 (错误消息, 诊断日志标记)
/// issue #156：`hard` = 池内处于积分耗尽硬冷却（次日 04:00 恢复）的账号数，
/// >0 时在消息中携带冷却原因与恢复时间，使客户端可见「积分耗尽 04:00 重置」
/// （此前该语义只在管理端徽标与日志，对 API 客户端隐形）
/// M5 审查收口：`pool` = 发起收尾的池名（trae/buddy/buddy-ai/qoder）——此前
/// 文案硬编码 pool=trae，qoder 池复用后排障文案把用户指向错误池
pub(crate) fn exhaust_message(
    pool: &str,
    empty_hits: usize,
    rotated: usize,
    healthy_total: usize,
    hard: usize,
) -> (String, &'static str) {
    exhaust_message_with_transport_cut(pool, empty_hits, rotated, healthy_total, hard, 0)
}

/// 在通用耗尽文案上补充传输掐断归因（issue #158 同族可见化，PR #162）：
/// 全部轮换账号都在响应中途被掐时，不再误报 "no healthy account available"；
/// 混合失败则保留原归因并追加 cut 计数，避免把网络问题当成账号健康问题。
/// `pool` 参数为本分支多池签名（M5 收口）适配：transport cut 专属文案同样
/// 携带实际池名，qoder/buddy 池复用时不把用户指向错误池
pub(crate) fn exhaust_message_with_transport_cut(
    pool: &str,
    empty_hits: usize,
    rotated: usize,
    healthy_total: usize,
    hard: usize,
    cut_hits: usize,
) -> (String, &'static str) {
    if cut_hits > 0 && rotated > 0 && cut_hits >= rotated {
        return (
            format!(
                "transport cut suspected: {cut_hits} transport cut(s) across {rotated} rotated accounts (upstream connection closed mid-response, account/model agnostic — retry later or check local network/proxy; pool={pool} healthy={healthy_total})"
            ),
            "TRANSPORT_CUT",
        );
    }
    let (mut msg, tag) = exhaust_message_without_cut(pool, empty_hits, rotated, healthy_total, hard);
    if cut_hits > 0 && rotated > 0 {
        msg.push_str(&format!(
            "; {cut_hits} transport cut(s) across {rotated} rotated accounts (upstream connection closed mid-response, account/model agnostic — retry later or check local network/proxy)"
        ));
    }
    (msg, tag)
}

fn exhaust_message_without_cut(
    pool: &str,
    empty_hits: usize,
    rotated: usize,
    healthy_total: usize,
    hard: usize,
) -> (String, &'static str) {
    if rotated >= 2 && empty_hits * 2 > rotated {
        (
            format!(
                "channel fingerprint block suspected: {empty_hits} empty completion(s) across {rotated} rotated accounts ({pool} shadow risk control, account/model agnostic — switching won't help); try updating wb_template_map.json (UI「指纹清洗」tab) or the tool alias table (UI「工具别名」tab) or enabling sanitize (pool={pool} healthy={healthy_total}); client agent-tool fingerprint suspected too (issue #150) — disabling agent tools / plain chat on the client bypasses it",
            ),
            "CHANNEL_FINGERPRINT_BLOCK",
        )
    } else if hard > 0 {
        // issue #156：积分耗尽硬冷却账号存在时，携带冷却原因与次日 04:00 恢复
        // 语义。hard 冷却账号不参与轮换（healthy() 直接剔除），rotated 计的是
        // 本次实际试过且因其他原因（401/429/5xx/超时）失败的账号——rotated>0
        // 时补充诚实语境，避免把其他失败也归因于积分耗尽
        let rotated_note = if rotated > 0 {
            format!("; {rotated} further account(s) also failed this rotation")
        } else {
            String::new()
        };
        (
            format!(
                "no healthy account available: credit exhausted on {hard} account(s), auto-retry after next 04:00 (Asia/Shanghai daily reset){rotated_note}; top up credits or switch accounts to recover sooner"
            ),
            "NO_HEALTHY_ACCOUNT_CREDIT",
        )
    } else {
        (
            "no healthy account available".to_string(),
            "NO_HEALTHY_ACCOUNT",
        )
    }
}

/// NoHealthy 详情（issue #29 修复2）：错误消息携带 Key 约束细节（绑定池/白名单
/// 条数/专一账号）与池内健康计数，帮助用户自查 Key 配置（匿名/未知 Key 仅报
/// 池健康数）；healthy_in_scope 为约束作用域内健康账号数，0 即「约束排除致败」。
/// issue #136 hint 按根因分流：allowed=Some(空集)（约束条目全指向其他池，本池被
/// 整体排除，调度优先级对该 Key 形同虚设）与 allowed=Some(非空) 但作用域内账号
/// 均不可用，两种根因用户动作不同，混用同一文案会误导排障方向。
/// pub(crate)：dispatch 测试模块经 Fixture 直测（与 trae_pool_constraints 同模式）；
/// 生产调用点已统一走 no_healthy_detail_with_model（issue #159），本包装仅测试用
#[cfg(test)]
pub(crate) fn no_healthy_detail(state: &ApiSharedState, pool: TargetPool, key_str: &str) -> String {
    no_healthy_detail_with_model(state, pool, key_str, None)
}

/// NoHealthy 详情（带模型上下文版本，issue #159）：model=Some 时追加「被跳过池
/// 的模型级冷却归因」——调度按候选序取失败池之前的池，若该池已启用且同名模型
/// 正处于模型级冷却，503 的真实根因是该池被冷却表整池跳过（池内其余健康账号
/// 被无视），显式归因避免用户误排账号/Key 配置
pub(crate) fn no_healthy_detail_with_model(
    state: &ApiSharedState,
    pool: TargetPool,
    key_str: &str,
    model: Option<&str>,
) -> String {
    let pool_ref = match pool {
        TargetPool::Trae => &state.pool,
        TargetPool::Buddy => &state.wb_pool,
        TargetPool::BuddyAi => &state.buddy_ai_pool,
        TargetPool::Qoder => &state.qoder_pool,
        TargetPool::CodeArts => &state.codearts_pool,
        // custom 池无账号列表，无 healthier 账号枚举——直接按错误矩阵基准文案返回
        // （v3：组内全熔断 → NoHealthy(Custom) 走此处；前缀锁池即 503 单池语义）
        TargetPool::Custom => return "no healthy account available".to_string(),
    };
    let (healthy_total, _) = pool_ref.selectable_stats_in(None, false);
    // issue #156：积分耗尽（硬冷却到次日 04:00）账号数 >0 时在诊断消息中携带
    // 冷却原因与恢复时间——此前该语义只体现在管理端徽标，对 API 客户端隐形
    let (hard_credit_cnt, hard_until) = pool_ref.hard_credit_stats();
    let hard_note = if hard_credit_cnt > 0 {
        match hard_until {
            Some(ts) => {
                let remain = ts.saturating_sub(now_ts() as i64);
                format!(" credit_exhausted={hard_credit_cnt} (auto-retry in ~{remain}s at next 04:00 Asia/Shanghai)")
            }
            None => format!(" credit_exhausted={hard_credit_cnt}"),
        }
    } else {
        String::new()
    };
    // buddy-ai 11140 事故实证：池内账号被上游风控限制禁用（Forbidden）时，客户端
    // 只见 "no healthy account"，无从分辨「登录失效（可重登自愈）」与「上游风控
    // 限制（重登无效，重试只会放大风控）」——按 diagnose 真实禁用类别显式分流。
    // 注意：此处依赖 pool::diagnose 的 disabled(Forbidden) reason 口径（两处同源，
    // diagnose 由 note_error_until 写入 kind.as_str()）。
    // 审查修复（issue #278）：一次 diagnose 快照同时统计 Forbidden 与
    // SessionDead/refresh_token_invalid——两次独立调用会在两次加锁间状态漂移，
    // 且 forbidden/session_dead 计数可能互相不一致（禁用条目迁移类别时漏计）
    let (restricted_cnt, session_dead_cnt) = {
        let diags = pool_ref.diagnose();
        let mut forb = 0usize;
        let mut dead = 0usize;
        for d in &diags {
            match d.reason.as_str() {
                "disabled(Forbidden)" => forb += 1,
                "disabled(SessionDead)" | "disabled(refresh_token_invalid)" => dead += 1,
                _ => {}
            }
        }
        (forb, dead)
    };
    let restricted_note = if restricted_cnt > 0 {
        format!(
            " upstream_restricted={restricted_cnt} (account restricted by upstream risk control; re-login won't help — wait for the restriction to lift or appeal, avoid retry storms)"
        )
    } else {
        String::new()
    };
    // issue #278 P1-4：登录失效（SessionDead）归因分流——此前只统计 Forbidden，
    // 会话失效被禁用的账号对客户端完全隐形（单账号池 401→503 只见
    // "no healthy account"），无从得知「重新登录即可自愈」；与 restricted_note
    // 同风格拼接，口径依赖 diagnose 的 disabled(SessionDead) reason（两处同源）
    let session_dead_note = if session_dead_cnt > 0 {
        format!(
            " session_dead={session_dead_cnt} (re-login required — session expired or token refresh failed; re-login in the app to recover)"
        )
    } else {
        String::new()
    };
    // issue #186：池空归因——healthy=0 且池内 0 账号时明示「账号未入池/被标签
    // 过滤」，与「池内有账号但全冷却/积分耗尽」（hard_note 已覆盖）区分，
    // 直接给出修复入口
    let empty_pool_note: &str = if healthy_total == 0 && pool_ref.count() == 0 {
        match pool {
            TargetPool::Trae => " hint=Trae 池内 0 账号：请在「Trae · 资源调度」页的 Trae 池设置中勾选账号入池（若账号总数>池内账号数，也可能被标签筛选拦截）",
            TargetPool::Buddy => " hint=Buddy 池内 0 账号：请在「Buddy · 资源调度」页的 WB 上游池设置中勾选账号入池",
            TargetPool::BuddyAi => " hint=Buddy 国际池内 0 账号：请在「BuddyAI · 资源调度」页的国际版池设置中勾选账号入池",
            TargetPool::Qoder => " hint=Qoder 池内 0 账号：请检查 Qoder 池的分组/标签筛选与账号入池设置",
            TargetPool::CodeArts => " hint=CodeArts 池内 0 账号：请在「CodeArts 账号管理」录入 AK/SK 凭证并开启上游开关",
            // Custom 池在上方 pool_ref 匹配处已 early-return，此分支不可达；
            // 保留以满足穷尽匹配，防后续重构移动 early-return 时漏配文案
            TargetPool::Custom => "",
        }
    } else {
        ""
    };
    // issue #159：模型上下文可用时归因「前置候选池因模型级冷却被整体跳过」。
    // 排序注意：此读（冷却表内存读）必须发生在下方 Key 快照 SQLite 读**之前**——
    // no_healthy_detail 上游是渐进退避冷却（秒级窗口），db() 注册表锁内可能
    // 撞上并行新建库的慢 Store::open，SQLite 读先做会把内存读挤出冷却窗口
    // （t39b 并行失败实证：note→read 被拖到 15.7s）
    let skip_note = model
        .map(|m| skipped_pool_note(state, pool, m))
        .unwrap_or_default();
    // issue #237：保留积分整池排除归因——账号级状态健康但剩余积分 ≤
    // 「账号保持剩余积分」阈值（或零积分/积分过期）被调度预检整体排除时，
    // healthy=0 的表象会误导用户去查冷却/禁用/Key 约束；显式给出排障入口。
    // 白名单感知（审查 Low）：与调度预检 key_allowed_for 同口径（绑定池或
    // 混合白名单 Key 才生效），否则白名单受限场景下计数含白名单外账号而虚大
    let snapshot = super::api_keys::key_snapshot_for(&state.data_dir, key_str);
    let key_allowed = snapshot.as_ref().and_then(|(_, rk)| {
        if rk.bind_pool().is_none() && !rk.is_mixed_whitelist() {
            return None;
        }
        rk.pool_constraints(pool.as_str()).and_then(|c| c.allowed.clone())
    });
    let reserve_blocked = pool_ref.credit_blocked_stats_in(key_allowed.as_ref());
    let reserve_note = if reserve_blocked > 0 && healthy_total == 0 {
        format!(
            " credit_reserve_blocked={reserve_blocked} (accounts healthy but at/below the credit-reserve threshold — lower 保留积分 in 调度策略中心 or top up account credits)"
        )
    } else {
        String::new()
    };
    let base = format!(
        "no healthy account available (pool={} healthy={healthy_total}){hard_note}{restricted_note}{session_dead_note}{reserve_note}{empty_pool_note}{skip_note}",
        pool.as_str(),
    );
    // 单锁快照：一次取（展示名, 约束），替代 constraints_for + key_name_for 双加锁；
    // 快照已前置到 reserve_note 归因处（白名单感知），此处复用
    let Some((name, rk)) = snapshot else {
        return base;
    };
    // 展示名缺失回退固定占位符（审查 Low）：回退原始 API Key 会把密钥原文
    // 拼进 503 响应体/日志，最小暴露面
    let name = if name.is_empty() { "unnamed" } else { name.as_str() };
    let bind = rk.bind_pool().unwrap_or("-");
    // strict 语义展示（审查 G 拍板同步，仅注释不改行为）：bind_pool_strict 只
    // 收紧 Key 绑定池的调度/回退；请求级显式点名池（模型名池前缀 forced_pool）
    // 优先于 strict 绑定、允许越过——诊断文案中的 strict 仅指 Key 级硬限制
    let strict = if rk.bind_pool_strict && rk.bind_pool().is_some() {
        // 审查修复（L4，2026-12-24）：文案注明请求级池前缀点名可越过，防排障时
        // 误信 no-fallback 而漏查 forced_pool 分支
        " strict=no-fallback(池前缀点名可越过)"
    } else {
        ""
    };
    match rk.pool_constraints(pool.as_str()) {
        None => format!("{base} key={name} bind={bind}{strict} constraint=none"),
        Some(c) => {
            let (_, healthy_scope) = pool_ref.selectable_stats_in(c.allowed.as_ref(), false);
            let wl = match &c.allowed {
                None => "none".to_string(),
                Some(s) => s.len().to_string(),
            };
            let ded = c.dedicated.as_deref().unwrap_or("-");
            // issue #136：hint 按根因分流——
            // A) allowed=Some(空集)：约束条目全指向其他池（或专一锁他池），本池被整体
            //    排除；列出约束实际涉及的池，提示「模型由本池提供但白名单未覆盖」
            // B) allowed=Some(非空) 且作用域内 0 健康：白名单指向的本池账号均不可用
            let hint = if healthy_scope == 0 && healthy_total > 0 {
                if matches!(&c.allowed, Some(s) if s.is_empty()) {
                    if rk.org_constrained {
                        // 组/标签约束（api_keys::apply_org_expansion 展开条目必带池前缀
                        // 如 trae:xxx）：交集为空即本池被整池排除。此时按原始白名单
                        // 条目回拼池名会得出「约束均指向其他池（trae）」，与本池即
                        // trae 的排除事实同句矛盾——直接给组/标签口径提示
                        // （port main 2fe9396）
                        format!(
                            " hint=该 Key 的组/标签约束与本池账号交集为空（交集为空即整池排除）：请编辑该 Key 的组/标签或账号白名单后重试"
                        )
                    } else {
                        // 约束条目涉及的池集合（裸 uid 防御性归属 buddy，与 pool_constraints 同口径）
                        let mut pools: Vec<&'static str> = Vec::new();
                        for u in &rk.allowed_accounts {
                            let (p, _) = super::api_keys::split_pool_tagged(u);
                            let p = p.unwrap_or("buddy");
                            if !pools.contains(&p) {
                                pools.push(p);
                            }
                        }
                        if rk.schedule_mode == super::api_keys::MODE_DEDICATED {
                            let (p, _) = super::api_keys::split_pool_tagged(&rk.dedicated_account);
                            if let Some(p) = p {
                                if !pools.contains(&p) {
                                    pools.push(p);
                                }
                            }
                        }
                        if pools.is_empty() {
                            format!(
                                " hint=该 Key 的账号约束未包含 {pool} 池账号，而本次请求由 {pool} 池提供：请编辑该 Key 的账号白名单/专一账号后重试",
                                pool = pool.as_str(),
                            )
                        } else {
                            format!(
                                " hint=该 Key 的账号约束均指向其他资源池（{pools}），未包含 {pool} 池账号，而本次请求由 {pool} 池提供：请编辑该 Key 的账号白名单/专一账号纳入 {pool} 池，或检查约束目标池的账号健康度后重试",
                                pools = pools.join("/"),
                                pool = pool.as_str(),
                            )
                        }
                    }
                } else {
                    format!(
                        " hint=约束排除了池内全部健康账号（池内尚有 {healthy_total} 个）：白名单/专一指向的本池账号均不可用，请检查这些账号状态或编辑该 Key 的账号白名单/专一账号后重试"
                    )
                }
            } else {
                String::new()
            };
            format!(
                "{base} key={name} bind={bind}{strict} whitelist={wl} dedicated={ded} healthy_in_scope={healthy_scope}{hint}"
            )
        }
    }
}

/// issue #159：NoHealthy 时归因「排在失败池之前的候选池因模型级冷却被整体跳过」。
/// 按 POOL_FIXED_ORDER 取失败池之前的池：Buddy 需 wb_enabled 且同名模型在 wb
/// 冷却表内、BuddyAi 需 buddy_ai_enabled 且同名模型在 buddy-ai 冷却表内、
/// Qoder 需 qoder_enabled 且同名模型在 qoder 冷却表内——满足即说明调度在到达
/// 失败池前就已因模型冷却放弃该池。无命中返回空串（消息不变）。
/// 仅覆盖这三类有模型冷却表的池（Trae 无模型级冷却）。
/// 冷却键改候选键列表（审查 Low）：别名改写场景下实际写入冷却表的键是管线/目录
/// 归一名而非请求名，只查请求名会静默漏归因——候选命中任一即归因，取最大剩余秒。
/// 残留缺口：后台任务降级/长上下文降档会把请求改写为降级候选模型（判定依赖请求
/// 体，此处只有模型名无 body），该形态归因尽力而为
fn skipped_pool_note(state: &ApiSharedState, failed: TargetPool, model: &str) -> String {
    let Some(failed_idx) = dispatch::POOL_FIXED_ORDER.iter().position(|p| *p == failed) else {
        return String::new();
    };
    let cooldown_keys = cooldown_key_candidates(state, model);
    let mut notes: Vec<String> = Vec::new();
    for p in &dispatch::POOL_FIXED_ORDER[..failed_idx] {
        let rem: Option<i64> = match p {
            TargetPool::Buddy => {
                if state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                    cooldown_keys
                        .iter()
                        .filter_map(|k| wb_route::model_cooldown_remaining_on(state, false, k))
                        .max()
                } else {
                    None
                }
            }
            TargetPool::Qoder => {
                if state.qoder_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                    cooldown_keys
                        .iter()
                        .filter_map(|k| {
                            super::qoder_route::model_cooling_remaining_secs(k).map(|s| s as i64)
                        })
                        .max()
                } else {
                    None
                }
            }
            TargetPool::BuddyAi => {
                if state
                    .buddy_ai_enabled
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    cooldown_keys
                        .iter()
                        .filter_map(|k| wb_route::model_cooldown_remaining_on(state, true, k))
                        .max()
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(rem) = rem {
            notes.push(format!(
                "{} skipped: model_cooldown remaining={rem}s",
                p.as_str()
            ));
        }
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!("; {}", notes.join("; "))
    }
}

/// 503 归因的冷却键候选列表：请求名 + ① wb 路由管线归一名（别名→规则→系列
/// 通配→后缀剥离，Buddy/BuddyAi 共用此管线，note_model_failure 记的是归一名）
/// + ② Qoder 目录归一 id（resolve 命中条目的 id，覆盖别名表/大小写形态漂移）。
/// 只在 503 收尾路径调用（低频），目录/管线加载成本可接受
fn cooldown_key_candidates(state: &ApiSharedState, model: &str) -> Vec<String> {
    let mut keys = vec![model.to_string()];
    let cfg = wb_model_route::load_config(&state.data_dir);
    let catalog = wb_catalog::load(&state.data_dir);
    // PR #234 口径对齐：dispatch 实际路由已含 ⓪ Intl 直连层（buddy-ai 开启时
    // 真实模型原样透传、不再被系列通配改写），本诊断归一必须同口径，否则直连
    // 模型会被算出旧映射键、503 归因误把无关池的冷却算进来
    let intl_catalog = wb_catalog::buddy_ai_load(&state.data_dir);
    let intl_on = state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let routed = wb_model_route::resolve_with_intl(
        &cfg,
        &catalog,
        if intl_on { Some(&intl_catalog) } else { None },
        model,
    )
    .model;
    if !routed.is_empty() && !keys.contains(&routed) {
        keys.push(routed);
    }
    if let Some(id) = crate::tasks::qoder_upstream::resolve(
        model,
        crate::tasks::qoder_upstream::QoderRegion::Cn,
    )
    .and_then(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
    {
        if !id.is_empty() && !keys.contains(&id) {
            keys.push(id);
        }
    }
    keys
}

/// issue #26 全局模型白名单准入：请求模型不在白名单时返回按协议格式化的 404。
/// 拒绝码与官方语义一致：OpenAI 侧 `model_not_found`、Anthropic 侧 `not_found_error`。
/// 白名单为空 = 不限（默认行为零变化）
fn whitelist_check(state: &ApiSharedState, model: &str, proto: Protocol) -> Option<Response> {
    let list = unified_catalog::load_whitelist(&state.data_dir);
    if unified_catalog::whitelist_allows(&list, model) {
        return None;
    }
    // issue #90 修复③a：池前缀模型 id（trae/xxx 等）按裸名准入——dispatch 与
    // /v1/models 别名条目使用同一前缀语义，启用白名单的部署不得在准入层拦截。
    // 分层检查：先原始名（覆盖白名单字面量含前缀条目的配置），再裸名兜底；
    // 拒绝信息保留用户请求的原始名（显示裸名会让人误以为请求的是另一个模型）
    let bare = dispatch::split_pool_prefix(model).map(|(_, bare)| bare);
    if let Some(bare) = bare {
        if unified_catalog::whitelist_allows(&list, bare) {
            return None;
        }
    }
    // C1（审查修复）：后缀剥离仅按裸名段进行；拒绝信息保留用户请求的原始名
    // （含前缀）——修复此前 `let model = bare.unwrap_or(model)` 遮蔽导致 404
    // 文案显示裸名、与上方注释「保留原始名」矛盾的问题（放行/剥离逻辑不变）
    let stripped = bare.unwrap_or(model);
    // issue #38 实测修复：`-max` / `-thinking` 等入口后缀在 dispatch ② 段才剥离，
    // 白名单须按同一剥离规则对基名放行——否则启用白名单的部署下，Max Mode /
    // 路由后缀入口在准入层就被 404 拦截，整个能力不可用（剥离规则与 dispatch 同源，
    // 基名最终可服务性仍由 dispatch 查模型列表判定，此处仅准入放行）
    let cfg = wb_model_route::load_config(&state.data_dir);
    let bases = [
        wb_model_route::strip_max_suffix(stripped),
        wb_model_route::strip_route_suffix(stripped, &cfg).map(|(b, _)| b),
    ];
    for base in bases.into_iter().flatten() {
        if unified_catalog::whitelist_allows(&list, &base) {
            return None;
        }
    }
    Some(whitelist_error_response(model, proto))
}

/// 白名单拒绝响应壳（独立纯函数便于单测错误格式）
fn whitelist_error_response(model: &str, proto: Protocol) -> Response {
    let msg = format!(
        "model {} is not in the model whitelist; see GET /v1/models for allowed models",
        model
    );
    match proto {
        Protocol::Anthropic => anthropic_error(StatusCode::NOT_FOUND, "not_found_error", &msg),
        _ => openai_error(StatusCode::NOT_FOUND, "model_not_found", &msg),
    }
}

/// 根路径 Web 状态页：单文件内嵌 HTML，浏览器直访即可查看网关状态
/// （数据由页面自行拉取 /health 与鉴权端点，此处仅回静态资源）
pub async fn status_page() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        super::status_page::STATUS_PAGE_HTML,
    )
}

pub async fn health(State(state): State<Arc<ApiSharedState>>) -> impl IntoResponse {
    // 收敏（2026-10-12 审查 P2 移植）：/health 在 auth.rs 免鉴权放行（无条件
    // 豁免，2026-10-12 审查 P1 修复——容器非环回监听下仍需可达，探活依赖），
    // 原实现透出 total_credits/active_uid/last_error/池账号数/token 汇总
    // ——非环回监听时局域网内无 Key 即可抓取账号与积分画像，与「非环回强制
    // 鉴权」防线矛盾。收敏后探活仅保留存活布尔与低敏运维指标（无账号/凭据/
    // 积分信息）；完整诊断由需鉴权的 GET /status 承载
    // （字段超集，含双池账号明细与 token 分池统计）。issue #138 P2：补透
    // inflight（在途请求数）与 rss_kib（进程 RSS，KiB）——容器内存告警/OOM
    // 排查探针；RSS 读取失败（非 Linux 平台）省略字段
    // issue #138 P2：/health 探活仅透出低敏运维指标（inflight/rss_kib），
    // 完整诊断由需鉴权的 GET /status 承载
    let mut body = json!({
        "status": "ok",
        "running": true,
        "inflight": state.inflight.load(std::sync::atomic::Ordering::Relaxed),
    });
    if let Some(kib) = read_self_rss_kib() {
        body["rss_kib"] = json!(kib);
    }
    Json(body)
}

/// 进程 RSS（KiB，issue #138 P2）：仅 Linux（/proc/self/status VmRSS），
/// 其他平台 None（/health 相应省略字段）
#[cfg(target_os = "linux")]
fn read_self_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    line["VmRSS:".len()..].trim().split_whitespace().next()?.parse().ok()
}

/// 非 Linux 平台无统一 RSS 读取口（不做 /health 平台特化）
#[cfg(not(target_os = "linux"))]
fn read_self_rss_kib() -> Option<u64> {
    None
}

/// /healthz（T2.3/F-32）：三池均无可用账号 → 503，供探活/看门狗。
/// H1 修复（审查）：旧口径仅 Trae ∨ WB 且不查 hard_credit/积分过期/零积分——
/// 仅部署 Qoder 账号或全部账号 hard_credit 冷却时探活恒 503（可能触发误重启）。
/// 改用 has_selectable()（= pool::selectable 口径：健康 + 未禁用 + 未冷却 +
/// 积分未过期且非零），三池 × enabled 开关，与 /v1/models 徽章判定同源
pub async fn healthz(State(state): State<Arc<ApiSharedState>>) -> Response {
    let trae_enabled = state.trae_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let solo_ok = trae_enabled && state.pool.has_selectable();
    let wb_enabled = state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let wb_ok = wb_enabled && state.wb_pool.has_selectable();
    let qoder_enabled = state.qoder_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let qoder_ok = qoder_enabled && state.qoder_pool.has_selectable();
    // buddy-ai 独立池（§3.4 隔离清单）：healthz 四池化——仅部署 Intl 账号时探活同样正常
    let buddy_ai_enabled = state.buddy_ai_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let buddy_ai_ok = buddy_ai_enabled && state.buddy_ai_pool.has_selectable();
    let codearts_enabled = state.codearts_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let codearts_ok = codearts_enabled && state.codearts_pool.has_selectable();
    if solo_ok || wb_ok || qoder_ok || buddy_ai_ok || codearts_ok {
        (
            StatusCode::OK,
            axum::Json(json!({
                "status": "ok",
                "solo_available": solo_ok,
                "wb_available": wb_ok,
                "qoder_available": qoder_ok,
                "buddy_ai_available": buddy_ai_ok,
                "codearts_available": codearts_ok,
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "status": "unavailable", "reason": "no healthy account" })),
        )
            .into_response()
    }
}

pub async fn status(State(state): State<Arc<ApiSharedState>>) -> impl IntoResponse {
    // 金额两位归一：本平台空池 f64 求和产出 -0.0，直接序列化 "-0.0"（前端
    // 显示 "-0.00"）；+0.0 归一负零为 +0.0（IEEE -0.0 + 0.0 = +0.0）
    fn round2(v: f64) -> f64 {
        (v * 100.0).round() / 100.0 + 0.0
    }
    let pool = state.pool.status_list();
    let now: i64 = now_ts() as i64;
    let total = state.total_requests.load(std::sync::atomic::Ordering::Relaxed);
    let active = safe_lock(&state.active_uid).clone();
    let last_err = safe_lock(&state.last_error).clone();

    // 汇总统计
    let total_accounts = pool.len();
    let available = pool.iter().filter(|p| !p.disabled && !p.cooling).count();
    let cooling = pool.iter().filter(|p| p.cooling).count();
    let disabled = pool.iter().filter(|p| p.disabled).count();
    let total_credits: f64 = pool.iter().filter_map(|p| p.credits).sum();
    let total_credits = round2(total_credits);

    // 账号明细（inflight 为 F-77 账号级实时并发）
    let accounts: Vec<Value> = pool.iter().map(|p| {
        let status = if p.disabled {
            "disabled"
        } else if p.cooling {
            "cooling"
        } else if p.credits_expire_at.map_or(false, |exp| exp < now) {
            "expired"
        } else if p.credits.map_or(false, |c| c <= 0.0) {
            "no_credits"
        } else {
            "available"
        };
        json!({
            "uid": p.uid,
            "name": p.name,
            "status": status,
            "credits": p.credits,
            "credits_expire_at": p.credits_expire_at,
            "cooling": p.cooling,
            "cooldown_until": p.cooldown_until,
            "cooldown_reason": p.cooldown_reason,
            "disabled": p.disabled,
            "err_count": p.err_count,
            "state": p.state,
            "inflight": p.inflight,
        })
    }).collect();

    // WB 池画像（T2.3/F-32；inflight 为 F-77 账号级实时并发）
    let wb_pool = state.wb_pool.status_list();
    let wb_enabled = state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let wb_available = wb_pool.iter().filter(|p| !p.disabled && !p.cooling).count();
    let wb_cooling = wb_pool.iter().filter(|p| p.cooling).count();
    let wb_disabled = wb_pool.iter().filter(|p| p.disabled).count();
    let wb_total_credits: f64 = wb_pool.iter().filter_map(|p| p.credits).sum();

    // 今日 token 用量（四池合计，读内存用量快照，免磁盘 IO；/gw-status 状态页
    // 数据源——/health 收敏后不再携带 token 汇总，由本端点承载）
    let today = super::usage::today_key();
    let mut prompt_tokens: u64 = 0;
    let mut completion_tokens: u64 = 0;
    {
        let usage = safe_lock(&state.usage);
        for b in [
            super::usage::UsageBucket::Trae,
            super::usage::UsageBucket::Wb,
            super::usage::UsageBucket::Custom,
            super::usage::UsageBucket::Qoder,
        ] {
            if let Some(s) = usage.day_stats(b, &today) {
                prompt_tokens += s.prompt_tokens;
                completion_tokens += s.completion_tokens;
            }
        }
    }
    let wb_accounts: Vec<Value> = wb_pool.iter().map(|p| {
        json!({
            "uid": p.uid, "name": p.name, "credits": p.credits,
            "cooling": p.cooling, "cooldown_until": p.cooldown_until,
            "cooldown_reason": p.cooldown_reason, "disabled": p.disabled,
            "err_count": p.err_count, "state": p.state, "inflight": p.inflight,
        })
    }).collect();
    // F-77：per-account 并发列表（活跃账号 [{uid, name, inflight}]）——
    // 见下方 buddy-ai 画像块（三池合并后统一构造）
    let model_cooldowns: Vec<Value> = {
        let map = safe_lock(&state.model_cooldowns);
        map.iter()
            .filter(|(_, (until, _))| *until > now)
            .map(|(m, (until, fails))| json!({
                "model": m, "until": until, "remaining_s": until - now, "fails": fails,
            }))
            .collect()
    };

    // buddy-ai 独立池画像（阶段 2，§3.1 失败域隔离：与 wb 画面完全独立）
    let buddy_ai_pool_status = state.buddy_ai_pool.status_list();
    let buddy_ai_enabled = state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let buddy_ai_accounts: Vec<Value> = buddy_ai_pool_status.iter().map(|p| {
        json!({
            "uid": p.uid, "name": p.name, "credits": p.credits,
            "cooling": p.cooling, "cooldown_until": p.cooldown_until,
            "cooldown_reason": p.cooldown_reason, "disabled": p.disabled,
            "err_count": p.err_count, "state": p.state, "inflight": p.inflight,
        })
    }).collect();
    let buddy_ai_model_cooldowns: Vec<Value> = {
        let map = safe_lock(&state.buddy_ai_model_cooldowns);
        map.iter()
            .filter(|(_, (until, _))| *until > now)
            .map(|(m, (until, fails))| json!({
                "model": m, "until": until, "remaining_s": until - now, "fails": fails,
            }))
            .collect()
    };
    // buddy-ai 聚合补齐（gw-status KPI 分区用，与 wb 块同口径）
    let buddy_ai_available = buddy_ai_pool_status.iter().filter(|p| !p.disabled && !p.cooling).count();
    let buddy_ai_cooling = buddy_ai_pool_status.iter().filter(|p| p.cooling).count();
    let buddy_ai_disabled = buddy_ai_pool_status.iter().filter(|p| p.disabled).count();
    let buddy_ai_total_credits: f64 = buddy_ai_pool_status.iter().filter_map(|p| p.credits).sum();

    // ── gw-status 状态页扩容：Qoder / CodeArts 池画像（与 wb/buddy_ai 同口径
    // 聚合；Qoder 无积分余额概念，不汇总 credits）
    let qoder_pool_status = state.qoder_pool.status_list();
    let qoder_enabled = state.qoder_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let qoder_accounts: Vec<Value> = qoder_pool_status.iter().map(|p| {
        json!({
            "uid": p.uid, "name": p.name, "cooling": p.cooling,
            "cooldown_until": p.cooldown_until, "cooldown_reason": p.cooldown_reason,
            "disabled": p.disabled, "err_count": p.err_count,
            "state": p.state, "inflight": p.inflight,
        })
    }).collect();
    let codearts_pool_status = state.codearts_pool.status_list();
    let codearts_enabled = state.codearts_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let codearts_accounts: Vec<Value> = codearts_pool_status.iter().map(|p| {
        json!({
            "uid": p.uid, "name": p.name, "credits": p.credits, "cooling": p.cooling,
            "cooldown_until": p.cooldown_until, "cooldown_reason": p.cooldown_reason,
            "disabled": p.disabled, "err_count": p.err_count,
            "state": p.state, "inflight": p.inflight,
        })
    }).collect();
    let codearts_total_credits: f64 = codearts_pool_status.iter().filter_map(|p| p.credits).sum();

    // 应用显示（系统设置-应用显示）可见性：gw-status 各池分区随管理面设置收敛。
    // 读 app_settings kv（缺失/解析失败回退默认 = 全显示 + opt-in 关）；
    // pinned 固定应用与侧边栏 appVisibility::getPinnedApp 同口径——仅 trae/buddy/
    // qoder 可固定（opt-in 应用不参与固定，脏值回落 trae；state.rs 归一只重置
    // buddy-ai，此处对齐前端兜底），固定应用列入 hidden 也强制显示；
    // buddy-ai / CodeArts 为独立 opt-in 开关（默认隐藏，勾选显示），不走 hidden_apps
    let app_visibility = {
        let raw = crate::store::db(&state.data_dir).kv_get_raw("app_settings");
        let s: crate::models::Settings = raw
            .as_deref()
            .and_then(|r| serde_json::from_str(r).ok())
            .unwrap_or_default();
        let pinned = match s.pinned_app.as_str() {
            "trae" | "buddy" | "qoder" => s.pinned_app.as_str(),
            _ => "trae",
        };
        let vis = |k: &str| pinned == k || !s.hidden_apps.iter().any(|h| h == k);
        json!({
            "trae": vis("trae"),
            "buddy": vis("buddy"),
            "qoder": vis("qoder"),
            "buddy_ai": s.buddy_ai_visible,
            "codearts": s.codearts_visible,
        })
    };

    // buddy-ai 活跃账号并入 busy 画像（同一网关出口，并发可视性对齐三池）
    let active_accounts: Vec<Value> = pool
        .iter()
        .chain(wb_pool.iter())
        .chain(buddy_ai_pool_status.iter())
        .filter(|p| p.inflight > 0)
        .map(|p| json!({ "uid": p.uid, "name": p.name, "inflight": p.inflight }))
        .collect();

    Json(json!({
        "running": true,
        "total_requests": total,
        // 当前并发数（统一网关 §4.5）：InflightGuard RAII 维护，覆盖 6 业务端点
        "inflight": state.inflight.load(std::sync::atomic::Ordering::Relaxed),
        "active_uid": active,
        // F-77：per-account 并发列表（busy 账号实时画像）
        "active_accounts": active_accounts,
        "last_error": last_err,
        "tokens_today": {
            "prompt": prompt_tokens,
            "completion": completion_tokens,
        },
        "summary": {
            "total_accounts": total_accounts,
            "available": available,
            "cooling": cooling,
            "disabled": disabled,
            "total_credits": total_credits,
        },
        "accounts": accounts,
        // gw-status 状态页分区可见性（系统设置-应用显示收敛，见上方 app_visibility）
        "app_visibility": app_visibility,
        // Trae 池参与调度开关（关闭时 Trae 池分区在状态页隐藏，与其他池 enabled 同族）
        "trae_enabled": state.trae_enabled.load(std::sync::atomic::Ordering::Relaxed),
        "qoder": {
            "enabled": qoder_enabled,
            "total_accounts": qoder_pool_status.len(),
            "available": qoder_pool_status.iter().filter(|p| !p.disabled && !p.cooling).count(),
            "cooling": qoder_pool_status.iter().filter(|p| p.cooling).count(),
            "disabled": qoder_pool_status.iter().filter(|p| p.disabled).count(),
            "accounts": qoder_accounts,
        },
        "codearts": {
            "enabled": codearts_enabled,
            "total_accounts": codearts_pool_status.len(),
            "available": codearts_pool_status.iter().filter(|p| !p.disabled && !p.cooling).count(),
            "cooling": codearts_pool_status.iter().filter(|p| p.cooling).count(),
            "disabled": codearts_pool_status.iter().filter(|p| p.disabled).count(),
            "total_credits": round2(codearts_total_credits),
            "accounts": codearts_accounts,
        },
        "wb": {
            "enabled": wb_enabled,
            "total_accounts": wb_pool.len(),
            "available": wb_available,
            "cooling": wb_cooling,
            "disabled": wb_disabled,
            "total_credits": round2(wb_total_credits),
            "accounts": wb_accounts,
            "model_cooldowns": model_cooldowns,
            "sticky_sessions": state.wb_sticky.len(),
            // 上游健康探针（F-34 ④/§2.2）：-1 未探测 / 0 不可达 / 1 在线
            "probe_ok": state.wb_probe_ok.load(std::sync::atomic::Ordering::Relaxed),
            "probe_ts_ms": state.wb_probe_ts_ms.load(std::sync::atomic::Ordering::Relaxed),
        },
        "buddy_ai": {
            "enabled": buddy_ai_enabled,
            "total_accounts": buddy_ai_pool_status.len(),
            // 聚合补齐（gw-status BuddyAI 池 KPI 分区，与 wb 块同口径）
            "available": buddy_ai_available,
            "cooling": buddy_ai_cooling,
            "disabled": buddy_ai_disabled,
            "total_credits": round2(buddy_ai_total_credits),
            "accounts": buddy_ai_accounts,
            "model_cooldowns": buddy_ai_model_cooldowns,
            "sticky_sessions": state.buddy_ai_sticky.len(),
            // 上游健康探针（G8 审查修复）：与 wb 块同口径对齐，前端/监控可按
            // 池区分上游可达性；-1 未探测 / 0 不可达 / 1 在线
            "probe_ok": state.buddy_ai_probe_ok.load(std::sync::atomic::Ordering::Relaxed),
            "probe_ts_ms": state.buddy_ai_probe_ts_ms.load(std::sync::atomic::Ordering::Relaxed),
        },
    }))
}

/// 对外 /v1/models 条目可见性（issue #145）：
/// ① WB 准入口径——wb_enabled=false 时仅 WB 系源（buddy / buddy-ai）的条目不发布，
///    多源模型保留（仍可由 Trae 源服务 §3.4；buddy-ai 开启时 CN 目录模型经 buddy-ai
///    池仍可路由，不得在准入目录层被滤掉——与 dispatch available 门控同口径）。
///    判定将 s.disabled 视同源不存在，防「WB 关 + 仅剩 Trae 源被 L1 禁用」组合
///    产生幽灵条目（目录列出但任何请求都 400 wb_upstream_disabled）；
/// ② issue #145：全部源被 L1 显式禁用的条目不对外发布（管理端 api_unified_models
///    不受此限，仍可见以便重新启用）
fn models_entry_visible(
    m: &unified_catalog::UnifiedModel,
    wb_enabled: bool,
    buddy_ai_enabled: bool,
) -> bool {
    (wb_enabled
        || buddy_ai_enabled
        || !m.sources
            .iter()
            .all(|s| s.pool == "buddy" || s.pool == "buddy-ai" || s.disabled))
        && !m.sources.iter().all(|s| s.disabled)
}

pub async fn models(State(state): State<Arc<ApiSharedState>>) -> impl IntoResponse {
    // 统一模型目录（§3.4）：实时聚合 data/api_models.json（Trae，元数据四层链）
    // 与 data/wb_model_catalog.json（Buddy），纯派生不落盘。官网/目录同步后
    // 无需重启 API 服务即可通过 /v1/models 看到最新列表
    let wb_enabled = state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed);
    // 可用性标记运行时派生（§3.3 #5）：HTTP 端点用实时池健康；
    // Trae 开关（trae_enabled，默认开）参与徽章判定——关闭时 Trae 源徽章置灰
    let trae_enabled = state.trae_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let trae_ok = trae_enabled && state.pool.has_selectable();
    let buddy_ok = state.wb_pool.has_selectable();
    // Qoder 源旗标（p3-3）：条目始终入表（开关关闭时徽章置灰）
    let qoder_enabled = state.qoder_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let qoder_ok = state.qoder_pool.has_selectable();
    // CodeArts 源旗标（阶段2）：条目入表（开关关闭时徽章置灰）
    let codearts_enabled = state.codearts_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let codearts_ok = state.codearts_pool.has_selectable();
    // buddy-ai 源旗标（阶段 2 审查修复）：Intl 静态目录入统一目录（Intl 专属 id
    // 可被发现/加入白名单），徽章 = 开关 && 池健康
    let buddy_ai_enabled = state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let buddy_ai_ok = state.buddy_ai_pool.has_selectable();
    // Qwen3.8-Flash 免费活动覆盖（issue #111）：目录展示与取号/排序同口径
    let qoder_flash_free = state
        .qoder_flash_free_rate
        .load(std::sync::atomic::Ordering::Relaxed);
    let data_dir = state.data_dir.clone();
    // issue #90 修复③a：来源标识开关（dispatch_policy.model_source_labels）——
    // 开启后为多源同名模型附带池前缀别名条目（trae/xxx / buddy/xxx / buddy-ai/xxx
    // / qoder/xxx），客户端（如 CC Switch）可在同名模型间区分来源池（各池倍率与效果不同）
    let source_labels = dispatch::load_policy(&data_dir).model_source_labels;
    let list = tokio::task::spawn_blocking(move || {
        // issue #26：对外目录经全局白名单过滤（管理端 api_unified_models 不过滤）
        unified_catalog::unified_models_whitelisted_ex(
            &data_dir,
            wb_enabled,
            trae_ok,
            buddy_ok,
            Some((qoder_enabled, qoder_ok)),
            Some((buddy_ai_enabled, buddy_ai_ok)),
            qoder_flash_free,
            Some((codearts_enabled, codearts_ok)),
        )
    })
    .await
    .unwrap_or_default();
    // wb_enabled=false：仅 WB 系源（buddy / buddy-ai）的模型过滤，多源模型保留
    //（仍可由 Trae 源服务 §3.4；buddy-ai 开启时 CN 目录模型经 buddy-ai 池仍可路由，
    // 不得在准入目录层被滤掉——与 dispatch available 门控同口径）
    // issue #145：全部源被 L1 显式禁用的条目不对外发布（管理端 api_unified_models
    // 不受此限，仍可见以便重新启用）
    let entry_visible =
        |m: &unified_catalog::UnifiedModel| models_entry_visible(m, wb_enabled, buddy_ai_enabled);
    let mut data: Vec<Value> = list
        .iter()
        .filter(|m| entry_visible(m))
        .map(|m| {
            json!({
                "id": m.id,
                "object": "model",
                "created": 1753600000,
                "owned_by": "unified",
                "display": m.display,
                "rate": m.rate,
                "context_length": m.context_length,
                "max_tokens": m.max_tokens,
                "supports_image": m.supports_image,
                "supported_efforts": m.efforts,
                // Max Mode 支持（issue #38-1：UnifiedModel 已按支持表计算，
                // 此前手工序列化遗漏导致 release notes/手册声明的字段从未出现在响应中）
                "max_mode": m.max_mode,
                // 来源池集合：[{pool: "trae"|"buddy", rate, enabled}]（徽章/降级判定
                // 由客户端按元数据自决，勿硬编码 §3.4）
                "sources": m.sources,
                "manual": m.manual,
            })
        })
        .collect();
    // issue #90 修复③a：多源同名模型的池前缀别名条目（开关开启时追加，不改写
    // 原有 id——已有客户端零影响）。带前缀 id 请求经 resolve_target 锁定该池，
    // 白名单按裸名放行（whitelist_check 同步剥离）；别名条目随基础条目白名单
    // 过滤结果派生，不重复过滤
    if source_labels {
        // 别名随基础条目可见性派生（issue #145：全禁条目不生成别名）；
        // 被禁单源不发布前缀别名（trae/xxx 指向不可路由源无意义）
        for m in list.iter().filter(|m| entry_visible(m) && m.sources.len() >= 2) {
            // v3：custom 入别名列表（custom/xxx 前缀锁池直达与其他池同语义）
            for s in m.sources.iter().filter(|s| !s.disabled) {
                data.push(json!({
                    "id": format!("{}/{}", s.pool, m.id),
                    "object": "model",
                    "created": 1753600000,
                    "owned_by": "unified",
                    "display": format!("[{}] {}", s.pool, m.display),
                    "rate": s.rate,
                    "context_length": m.context_length,
                    "max_tokens": m.max_tokens,
                    "supports_image": m.supports_image,
                    "supported_efforts": m.efforts,
                    "max_mode": m.max_mode,
                    "sources": m.sources,
                    // 别名标记：客户端可据此折叠展示；source_pool = 该 id 实际锁定的池
                    "alias_of": m.id,
                    "source_pool": s.pool,
                    "manual": m.manual,
                }));
            }
        }
    }
    Json(json!({ "object": "list", "data": data }))
}

/// issue #239 模型锁 header 解析：`X-Aiwork-Model-Lock: 1|true`（大小写不敏感）→ true。
/// 请求级逃生口：锁定后跳过后台任务降级/长上下文降档，指定模型刚性透传。
/// body 字段 `aiwork_model_lock` 按端点原始请求体另行解析（resolve_target 内读
/// peek；responses_api 调用点读 peek）——中间层会剥未知字段的客户端用 header 最稳妥。
fn header_model_lock(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get("x-aiwork-model-lock")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

pub async fn chat_completions(
    State(state): State<Arc<ApiSharedState>>,
    key_id: Option<Extension<KeyId>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if body.len() > max_body_bytes() {
        return openai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            &body_too_large_msg(),
        );
    }

    // T5.6② 单端口协议区分：anthropic-version 头出现 → 客户端实为 Anthropic
    // Messages 协议，按路径分流给出明确指引（避免三协议混投后字段级静默错乱）
    if headers.contains_key("anthropic-version") {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "wrong_endpoint",
            "检测到 anthropic-version 头：该请求应为 Anthropic Messages 协议，请改用 POST /v1/messages（本网关单端口三协议按路径区分）",
        );
    }

    state
        .total_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let body_vec = body.to_vec();
    // 校验 JSON：无效请求体直接 400，不转发上游（与 /v1/messages 行为对齐）
    let peek: Value = match serde_json::from_slice(&body_vec) {
        Ok(v) => v,
        Err(e) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("invalid JSON body: {}", e),
            )
        }
    };
    // issue #299：messages 缺失/空数组是调用方结构性错误，本地 400 给可读原因，
    // 不占上游往返与换号重试（上游对空 messages 也只回语义模糊的 4001）
    if peek
        .get("messages")
        .and_then(|v| v.as_array())
        .is_none_or(|a| a.is_empty())
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request: messages must not be empty",
        );
    }
    let stream = peek.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let model = peek
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&state.default_model)
        .to_string();
    // issue #26 白名单准入（空名单不限）
    if let Some(resp) = whitelist_check(&state, &model, Protocol::OpenAi) {
        return resp;
    }
    let state_clone = state.clone();
    let start_ts = std::time::Instant::now();
    let key_str = key_id.map(|Extension(k)| k.0).unwrap_or_else(|| "anonymous".to_string());

    // 统一调度分流点（§4.1 ③~⑥）：resolve_target 决定资源池/会话池粘性/跨池回退/
    // 错误矩阵，替代原 resolve_wb_target 单向判定；默认策略下行为与改造前一致（§9.1）。
    // inflight guard 随执行路径持有至请求结束（流式含整个后台任务）
    let guard = state.inflight_guard();
    match dispatch::resolve_target(&state, &model, &peek, Some(&key_str), header_model_lock(&headers)) {
        Err(e) => dispatch_error_response(
            &state, e, Protocol::OpenAi, &model, stream, &key_str,
            start_ts.elapsed().as_millis() as u64,
        ),
        Ok(r) => match r.pool {
            // buddy-ai（阶段 2）：与 Buddy 档共用执行内核，视图按池分流
            TargetPool::Buddy | TargetPool::BuddyAi => {
                // T5.3 默认深度思考：客户端未带 reasoning_effort 时注入 high
                let explicit = peek.get("reasoning_effort").and_then(|v| v.as_str()).is_some();
                let hint = effective_effort_hint(&state, r.effort_hint, explicit);
                let body_vec = apply_effort_hint(body_vec, hint);
                let buddy_ai = r.pool == TargetPool::BuddyAi;
                // issue #213 S6 伪流式分流：开关开时走聚合内核合成 SSE（断流/空完成
                // 全可无损换号重试），耗尽走跨池兜底移交
                if stream && state.pseudo_stream_on(buddy_ai) {
                    return wb_route::wb_pseudo_stream(state_clone, buddy_ai, body_vec, r.model, start_ts, Protocol::OpenAi, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                if stream {
                    return wb_route::wb_stream_chat(state_clone, buddy_ai, body_vec, r.model, start_ts, Protocol::OpenAi, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return wb_route::wb_aggregate_chat(state_clone, buddy_ai, body_vec, r.model, stream, start_ts, Protocol::OpenAi, key_str, guard, std::collections::HashSet::new()).await;
            }
            TargetPool::Qoder => {
                // Qoder 上游（p3-3）：请求体由执行路径按目录条目构造（agent 信封），
                // 无 effort/后缀预处理（思考档位由 resolve_thinking 按条目解析）
                if stream {
                    return super::qoder_route::qoder_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::OpenAi, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return super::qoder_route::qoder_aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAi, key_str, guard).await;
            }
            TargetPool::CodeArts => {
                // CodeArts 上游（阶段2）：AK/SK 签名推理，OpenAI 兼容 SSE
                if stream {
                    return super::codearts_route::codearts_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::OpenAi, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return super::codearts_route::codearts_aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAi, key_str, guard).await;
            }
            TargetPool::Trae => {
                // issue #31 T3.2/T3.3：Trae 池 effort 通道（默认思考两池对齐）——
                // 显式 reasoning_effort / 路由级提示 / 默认思考 → wire 档位注入
                let explicit = peek
                    .get("reasoning_effort")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let wire = trae_effort_wire(&state, r.effort_hint, explicit, &r.model);
                let ctx_max = super::context_window::trae_wants_max(&state.data_dir, &r.model);
                let body_vec = inject_trae_outbound(
                    &state.data_dir, body_vec, wire, r.max_mode_hint, ctx_max, &model, &r.model,
                );
                // issue #241 伪流式分流：开关开时走 Trae 聚合内核合成 SSE
                //（流内 4054/断流/空完成全部可无损换号重试）
                if stream && state.trae_pseudo_stream.load(std::sync::atomic::Ordering::Relaxed) {
                    return trae_pseudo_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::OpenAi, key_str, guard, r.fallback_chain);
                }
                if stream {
                    stream_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAi, key_str, guard, r.fallback_chain)
                } else {
                    aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAi, key_str, guard, r.fallback_chain).await
                }
            }
            TargetPool::Custom => {
                // 自定义上游组执行（P2）：同名多条 = 上游组，组内加权轮询+轮换；
                // 条目可能热更新，执行时重读全量 enabled 组，缺失（已被删）按 404 报错
                let group = super::custom_models::find_enabled_all(&state.data_dir, &model);
                if group.is_empty() {
                    openai_error(StatusCode::NOT_FOUND, "model_not_found", &format!("自定义模型 {} 已被删除", model))
                } else if stream {
                    custom_route::custom_stream_chat(state_clone, body_vec, r.model, group, start_ts, Protocol::OpenAi, key_str, guard)
                } else {
                    custom_route::custom_aggregate_chat(state_clone, body_vec, r.model, group, stream, start_ts, Protocol::OpenAi, key_str, guard).await
                }
            }
        },
    }
}

/// Codex Responses API 端点（T4.1/F-40）：POST /v1/responses
///
/// 请求投影为 OpenAI 内部格式后复用 WB 上游既有管线（取号/重试/粘性/脱敏一份）。
/// 仅支持 WB 上游模型（Codex CLI `wire_api="responses"` 直配 base_url 的目标场景）；
/// 脱敏沿用全局 `wb_sanitize` 开关，审核命中按既有分级重试表退回重试。
pub async fn responses_api(
    State(state): State<Arc<ApiSharedState>>,
    key_id: Option<Extension<KeyId>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if body.len() > max_body_bytes() {
        return openai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            &body_too_large_msg(),
        );
    }

    state
        .total_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let peek: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("invalid JSON body: {}", e),
            )
        }
    };
    let stream = peek.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let model = peek
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&state.default_model)
        .to_string();
    // issue #26 白名单准入（空名单不限）
    if let Some(resp) = whitelist_check(&state, &model, Protocol::Responses) {
        return resp;
    }

    // Responses → OpenAI chat 内部格式（纯投影，失败即 400）
    let chat_body: Value = match super::wb_responses::responses_to_chat(&peek) {
        Ok(v) => v,
        Err(e) => {
            return openai_error(StatusCode::BAD_REQUEST, "invalid_request_error", &e);
        }
    };

    // F4 移植（审查 2026-10-13）：请求侧登记 namespace 分组展平编码名，随执行链
    // 下发；回程投影（流式/非流式/toolexec）仅对集合内命中者做 {name, namespace}
    // 还原——客户端原生扁平工具名可能天然含 `__`，无差别拆分会破坏工具分发
    let encoded_tools = super::wb_responses::encoded_tool_names(&peek);

    let state_clone = state.clone();
    let start_ts = std::time::Instant::now();
    let key_str = key_id.map(|Extension(k)| k.0).unwrap_or_else(|| "anonymous".to_string());
    // inflight guard：随执行路径持有至请求结束（§4.5）
    let guard = state.inflight_guard();

    // T5.2/F-61 四段路由解析（Responses 仅支持 WB 上游模型）
    // issue #239 模型锁：header `X-Aiwork-Model-Lock: 1` 或 Responses 原始 body
    // 顶层字段 `aiwork_model_lock: true`（chat_body 投影会丢未知字段，锁判定
    // 必须读 peek 原始体），跳过后台任务降级/长上下文降档
    let model_lock = header_model_lock(&headers)
        || peek
            .get("aiwork_model_lock")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let (resolved_model, route_hint) = match resolve_wb_target(&state, &model, &chat_body, model_lock) {
        Some(t) => t,
        None => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "model_not_found",
                &format!(
                    "model {} is not a WorkBuddy upstream model（/v1/responses 仅支持 WB 上游模型，目录见 /v1/models）",
                    model
                ),
            );
        }
    };
    // buddy-ai（阶段 2）：wb 档关闭且国际档开启时走国际池（与 /v1/chat 的
    // priority 语义一致：buddy 优先、buddy-ai 兜底；wb 开时保持现状 CN 路径）。
    // 审查修复（#6，仅注释明示边界不改行为）：wb 开启时 Intl 专属模型经
    // /v1/responses 仍投递 CN 上游（可能 4xx），与 /v1/chat 的 Intl 分流不对称
    // ——蓝本同位一致的有意设计（改之需动 resolve_wb_target 返回签名并波及
    // 多处调用点，风险大于收益）；/v1/chat 无此边界
    let wb_enabled = state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let buddy_ai_enabled = state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let buddy_ai = !wb_enabled && buddy_ai_enabled;
    if !wb_enabled && !buddy_ai_enabled {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "wb_upstream_disabled",
            "该模型属 WorkBuddy 上游，但 WB 上游未启用（api_pool.json wb_enabled）：请在「Buddy · 资源调度」页「资源开关与调度参数」中勾选「启用 WB 上游」并保存",
        );
    }
    {
        let view = if buddy_ai {
            wb_route::WbView::intl(state.clone())
        } else {
            wb_route::WbView::wb(state.clone())
        };
        if wb_route::model_cooling_remaining(&view, &resolved_model).is_some() {
            return model_cooling_response(&view, &resolved_model, Protocol::Responses);
        }
    }

    let mut chat_body = chat_body;
    // T5.5/F-64 工具代执行：客户端声明 web_search 类工具且开关开启 → 代理侧代执行编排
    if state.wb_tool_exec.load(std::sync::atomic::Ordering::Relaxed)
        && super::wb_toolexec::responses_declares_web_search(&peek)
    {
        return wb_route::wb_tool_exec_chat(
            state_clone,
            buddy_ai,
            chat_body,
            resolved_model,
            stream,
            start_ts,
            key_str,
            guard,
            encoded_tools,
        )
        .await;
    }
    chat_body["stream"] = json!(stream);
    // T5.3 默认深度思考（Responses: reasoning.effort 已投影为 reasoning_effort）
    let explicit = chat_body.get("reasoning_effort").and_then(|v| v.as_str()).is_some();
    let hint = effective_effort_hint(&state, route_hint, explicit);
    let body_vec = apply_effort_hint(serde_json::to_vec(&chat_body).unwrap_or_default(), hint);

    // issue #213 S6 伪流式分流：开关开时走聚合内核合成 SSE（断流/空完成全可无损
    // 换号重试）；encoded 集合同传（Responses 合成 delta 需排除已编码工具名）。
    // 注：wb_tool_exec_chat 路径不走伪流式分流（内部已是非流式聚合 + 合成 SSE）
    if stream && state.pseudo_stream_on(buddy_ai) {
        return wb_route::wb_pseudo_stream(state_clone, buddy_ai, body_vec, resolved_model, start_ts, Protocol::Responses, key_str, guard, encoded_tools, Vec::new());
    }
    if stream {
        wb_route::wb_stream_chat(state_clone, buddy_ai, body_vec, resolved_model, start_ts, Protocol::Responses, key_str, guard, encoded_tools, Vec::new())
    } else {
        wb_route::wb_aggregate_chat(state_clone, buddy_ai, body_vec, resolved_model, stream, start_ts, Protocol::Responses, key_str, guard, encoded_tools).await
    }
}

// ==================== issue #54 Claude Code 分类器模型兜底 ====================

/// 剥离模型名尾部的 `[1m]` 窗口标记（Claude 1M 上下文变体后缀），ASCII 大小写不敏感。
/// 纯字节尾比较：`[1m]` 全 ASCII（<0x80），不可能与多字节 UTF-8 尾字节混淆，
/// 切分点必为字符边界（'[' 起点）——任何输入不 panic。不引入 to_lowercase
/// 字节漂移（对照 wb_model_route::strip_suffix_ci 审查修复的同类切片问题）；
/// 仅识别尾部完整标记且剥离后非空
fn strip_bracket_1m(name: &str) -> Option<&str> {
    const SUFFIX: &[u8] = b"[1m]";
    let bytes = name.as_bytes();
    // 短路顺序保证：len > 4 先于切片，不会下溢
    if bytes.len() > SUFFIX.len()
        && bytes[bytes.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX)
    {
        Some(&name[..bytes.len() - SUFFIX.len()])
    } else {
        None
    }
}

/// 三池可路由判定（Anthropic 入口兜底专用）：Custom 直达命中 /
/// WB 路由解析命中目录且上游启用 / Trae 模型列表 canonical 命中
fn anthropic_model_servable(state: &ApiSharedState, model: &str) -> bool {
    if super::custom_models::find_enabled(&state.data_dir, model).is_some() {
        return true;
    }
    let cfg = wb_model_route::load_config(&state.data_dir);
    let catalog = wb_catalog::load(&state.data_dir);
    let r = wb_model_route::resolve(&cfg, &catalog, model);
    if state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed)
        && wb_catalog::find(&catalog, &r.model).is_some()
    {
        return true;
    }
    // G6 审查修复：buddy-ai 国际档对称判定——/v1/messages 经 dispatch 已可路由
    // Intl 目录模型（TargetPool::BuddyAi），本判定原先只认 CN 目录，纯国际档
    // 用户（wb 关、intl 开）被误判不可路由，分类器名一律回落默认模型。仅按
    // 请求原名直查 Intl 目录：Intl 专属 id（如 deepseek-v4.1-flash）不经 CN
    // 四段路由映射，原名即 dispatch 路由名。不可用 r.model（上方 CN 目录
    // resolve 结果，claude-* 系会被映射成 CN 模型名）查 Intl 目录——映射名
    // 恰在 Intl 目录时会产生假阳性，分类器名被误判「可路由」而跳过回落
    if state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        let intl_catalog = wb_catalog::buddy_ai_load(&state.data_dir);
        if wb_catalog::find(&intl_catalog, model).is_some() {
            return true;
        }
    }
    super::models_sync::load_models(&state.data_dir)
        .iter()
        .any(|m| unified_catalog::canonical_id(&m.id) == unified_catalog::canonical_id(model))
}

/// Claude Code auto 模式（v2.1.83+）把权限审批交给独立「安全分类器」模型：
/// 分类器以 side_query 请求本网关 `/v1/messages`，模型名为 Claude Code 服务端
/// feature flag 下发的官方名（如 `claude-sonnet-5[1m]`）——无环境变量可覆盖，
/// 三池不可路由时上游必 4001/失败，Claude Code 随即 fail-closed 报
/// "temporarily unavailable (timed out)" 并阻断 Bash/Write（issue #54）。
///
/// 入口兜底：原名可路由 → 原样（WB 用户经内置系列 claude-* 映射的行为不变）；
/// 剥离 `[1m]` 标记后基名可路由 → 用基名；仍不可路由的 `claude-*` 系名
/// （Anthropic 内部名，上游不可能服务）回落网关默认模型。
/// 返回 Some(改写后模型名)；None = 原样保留（非 claude 未知名维持透传语义）
fn anthropic_model_fallback(state: &ApiSharedState, model: &str) -> Option<String> {
    let m = model.trim();
    if m.is_empty() {
        return None;
    }
    // 热路径短路（零分配）：仅 claude-* 系名与带 [1m] 窗口标记的请求参与判定
    let bytes = m.as_bytes();
    let is_claude = bytes.len() >= 6 && bytes[..6].eq_ignore_ascii_case(b"claude");
    let has_1m = strip_bracket_1m(m).is_some();
    if !is_claude && !has_1m {
        return None;
    }
    // ① 原名可路由（含 Custom 命中、WB 系列映射命中且启用）→ 原样保留
    if anthropic_model_servable(state, m) {
        return None;
    }
    // ② 剥 [1m] 后基名可路由（如用户以基名配置了 Custom claude 条目）→ 用基名
    if let Some(base) = strip_bracket_1m(m) {
        if anthropic_model_servable(state, base) {
            return Some(base.to_string());
        }
    }
    // ③ claude-* 系不可路由 → 回落网关默认模型；非 claude 未知名维持透传
    //（与 dispatch t07 透传语义零行为差异）。边界：默认模型自身不可服务时
    // 不再二次改写，与「未指定 model 的请求」走同一失败路径，行为一致
    let default = state.default_model.trim();
    if is_claude && !default.is_empty() && !default.eq_ignore_ascii_case(m) {
        return Some(default.to_string());
    }
    None
}

/// Anthropic Messages 端点（F-39：+Anthropic 适配）
/// 请求：POST /v1/messages，鉴权支持 x-api-key 或 Authorization: Bearer
pub async fn messages(
    State(state): State<Arc<ApiSharedState>>,
    key_id: Option<Extension<KeyId>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if body.len() > max_body_bytes() {
        return anthropic_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            &body_too_large_msg(),
        );
    }

    state
        .total_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // 校验 JSON 并预读 stream/model，再整体转为 OpenAI 内部格式复用现有链路
    let peek: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return anthropic_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("invalid JSON body: {}", e),
            )
        }
    };
    // 审查修复（M，2026-12-24）：空数组同样本地 400（与 OpenAI 入口 issue #299
    // 口径对齐）——空 messages 经 anthropic_to_openai 直投上游只回语义模糊 4001
    if peek
        .get("messages")
        .and_then(|m| m.as_array())
        .is_none_or(|a| a.is_empty())
    {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "messages: field required and must not be empty",
        );
    }
    let stream = peek.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut model = peek
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&state.default_model)
        .to_string();
    // issue #54 分类器模型兜底：改写原子生效——peek 插入与 body 重序列化任一步
    // 失败则整体跳过（model 变量与请求体模型名永不不一致），保证调度、outbound
    // 转换与白名单准入使用同一（可路由）模型名
    let mut peek = peek;
    let mut body = body;
    if let Some(rewritten) = anthropic_model_fallback(&state, &model) {
        let new_body = peek
            .as_object_mut()
            .map(|obj| {
                obj.insert("model".into(), serde_json::Value::String(rewritten.clone()));
            })
            .and_then(|_| serde_json::to_vec(&peek).ok())
            .map(axum::body::Bytes::from);
        if let Some(bytes) = new_body {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "anthropic model fallback (issue #54): model={} -> {}",
                    model, rewritten
                ),
            );
            body = bytes;
            model = rewritten;
        }
    }
    // issue #26 白名单准入（空名单不限）
    if let Some(resp) = whitelist_check(&state, &model, Protocol::Anthropic) {
        return resp;
    }

    let body_vec = super::payload::anthropic_to_openai(&body);
    let state_clone = state.clone();
    let start_ts = std::time::Instant::now();
    let key_str = key_id.map(|Extension(k)| k.0).unwrap_or_else(|| "anonymous".to_string());

    // 统一调度分流点（§4.1）：resolve_target 决定资源池/回退/错误矩阵；
    // guard 随执行路径持有至请求结束（流式含整个后台任务）
    let guard = state.inflight_guard();
    match dispatch::resolve_target(&state, &model, &peek, Some(&key_str), header_model_lock(&headers)) {
        Err(e) => dispatch_error_response(
            &state, e, Protocol::Anthropic, &model, stream, &key_str,
            start_ts.elapsed().as_millis() as u64,
        ),
        Ok(r) => match r.pool {
            // buddy-ai（阶段 2）：与 Buddy 档共用执行内核，视图按池分流
            TargetPool::Buddy | TargetPool::BuddyAi => {
                // T5.3 默认深度思考：Anthropic 侧 thinking 参数视为显式请求
                let explicit = peek.get("thinking").map_or(false, |t| !t.is_null());
                let hint = effective_effort_hint(&state, r.effort_hint, explicit);
                let body_vec = apply_effort_hint(body_vec, hint);
                let buddy_ai = r.pool == TargetPool::BuddyAi;
                // issue #213 S6 伪流式分流（口径同 OpenAI 分流点）
                if stream && state.pseudo_stream_on(buddy_ai) {
                    return wb_route::wb_pseudo_stream(state_clone, buddy_ai, body_vec, r.model, start_ts, Protocol::Anthropic, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                if stream {
                    return wb_route::wb_stream_chat(state_clone, buddy_ai, body_vec, r.model, start_ts, Protocol::Anthropic, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return wb_route::wb_aggregate_chat(state_clone, buddy_ai, body_vec, r.model, stream, start_ts, Protocol::Anthropic, key_str, guard, std::collections::HashSet::new()).await;
            }
            TargetPool::Qoder => {
                // Qoder 上游（p3-3）：Anthropic 入参已在端点层投影为 OpenAI 内部格式
                if stream {
                    return super::qoder_route::qoder_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::Anthropic, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return super::qoder_route::qoder_aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::Anthropic, key_str, guard).await;
            }
            TargetPool::CodeArts => {
                if stream {
                    return super::codearts_route::codearts_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::Anthropic, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return super::codearts_route::codearts_aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::Anthropic, key_str, guard).await;
            }
            TargetPool::Trae => {
                // issue #31 T3.2/T3.3：Anthropic thinking 参数视为显式请求
                //（enabled → high 档；disabled → 空串短路默认思考与路由提示）
                let explicit = match peek.get("thinking") {
                    Some(t) if !t.is_null() => {
                        match t.get("type").and_then(|v| v.as_str()) {
                            Some("enabled") => Some("high".to_string()),
                            // 显式关闭（type=disabled 等已知关闭形态）：空串经
                            // trae_request_wire 短路 → 不下发
                            Some(_) => Some(String::new()),
                            // 缺 type（非合规形态，如仅 {"budget_tokens":N}）：对齐
                            // Buddy 侧「thinking 存在即显式开启」语义，判为开启
                            None => Some("high".to_string()),
                        }
                    }
                    _ => None,
                };
                let wire = trae_effort_wire(&state, r.effort_hint, explicit, &r.model);
                let ctx_max = super::context_window::trae_wants_max(&state.data_dir, &r.model);
                let body_vec = inject_trae_outbound(
                    &state.data_dir, body_vec, wire, r.max_mode_hint, ctx_max, &model, &r.model,
                );
                // issue #241 伪流式分流（口径同 /v1/chat/completions Trae 分支）
                if stream && state.trae_pseudo_stream.load(std::sync::atomic::Ordering::Relaxed) {
                    return trae_pseudo_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::Anthropic, key_str, guard, r.fallback_chain);
                }
                if stream {
                    stream_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::Anthropic, key_str, guard, r.fallback_chain)
                } else {
                    aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::Anthropic, key_str, guard, r.fallback_chain).await
                }
            }
            TargetPool::Custom => {
                // 自定义上游组执行（P2）：同名多条 = 上游组（注释同 /v1/chat/completions 分支）
                let group = super::custom_models::find_enabled_all(&state.data_dir, &model);
                if group.is_empty() {
                    anthropic_error(StatusCode::NOT_FOUND, "model_not_found", &format!("自定义模型 {} 已被删除", model))
                } else if stream {
                    custom_route::custom_stream_chat(state_clone, body_vec, r.model, group, start_ts, Protocol::Anthropic, key_str, guard)
                } else {
                    custom_route::custom_aggregate_chat(state_clone, body_vec, r.model, group, stream, start_ts, Protocol::Anthropic, key_str, guard).await
                }
            }
        },
    }
}

/// OpenAI legacy text completions 端点（T9）
/// prompt（string 或 string[]）转单条 user message 复用现有链路，响应包装回
/// text_completion 结构。suffix/echo/logprobs/n 等参数不支持（忽略，上游单次补全）
pub async fn completions(
    State(state): State<Arc<ApiSharedState>>,
    key_id: Option<Extension<KeyId>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if body.len() > max_body_bytes() {
        return openai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            &body_too_large_msg(),
        );
    }

    state
        .total_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let peek: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("invalid JSON body: {}", e),
            )
        }
    };
    let prompt_text = match peek.get("prompt") {
        Some(Value::String(s)) => s.clone(),
        // 多段 prompt：拼接为单个 prompt（上游一次只产出一个补全，无法返回多 choice）
        Some(Value::Array(arr)) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if parts.is_empty() {
                return openai_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "prompt: array must contain strings",
                );
            }
            parts.join("\n\n")
        }
        _ => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "prompt: field required",
            )
        }
    };
    if prompt_text.trim().is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "prompt: must not be empty",
        );
    }
    let stream = peek.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let model = peek
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&state.default_model)
        .to_string();
    // issue #26 白名单准入（空名单不限）
    if let Some(resp) = whitelist_check(&state, &model, Protocol::OpenAiText) {
        return resp;
    }

    // prompt → user message，复用 /v1/chat/completions 内部链路
    let internal = json!({
        "model": model,
        "stream": stream,
        "messages": [{ "role": "user", "content": prompt_text }],
    });
    let body_vec = internal.to_string().into_bytes();

    let state_clone = state.clone();
    let start_ts = std::time::Instant::now();
    let key_str = key_id.map(|Extension(k)| k.0).unwrap_or_else(|| "anonymous".to_string());

    // 统一调度分流点（§4.1）；guard 随执行路径持有至请求结束
    let guard = state.inflight_guard();
    match dispatch::resolve_target(&state, &model, &internal, Some(&key_str), header_model_lock(&headers)) {
        Err(e) => dispatch_error_response(
            &state, e, Protocol::OpenAiText, &model, stream, &key_str,
            start_ts.elapsed().as_millis() as u64,
        ),
        Ok(r) => match r.pool {
            // buddy-ai（阶段 2）：与 Buddy 档共用执行内核，视图按池分流
            TargetPool::Buddy | TargetPool::BuddyAi => {
                // T5.3 默认深度思考（text completions 无 effort 字段 → 默认思考直接生效）
                let hint = effective_effort_hint(&state, r.effort_hint, false);
                let body_vec = apply_effort_hint(body_vec, hint);
                let buddy_ai = r.pool == TargetPool::BuddyAi;
                // issue #213 S6 伪流式分流（口径同 OpenAI 分流点）
                if stream && state.pseudo_stream_on(buddy_ai) {
                    return wb_route::wb_pseudo_stream(state_clone, buddy_ai, body_vec, r.model, start_ts, Protocol::OpenAiText, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                if stream {
                    return wb_route::wb_stream_chat(state_clone, buddy_ai, body_vec, r.model, start_ts, Protocol::OpenAiText, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return wb_route::wb_aggregate_chat(state_clone, buddy_ai, body_vec, r.model, stream, start_ts, Protocol::OpenAiText, key_str, guard, std::collections::HashSet::new()).await;
            }
            TargetPool::Qoder => {
                // Qoder 上游（p3-3）：text completions 入参已在端点层投影为内部格式
                if stream {
                    return super::qoder_route::qoder_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::OpenAiText, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return super::qoder_route::qoder_aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAiText, key_str, guard).await;
            }
            TargetPool::CodeArts => {
                if stream {
                    return super::codearts_route::codearts_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::OpenAiText, key_str, guard, std::collections::HashSet::new(), r.fallback_chain);
                }
                return super::codearts_route::codearts_aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAiText, key_str, guard).await;
            }
            TargetPool::Trae => {
                // issue #31 T3.2/T3.3：text completions 无 effort 字段 → 仅默认思考生效
                let wire = trae_effort_wire(&state, r.effort_hint, None, &r.model);
                let ctx_max = super::context_window::trae_wants_max(&state.data_dir, &r.model);
                let body_vec = inject_trae_outbound(
                    &state.data_dir, body_vec, wire, r.max_mode_hint, ctx_max, &model, &r.model,
                );
                // issue #241 伪流式分流（口径同 /v1/chat/completions Trae 分支）
                if stream && state.trae_pseudo_stream.load(std::sync::atomic::Ordering::Relaxed) {
                    return trae_pseudo_stream_chat(state_clone, body_vec, r.model, start_ts, Protocol::OpenAiText, key_str, guard, r.fallback_chain);
                }
                if stream {
                    stream_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAiText, key_str, guard, r.fallback_chain)
                } else {
                    aggregate_chat(state_clone, body_vec, r.model, stream, start_ts, Protocol::OpenAiText, key_str, guard, r.fallback_chain).await
                }
            }
            TargetPool::Custom => {
                // 自定义上游组执行（P2）：同名多条 = 上游组（注释同 /v1/chat/completions 分支）
                let group = super::custom_models::find_enabled_all(&state.data_dir, &model);
                if group.is_empty() {
                    openai_error(StatusCode::NOT_FOUND, "model_not_found", &format!("自定义模型 {} 已被删除", model))
                } else if stream {
                    custom_route::custom_stream_chat(state_clone, body_vec, r.model, group, start_ts, Protocol::OpenAiText, key_str, guard)
                } else {
                    custom_route::custom_aggregate_chat(state_clone, body_vec, r.model, group, stream, start_ts, Protocol::OpenAiText, key_str, guard).await
                }
            }
        },
    }
}

/// /v1/embeddings：上游 SOLO 无向量能力，明确返回 501（不做假实现）
pub async fn embeddings() -> Response {
    openai_error(
        StatusCode::NOT_IMPLEMENTED,
        "not_supported",
        "上游服务无 embeddings 能力，本网关不支持 /v1/embeddings，请使用 /v1/chat/completions 或 /v1/completions",
    )
}

/// /v1/images/generations 文生图（T5.4/F-63）：投影 WB 上游生图端点
pub async fn images_generations(
    State(state): State<Arc<ApiSharedState>>,
    key_id: Option<Extension<KeyId>>,
    body: axum::body::Bytes,
) -> Response {
    images_entry(state, key_id, body, false).await
}

/// /v1/images/edits 图生图（T5.4/F-63）：接受 JSON（image 为 base64/data URL）。
/// 注：OpenAI SDK 默认 multipart/form-data；本端点仅接受 JSON 变体（零新增依赖红线），
/// 客户端需将图像读为 base64 后以 JSON 提交。
pub async fn images_edits(
    State(state): State<Arc<ApiSharedState>>,
    key_id: Option<Extension<KeyId>>,
    body: axum::body::Bytes,
) -> Response {
    images_entry(state, key_id, body, true).await
}

async fn images_entry(
    state: Arc<ApiSharedState>,
    key_id: Option<Extension<KeyId>>,
    body: axum::body::Bytes,
    is_edit: bool,
) -> Response {
    state
        .total_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // inflight guard（§4.5）：async fn 全程 inline await，作用域即请求生命周期
    let _guard = state.inflight_guard();
    if body.len() > max_body_bytes() {
        return openai_error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large", &body_too_large_msg());
    }
    let peek: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return openai_error(StatusCode::BAD_REQUEST, "invalid_request_error", &format!("invalid JSON body: {}", e)),
    };
    let model = peek
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("hy4")
        .to_string();
    // issue #26 白名单准入（空名单不限）
    if let Some(resp) = whitelist_check(&state, &model, Protocol::OpenAi) {
        return resp;
    }
    let prompt = peek.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let image_b64 = peek.get("image").and_then(|v| v.as_str()).map(str::to_string);
    let key_str = key_id.map(|Extension(k)| k.0).unwrap_or_else(|| "anonymous".to_string());
    let start_ts = std::time::Instant::now();
    // 请求日志附带的 API Key 展示名（匿名/未知 → 空串，日志显示 "-"）
    let key_name = super::api_keys::key_name_for(&state.data_dir, &key_str);

    // 校验（目录命中 + 图片模态 + prompt/image 非空）
    let catalog = wb_catalog::load(&state.data_dir);
    if let Err((code, msg)) = super::wb_images::validate(
        &catalog,
        &model,
        &prompt,
        if is_edit { Some(image_b64.as_deref().unwrap_or("")) } else { None },
    ) {
        return openai_error(
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            "invalid_request_error",
            &msg,
        );
    }

    // 取健康 WB 账号（生图无粘性语义，任一健康账号）；携带当前请求 Key 的
    // 约束（P1 修复4c）：白名单 allowed_accounts 过滤 + dedicated 专一锁定，
    // 与 wb_route 同款解析；Key 无约束/匿名（constraints_for 为 None）时不限制。
    // issue #25 资源池绑定：Key 绑定 trae 时约束作用域不在 WB 池（白名单空），
    // 生图仍用 WB 池但不应用 Trae 账号白名单（避免误过滤）。
    // issue #30 混合白名单：按前缀作用域提取 Buddy 条目（空集 = 排除，不得过滤）
    let (allowed_set, dedicated) = super::api_keys::constraints_for(&state.data_dir, &key_str)
        .and_then(|k| k.pool_constraints("buddy"))
        .map_or((None, None), |c| (c.allowed, c.dedicated));
    let picked = {
        let tried = HashSet::new();
        state
            .wb_pool
            .pick_excluding_constrained_ev(&tried, allowed_set.as_ref(), dedicated.as_deref(), false)
            .map(|(p, ev)| {
                // F-77⑤ 可观测：busy_yield / busy_fallback 调度事件
                if let Some(ev) = ev {
                    state.logger.log_sched_event(&ev);
                }
                p
            })
    };
    let Some(picked) = picked else {
        return openai_error(StatusCode::SERVICE_UNAVAILABLE, "no_healthy_account", "no healthy WB account available");
    };
    let creds = super::wb_upstream::WbCreds {
        id: picked.uid.clone(),
        uid: picked.uid.clone(),
        name: String::new(),
        token: picked.jwt.clone(),
        domain: picked.domain.clone(),
        enterprise_id: picked.enterprise_id.clone(),
        global_region: picked.global_region,
    };

    let result = tokio::task::spawn_blocking(move || super::wb_images::generate(&creds, &peek))
        .await
        .unwrap_or_else(|e| Err((500u16, format!("task join error: {e}"))));
    let duration_ms = start_ts.elapsed().as_millis() as u64;
    match result {
        Ok(resp) => {
            // P1 修复4a：WB 账号服务的请求记 wb 桶（is_wb=true），与 Trae 侧分账
            state.record_usage(true, &model, &picked.uid, &key_str, true, false, duration_ms, 0, 0);
            state.wb_pool.note_success(&picked.uid);
            // P1 修复4b：上游池为 buddy，日志池归属同步纠正
            state.logger.log_request(
                "buddy", "POST",
                if is_edit { "/v1/images/edits" } else { "/v1/images/generations" },
                &model, false, 200, &picked.uid, duration_ms, &key_name,
                &state.wb_pool.name_of(&picked.uid), None,
            );
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(resp.to_string()))
                .unwrap_or_else(|_| internal_error_response())
        }
        Err((code, msg)) => {
            state.record_usage(true, &model, &picked.uid, &key_str, false, false, duration_ms, 0, 0);
            state.logger.log_request(
                "buddy", "POST",
                if is_edit { "/v1/images/edits" } else { "/v1/images/generations" },
                &model, false, code, &picked.uid, duration_ms, &key_name,
                &state.wb_pool.name_of(&picked.uid), Some(&msg),
            );
            openai_error(
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
                "upstream_error",
                &msg,
            )
        }
    }
}

// ==================== Streaming ====================

/// issue #25 资源池绑定：Key 绑定 trae 时 F-35 约束（白名单/专一）作用于 Trae 池；
/// 其余情况（未绑定旧语义/绑定 buddy/匿名）返回 (None, None) = 不限制。
/// F-35 旧语义兼容：未绑定 Key 的白名单历来只作用 WB 池，绝不能波及 Trae。
/// issue #30 混合白名单：带池前缀的未绑定 Key 按前缀作用域提取 Trae 条目
/// （零条目 = 空集排除）。pub(crate) 供 dispatch 测试模块复用 Fixture 覆盖四种作用域
pub(crate) fn trae_pool_constraints(
    state: &ApiSharedState,
    key_id: &str,
) -> (Option<HashSet<String>>, Option<String>) {
    super::api_keys::constraints_for(&state.data_dir, key_id)
        .and_then(|kc| kc.pool_constraints("trae"))
        .map_or((None, None), |c| (c.allowed, c.dedicated))
}

/// Trae 模型多模态能力查询（审查修复 C）：查 models_sync 目录 supports_image 字段。
/// Some(true) = 目录显式声明支持图片；Some(false) = 目录显式声明不支持；
/// None = 目录缺失该模型（或字段未同步无法判定）。调用方对 Some(false)/None
/// 在「请求确带图片」时 fail-closed 拒绝（对齐 Qoder 口径 qoder_route
/// entry_supports_images），无图请求不经过本判定、零影响
fn trae_model_supports_images(
    models: &[super::models_sync::ModelOption],
    model: &str,
) -> Option<bool> {
    let find = |name: &str| -> Option<bool> {
        let want = unified_catalog::canonical_id(name);
        models
            .iter()
            .find(|m| unified_catalog::canonical_id(&m.id) == want)
            .and_then(|m| m.supports_image)
    };
    // Claude Code [1m] 标记剥离兜底（与 anthropic_model_servable 同口径）：
    // 原名查表未命中时按基名再查一次
    find(model).or_else(|| strip_bracket_1m(model).and_then(find))
}

#[allow(clippy::too_many_arguments)]
fn stream_chat(state: Arc<ApiSharedState>, body_vec: Vec<u8>, model: String, stream: bool, start_ts: std::time::Instant, proto: Protocol, key_id: String, guard: InflightGuard, fallback: Vec<super::dispatch::PoolCandidate>) -> Response {
    // 审查修复（C）：Trae/cloud_agent 不支持图片的模型不再无条件上传图片——
    // 请求确带图片且模型目录未声明 supports_image=true（Some(false) 显式不支持 /
    // None 目录缺失该模型）时 fail-closed 400。无图请求零影响。
    // 审查修复（2026-12-24 D）：前置 body_may_contain_images 字节级预扫——无图
    // 热路径（MB 级 body）不再整包 JSON 解析；误报（prompt 含 "image" 一词）落
    // 入完整解析不影响正确性
    if super::trae_images::body_may_contain_images(&body_vec)
        && super::trae_images::body_has_images(&body_vec)
        && trae_model_supports_images(&super::models_sync::load_models(&state.data_dir), &model)
            != Some(true)
    {
        let msg = format!(
            "upstream 400 error: 模型 {model} 不支持图片输入或模型目录缺少该模型的多模态标记，请刷新模型目录后重试"
        );
        state.logger.log_request(
            "trae", "POST", proto.log_path(), &model, stream,
            400, "-", start_ts.elapsed().as_millis() as u64,
            &super::api_keys::key_name_for(&state.data_dir, &key_id), "", Some(&msg),
        );
        return match proto {
            Protocol::Anthropic => {
                anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &msg)
            }
            _ => openai_error(StatusCode::BAD_REQUEST, "invalid_request_error", &msg),
        };
    }
    let (tx, rx) = tokio::sync::mpsc::channel(64);

    // SSE keep-alive 15s（T2.7/F-34 §5.5 #7）：防中间层回收长流。
    // P1 修复：原 ticker 独占持有 sender 克隆，主任务发完 [DONE] 后流因
    // sender 未全部关闭而无法终结（普通 HTTP 客户端只能靠断连收尾）。
    // 改用 tokio::sync::watch：主任务结束（DoneSignal Drop）置 done=true，
    // ticker select! 收到退出信号即退出 → rx 关闭 → 流正常结束
    let (done_tx, mut done_rx) = tokio::sync::watch::channel(false);
    {
        let tx2 = tx.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
            tick.tick().await; // 首个 tick 立即返回，跳过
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

    // 批次 D-1 线程隔离：流任务迁入专用阻塞池，长流不再占用主 runtime 的
    // spawn_blocking 池（鉴权/短 IO 依赖它），防并发流耗尽池导致网关级联卡死。
    // Key 绑定 trae 的约束在闭包外解析（clone 进闭包，锁外取号）
    let (trae_allowed, trae_dedicated) = trae_pool_constraints(&state, &key_id);
    super::stream_runtime().spawn_blocking(move || {
        // inflight guard 随后台任务存续至流结束（§4.5：客户端断连/流终止由
        // 任务结束 Drop 兜底释放）；F-77 取号后绑定账号级计数
        let mut guard = guard;
        // 主任务结束（含 panic 展开）→ 通知 keep-alive ticker 退出（P1 修复3）
        let _done = DoneSignal(done_tx);
        // 请求日志附带的 API Key 展示名（匿名/未知 → 空串，日志显示 "-"）
        let key_name = super::api_keys::key_name_for(&state.data_dir, &key_id);
        let chat_id = match proto {
            Protocol::OpenAi => format!("chatcmpl-{}", now_ts()),
            Protocol::OpenAiText => format!("cmpl-{}", now_ts()),
            Protocol::Anthropic => format!("msg_{}", now_ts()),
            // Responses 仅走 WB 上游；solo 管线不会收到，兜底给 resp_ id
            Protocol::Responses => format!("resp_{}", now_ts()),
        };
        // 会话→账号粘性（per-pool 三参数批次，对齐 Buddy/Qoder）：显式
        // conversationId / 消息指纹命中且账号健康 → 首选粘住账号（上游 KV cache
        // 复用；busy 且有空闲候选时让位，F-77④ 同构）。子 Key 限定上游不含
        // 粘性账号时忽略粘性。issue #138 P0：改窄探测（from_slice），不再
        // 整包 Value DOM——原先 peek 存活整条流是大 body RSS 高水位主因
        let sticky_key = SessionKey::from_slice(&body_vec);
        // 空指纹（无 messages / 无 conversation_id）不可粘
        let sticky_usable = !sticky_key.cache_key().ends_with(':');
        let sticky0: Option<(String, bool)> = if sticky_usable {
            state
                .trae_sticky
                .resolve(&sticky_key, now_ts() as i64)
                .and_then(|b| {
                    if trae_allowed.as_ref().is_some_and(|a| !a.contains(&b.uid)) {
                        return None;
                    }
                    state
                        .pool
                        .pick_by_uid(&b.uid, false)
                        .map(|_| (b.uid, b.explicit))
                })
        } else {
            None
        };
        // 首选：粘性 > 调度策略；绑定回写用会话键占位 conv_id（Trae 上游无
        // 会话 id 复用语义，仅落库留档满足非空校验）
        let sticky_conv = sticky_key.cache_key();
        let mut first_pick: Option<super::pool::PickedAccount> = sticky0.as_ref().and_then(|(u, explicit)| {
            state
                .pool
                .pick_sticky_yield(u, trae_allowed.as_ref(), false, *explicit)
                .map(|(p, ev)| {
                    if let Some(ev) = ev {
                        state.logger.log_sched_event(&ev);
                    }
                    p
                })
        });
        let mut tried = HashSet::new();
        // 审查修复（L1）：最近绑定账号（绑定成功才更新）——外层断连终局归因复用，
        // 防换号重试期间断连落 "none" 致账单排查失据（对齐 wb_route）
        let mut last_bound_uid: Option<String> = None;
        // 401 自愈去重（issue #27 方案 B）：每账号每请求最多强制刷新一次（对齐 wb_route T2.6）
        let mut refreshed_401 = HashSet::new();
        // 空完成计数（issue #57 后续可观测）：轮换耗尽收尾时区分「渠道指纹拦截」与「账号池耗尽」
        let mut empty_hits: usize = 0;
        // 传输掐断计数：与空完成分开归因，耗尽时用于修正 "no healthy account" 文案
        let mut cut_hits: usize = 0;
        // 11128 诊断样本按请求去重（换号轮换重复命中不重复打样）
        let mut last_11128_sample: Option<String> = None;
        // 指纹清洗（issue #57）：请求级快照（对齐 wb_route）——11128 强制开启后
        // 跨账号保持，换号不再以未清洗状态重烧一次拦截；热更新开关下请求生效
        let mut sanitize = state.wb_sanitize.load(std::sync::atomic::Ordering::Relaxed);
        // 11128 显式指纹确认置位（issue #122 缺口3 审查补口）：强制清洗 rebuild 后
        // 同号重试直接消费 rebuild 结果（内层循环不重算 converted），但换号到下一
        // 账号 / 触发对冲竞速时循环顶会以 empty_hits>0 || fp_block_recent 重算激进
        // 位——纯 11128 首拦两条件均假，激进意图被丢弃且主/对冲清洗强度不一致。
        // 此处置位后循环顶与对冲重建统一沿用全力清洗
        let mut force_aggressive = false;
        let templates = super::wb_route::load_templates(&super::wb_route::WbView::wb(state.clone()));
        // 工具别名表（issue #150）：sanitize 门控下请求侧正向改写 + 响应侧逆映射
        // 回改（客户端按名匹配 tool_calls，单向改名即废）；表热更新、保存即生效
        let tool_alias_rules =
            super::wb_route::load_tool_alias_rules(&super::wb_route::WbView::wb(state.clone()));
        let mut last_residual_note: Option<String> = None; // 残指纹自检按请求去重（issue #122 C3）
        // 多候选改写种子基底（issue #122 方案 C1）：会话键 + 请求时间戳绑定请求，
        // tried.len() 随换号轮换递增——跨重试候选必变
        let seed_base = format!("{}#{}", sticky_conv, now_ts());

        // 工具别名正向改写时机前移（issue #150 隐匿语义缺口，审查修复 2026-12-24 M）：
        // 原实现在轮换循环内对 prepare 产出的 agent-v3 体执行（仅工具声明字段），
        // 历史轮 assistant tool_calls 已被 prepare 扁平化为「Assistant 调用工具
        // {原名}」文本——客户端原名在会话历史 prompt 中泄漏且与声明侧别名不一致。
        // 现对原始 OpenAI 请求体（Anthropic 协议已在入口先行转换）执行一次正向
        // 改写：tools 声明 + tool_choice 回指 + 历史轮 tool_calls[].function.name
        // 一次改齐（引擎见 wb_payload::apply_tool_alias_forward_value 文档）；
        // 主请求 / 11128 重建 / 对冲重建（race_trae_first_byte）全部消费改写后
        // body 做 prepare（sanitize/fingerprint 清洗仍发生在 prepare 内不冲突；
        // sanitize_dedupe_tool_names 仍作用于 prepare 后 converted 体）；
        // 响应侧逆映射消费点（stream_convert_lines 等的 tool_alias）不变。
        // 零命中回落原体（apply 内部 None 早退不改写）；sticky 键/11128 指纹样本
        // 仍取原始 body_vec（改写仅涉工具名，会话粘性键跨规则表开关保持稳定）
        let (upstream_body, mut tool_alias): (
            std::borrow::Cow<'_, [u8]>,
            Option<std::collections::HashMap<String, String>>,
        ) = if tool_alias_rules.is_empty() {
            (std::borrow::Cow::Borrowed(&body_vec), None)
        } else {
            let mut aliased = body_vec.clone();
            let reverse =
                super::wb_payload::apply_tool_alias_forward(&mut aliased, &tool_alias_rules);
            if reverse.is_some() {
                (std::borrow::Cow::Owned(aliased), reverse)
            } else {
                (std::borrow::Cow::Borrowed(&body_vec), None)
            }
        };

        // issue #327：Trae 池级策略拒绝（403 access_rejected [U002]）标志——
        // 命中时不冷却账号、不换号轮烧，保存 (status, resp_body, uid) 跳出取号循环，
        // 优先尝试跨池移交，无目标/移交失败时再按原 Fatal 透传收尾
        let mut pool_level_reject: Option<(u16, String, String)> = None;

        'rotate: for _ in 0..MAX_ROTATE {
            // 客户端断连检测：通道关闭即终止轮换/重试，不再占用账号并发槽。
            // 审查 M5：断连也是请求终局，补记一行失败用量（未取号 → "none"，
            // 与下方轮换耗尽收尾同口径），防用量页 requests 缺口
            if tx.is_closed() {
                // 审查修复（L1）：归因复用最近绑定账号（从未绑定才落 "none"）
                let uid = last_bound_uid.as_deref().unwrap_or("none");
                state.record_usage(
                    false, &model, uid, &key_id, false, true,
                    start_ts.elapsed().as_millis() as u64, 0, 0,
                );
                return;
            }
            // 取号：粘性命中优先（每请求仅首轮），否则按 Key 约束 + 调度策略；
            // 换号重试后仅走策略
            let mut picked = match first_pick.take() {
                Some(p) => p,
                None => match state
                    .pool
                    .pick_excluding_constrained(&tried, trae_allowed.as_ref(), trae_dedicated.as_deref())
                {
                    Some(p) => p,
                    None => break,
                },
            };
            tried.insert(picked.uid.clone());
            // F-77 账号级在途计数：取号即绑定（换号时 bind_account 自动解绑旧账号）。
            // 审查 P1-4 TOCTOU 收紧：普通候选 CAS 复核「在途 < 并发上限」，已满则
            // 不发起请求换下一候选（不计错误不冷却）；over_limit 候选（专一/粘性
            // 锁定、busy_fallback 降级）保留原无条件绑定语义
            let bound = if picked.over_limit {
                guard = guard.bind_account(state.pool.inflight_handle(&picked.uid));
                true
            } else {
                guard.bind_account_cas(
                    state.pool.inflight_handle(&picked.uid),
                    state.pool.concurrency_limit(),
                )
            };
            if !bound {
                continue;
            }
            // 审查修复（L1）：绑定成功才更新「最近绑定账号」（CAS 拒绝的候选不算）
            last_bound_uid = Some(picked.uid.clone());
            *safe_lock(&state.active_uid) = Some(picked.uid.clone());

            // 多候选改写种子（issue #122 方案 C1）：tried.len() 随换号轮换递增；
            // 空完成后（empty_hits>0）、池级指纹拦截 TTL 内（issue #122 缺口2）
            // 或 11128 强制清洗置位（force_aggressive）时追加激进清洗（方案 C2）
            let seed = super::wb_payload::variant_seed(&seed_base, tried.len() as u64);
            // cloud_agent 图片（PR #302 移植）：image_id 为账号维度资源——选定账号
            // 后上传，换号重试按新账号重新上传（(uid,url) 缓存 1h；失败降级
            // [image] 文本占位，不阻断请求）
            // 四审修复（2026-12-24，M3）：prescan 无 "image" 子串的请求跳过整包
            // JSON 解析与账号上传（热路径 99% 请求为纯文本，直接零开销）
            let image_ids = if super::trae_images::body_may_contain_images(&upstream_body) {
                super::trae_images::prepare_images_for_account(
                    &upstream_body, &state.data_dir, &picked.jwt, &picked.uid, &picked.device_id, &picked.machine_id,
                )
            } else {
                HashMap::new()
            };
            let mut converted = super::payload::prepare_llm_chat_body_with_images(
                &upstream_body, &state.default_model, &picked.uid, &picked.device_id, &picked.machine_id,
                // 模型目录（config_cache 缓存，热路径）：function 查表优先
                &super::models_sync::load_models(&state.data_dir),
                &image_ids, sanitize, &templates,
                seed, empty_hits > 0 || super::wb_payload::fp_block_recent("trae") || force_aggressive,
            );
            // 工具名安全净化+去重（PR #303 移植）：防非法字符/重复工具定义直达
            // 上游；逆映射级联到客户端原名（净化前名可能已是别名改写名）。
            // 别名正向改写已前移到轮换循环外（见循环顶注记），此处仅级联净化逆映射
            if let Some(m) = super::payload::sanitize_dedupe_tool_names(&mut converted) {
                super::payload::merge_tool_reverse_into_alias(&mut tool_alias, m);
            }
            // 残指纹自检（issue #122 方案 C3）：改写后首条 system 仍命中已知特征词
            // → debug 日志（按请求去重），提示模板表需经 UI「指纹清洗」tab 热更新
            if sanitize {
                if let Some(note) = super::wb_payload::residual_fingerprint_note(&converted) {
                    if last_residual_note.as_deref() != Some(note.as_str()) {
                        last_residual_note = Some(note.clone());
                        state.logger.log_debug_line(format!(
                            "[DEBUG] 残指纹自检命中: {note} pool=trae uid={}",
                            picked.uid
                        ));
                    }
                }
            }

            // 分级重试（T2.2/F-33，与 wb_route 同一张表）：same_attempt 为同账号
            // 重试计数，换号后随新账号归零；总轮换上限仍受 MAX_ROTATE 约束
            let mut same_attempt: u32 = 0;
            loop {
                // 客户端断连检测：重试等待/长路径期间离开则终止（同账号 guard 随 Drop 释放）
                if tx.is_closed() {
                    return;
                }
                // TTFB 计时（请求发起 → 上游首行到达，与 wb_route 同语义）：
                // AtomicU64 0 哨兵 = 尚未读到首行（首字超时等失败路径不产出 ttfb）
                let ttfb_start = std::time::Instant::now();
                let ttfb_us = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                match make_upstream_request(&picked.jwt, &picked.uid, &picked.device_id, &picked.machine_id, &state.data_dir, &converted) {
                    Ok((reader, primary_hdr)) => {
                        // 首字超时 10s（T2.7/F-34）+ F-76③ 慢请求竞速对冲（Trae 池，
                        // wb_route/qoder_route 同构）：首字节超阈值且有其他健康账号时
                        // 向第二账号发对冲请求，先出首字者胜；阈值 0 = 纯首字超时（原语义）。
                        // 双败/首字超时 → 冷却换号；首字节到达后正常流速不受限
                        let mut win = match race_trae_first_byte(
                            &state, &picked.uid, reader, primary_hdr, &tried, trae_allowed.as_ref(),
                            trae_dedicated.as_deref(), &upstream_body, sanitize, &templates,
                            // 对冲重建沿用主请求的激进口径与种子（issue #122 C1/C2；
                            // 11128 强制清洗后 force_aggressive 贯穿，主/对冲同强度）
                            seed, empty_hits > 0 || super::wb_payload::fp_block_recent("trae") || force_aggressive,
                        ) {
                            Ok(w) => w,
                            Err(()) => {
                                state.pool.note_error(&picked.uid, ErrKind::Server);
                                *safe_lock(&state.last_error) =
                                    Some(format!("uid={} first-byte timeout(10s)", picked.uid));
                                // 每请求终态单行（审查问题6）：首字超时 → 换号是中间态，
                                // 不落账（对齐 wb 流式路径），由终局分支统一落行
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    504, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                    &key_name, &state.pool.name_of(&picked.uid),
                                    Some("first byte timeout"),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, None, 504, Some("first byte timeout"));
                                }
                                break; // 换号
                            }
                        };
                        // 对冲计数落定 + guard 重绑（接管时生效账号 = 对冲账号）；
                        // 后续记账/日志/粘性绑定均以生效账号 win_uid 为准
                        guard = settle_trae_hedge(&state, &mut win, guard, &picked.uid);
                        let TraeRaceWin { lines: win_lines, uid: win_uid, upstream_hdr, .. } = win;
                        // issue #251：metadata session_id 行级嗅探旁路——不改 sse
                        // 解析管线，共享句柄在转换完成后取值供回查触发判据使用
                        let (sniffed_lines, session_sniff) =
                            super::trae_reconcile::SniffingLines::new(win_lines);
                        // 首行打点包装：首次成功读到上游行即记录 ttfb（0 哨兵防重复
                        // 覆盖；叠加首字超时包装，语义为「请求发起 → 首行到达」）
                        let lines = {
                            let ttfb_flag = ttfb_us.clone();
                            sniffed_lines.map(move |l| {
                                let _ = ttfb_flag.compare_exchange(
                                    0,
                                    ttfb_start.elapsed().as_micros() as u64,
                                    std::sync::atomic::Ordering::Relaxed,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                l
                            })
                        };
                        // ttfb 包装产物为普通迭代器 → 桥接回可中断行源
                        // （转发线程复用；转换循环的停滞期断连轮询语义不变）
                        let lines = super::wb_upstream::InterruptibleLines::from_iterator(
                            Box::new(lines) as Box<dyn Iterator<Item = String> + Send>,
                        );
                        // 连接成功 → 开始流式转换，mid-stream error 只冷却不轮换
                        let (error_info, sent_any, up_usage) = match proto {
                            Protocol::OpenAi => {
                                let (e, s, u) =
                                    sse::stream_convert_lines(lines, tx.clone(), &chat_id, tool_alias.as_ref());
                                (e, s, u)
                            }
                            Protocol::OpenAiText => {
                                let (e, s, u) =
                                    sse::stream_convert_text_lines(lines, tx.clone(), &chat_id, &model);
                                (e, s, u)
                            }
                            Protocol::Anthropic => {
                                let (e, s, u) =
                                    sse::stream_convert_anthropic_lines(lines, tx.clone(), &chat_id, &model, tool_alias.as_ref());
                                (e, s, u)
                            }
                            // Responses 仅走 WB 上游；solo 管线兜底按 OpenAI 透传
                            Protocol::Responses => {
                                let (e, s, u) = sse::stream_convert_lines(lines, tx.clone(), &chat_id, tool_alias.as_ref());
                                (e, s, u)
                            }
                        };
                        let duration_ms = start_ts.elapsed().as_millis() as u64;
                        // TTFB：首行到达耗时（未读到首行 → None，不输出该字段）
                        let ttfb_ms = {
                            let us = ttfb_us.load(std::sync::atomic::Ordering::Relaxed);
                            if us == 0 { None } else { Some(us / 1000) }
                        };
                        // 用量记账（流式结束即落盘；F-76① TTFT 入账；对冲接管记生效账号）。
                        // 每请求终态单行（审查问题6）：换号重试为中间态不落账，避免
                        // requests 虚高——判定与下方换号分支同口径（空完成未流出 /
                        // 账号级错误未流出）；终态（成功 / 就地收尾 / 错误透传）恰落一行
                        let rotating = match &error_info {
                            None => false,
                            Some((code, msg)) => {
                                (super::is_empty_completion(*code, msg) && !sent_any)
                                    || (!sent_any
                                        && classify_solo_error(*code, msg) != ErrKind::None)
                            }
                        };
                        if !rotating {
                            let (pt, ct) = up_usage.as_ref().map(extract_tokens).unwrap_or((0, 0));
                            // M4 审查修复：缓存读 tokens 旁路入账（宽口径别名提取；
                            // 上游未下发得 0 不入账，与 credits「不得伪造」口径一致）
                            let sse_cached =
                                up_usage.as_ref().map(super::wb_sse::cached_tokens_of).unwrap_or(0);
                            state.record_usage_cached(
                                super::usage::UsageBucket::Trae,
                                sse_cached,
                            );
                            // issue #251 请求级缓存回查（判据 1 三条同判：本轮成功 +
                            // prompt_tokens > 0 + SSE 未给出非零命中 + 有 session_id）：
                            // 异步旁路调 get_session_usage 按 session 差值对账，
                            // 结果入 reconciled_cached_tokens 独立维度（不阻塞主链路）
                            if error_info.is_none() && pt > 0 && sse_cached == 0 {
                                if let Some(sid) =
                                    super::trae_reconcile::take_session_id(&session_sniff)
                                {
                                    super::trae_reconcile::spawn_reconcile(
                                        state.clone(),
                                        win_uid.clone(),
                                        sid,
                                        pt,
                                    );
                                }
                            }
                            state.record_usage_ttfb(
                                false, &model, &win_uid, &key_id, error_info.is_none(), true,
                                duration_ms, pt, ct, ttfb_ms,
                            );
                        }
                        if let Some((code, msg)) = error_info {
                            if super::is_empty_completion(code, &msg) {
                                // sent_any 护栏（对齐 qoder_route）：内容已流出时换号重发
                                // 会向同一 SSE 流拼接第二份完整响应 → 就地收尾不再重试
                                if sent_any {
                                    state.logger.log_request_ttfb(
                                        "trae", "POST", proto.log_path(), &model, stream,
                                        200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                        &state.pool.name_of(&win_uid),
                                        Some(&format!(
                                            "空完成（内容已流出）→ 就地收尾 [upstream: {}]",
                                            upstream_hdr
                                        )),
                                    );
                                    return;
                                }
                                // 空完成（影子风控/上游异常，issue #57）：不冷却、不透传，
                                // 换号重试（收尾帧未发，重试流可在同一连接续传）
                                empty_hits += 1;
                                state.logger.log_request_ttfb(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                    &state.pool.name_of(&win_uid),
                                    Some(&format!(
                                        "空完成 → 换号重试{} [upstream: {}]",
                                        super::wb_payload::template_hit_note(),
                                        upstream_hdr
                                    )),
                                );
                                break; // 退出重试循环 → 换号
                            }
                            // 传输层掐断哨兵（issue #158 报错A，P2-1）：上游 h2
                            // RST_STREAM/连接重置掐断长流——与账号质量无关：不冷却、
                            // 不解绑粘性、不计空完成指纹。须在 classify_solo_error
                            // 之前预检（哨兵码经分类器会落 Server 误冷却）。按
                            // sent_any 分流：
                            // - 有内容被掐：sse 层已补收尾帧，客户端正常收完——
                            //   就地收尾落账（success=false，诚实记账），结构化
                            //   日志让「~5min 长流被掐」从不可见变可见
                            // - 零内容被掐：错误帧未下发，换号重试（不落账，
                            //   中间态与空完成换号同口径）
                            if super::is_transport_cut(code, &msg) {
                                cut_hits += 1;
                                if sent_any {
                                    state.logger.log_request_ttfb(
                                        "trae", "POST", proto.log_path(), &model, stream,
                                        200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                        &state.pool.name_of(&win_uid),
                                        Some(&format!(
                                            "长流被上游掐断（{}）→ 就地收尾 [upstream: {}]",
                                            safe_slice(&msg, 160),
                                            upstream_hdr
                                        )),
                                    );
                                    if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                        state.logger.log_debug(&win_uid, &converted, None, 200, Some(&msg));
                                    }
                                    return;
                                }
                                state.logger.log_request_ttfb(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                    &state.pool.name_of(&win_uid),
                                    Some(&format!(
                                        "传输层掐断（未流出）→ 换号重试 [upstream: {}]",
                                        upstream_hdr
                                    )),
                                );
                                break; // 退出重试循环 → 换号
                            }
                            let kind = classify_solo_error(code, &msg);
                            let is_ctx_len = super::is_context_length_error(code, &msg);
                            if kind != ErrKind::None {
                                state.pool.note_error(&win_uid, kind);
                                *safe_lock(&state.last_error) =
                                    Some(format!("uid={} code={} msg={}", win_uid, code, msg));
                                // issue #67（移植 main@36d628f）：硬冷却/禁用类错误解绑该账号粘性
                                if kind.unbinds_sticky() {
                                    state.trae_sticky.unbind_uid(&win_uid);
                                }
                            } else if is_ctx_len {
                                // T6a：上下文超限不冷却不换号，但保留 last_error 便于 /status 诊断
                                *safe_lock(&state.last_error) = Some(format!(
                                    "uid={} code={} msg={}",
                                    win_uid,
                                    code,
                                    safe_slice(&msg, 300)
                                ));
                            }
                            // issue #67：流未开始（零内容流出）的账号级错误 → 换号重试
                            // （对齐空完成分支：错误帧未下发，重试流可在同一连接续传；
                            // ErrKind::None 属请求级错误，换号无意义，照旧延迟透传）
                            if !sent_any && kind != ErrKind::None {
                                state.logger.log_request_ttfb(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                    &state.pool.name_of(&win_uid),
                                    Some(&format!("{} → 换号重试", msg)),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&win_uid, &converted, None, 200, Some(&msg));
                                }
                                break; // 退出重试循环 → 换号
                            }
                            if !sent_any {
                                // 流未开始：错误延迟下发（sse 层未透传，由这里统一发）；
                                // T6a：上下文超限（4026 等）下发结构化 context_length_exceeded
                                if is_ctx_len {
                                    let err_msg = format!(
                                        "upstream code={} msg={}",
                                        code,
                                        safe_slice(&msg, 300)
                                    );
                                    send_stream_error_typed(
                                        &tx,
                                        proto,
                                        &model,
                                        "invalid_request_error",
                                        json!("context_length_exceeded"),
                                        &err_msg,
                                    );
                                } else {
                                    send_stream_error(&tx, proto, code, &msg);
                                }
                            }
                            state.logger.log_request_ttfb(
                                "trae", "POST", proto.log_path(), &model, stream,
                                200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                &state.pool.name_of(&win_uid), Some(&msg),
                            );
                            if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                state.logger.log_debug(&win_uid, &converted, None, 200, Some(&msg));
                            }
                        } else {
                            state.pool.note_success(&win_uid);
                            // 绑定会话→账号粘性（仅 clean success；save 1s 节流；
                            // 对冲接管时绑定生效账号，会话后续粘住实际服务者）
                            if sticky_usable {
                                state.trae_sticky.bind(&sticky_key, &win_uid, &sticky_conv, now_ts() as i64);
                                state.trae_sticky.save(&state.data_dir);
                            }
                            state.logger.log_request_ttfb(
                                "trae", "POST", proto.log_path(), &model, stream,
                                200, &win_uid, duration_ms, ttfb_ms, &key_name,
                                &state.pool.name_of(&win_uid), None,
                            );
                            if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                state.logger.log_debug(&win_uid, &converted, None, 200, None);
                            }
                        }
                        return; // 流式结束后直接返回
                    }
                    Err((status, resp_body, retry_after)) => {
                        // 11128 渠道风控（issue #57）：按请求指纹拦截、与账号/模型无关，
                        // 换号无意义。清洗未启用时强制清洗后同号重试一次；已清洗仍命中
                        // → 走下方 retry_plan 原样 Fatal（需更新 wb_template_map.json）
                        if status == 400 && super::retry::is_illegal_channel_error(&resp_body) {
                            if !sanitize {
                                sanitize = true;
                                // 激进口径贯穿（issue #122 缺口3）：置位后换号/对冲重建
                                // 仍全力清洗，不被循环顶重算丢弃
                                force_aggressive = true;
                                state.logger.log_sched_event(&format!(
                                    "11128 强制清洗重试{}", super::wb_payload::template_hit_note()
                                ));
                                // aggressive=true（issue #122 缺口3）：11128 是显式
                                // 指纹确认，强制清洗即全力清洗（激进规则一并生效）
                                // 同号重试：image_ids 沿用主请求（同账号缓存命中）；
                                // rebuild 消费改写后 body（别名正向改写已前移到
                                // 轮换循环外，无需重放别名）
                                converted = super::payload::prepare_llm_chat_body_with_images(
                                    &upstream_body, &state.default_model, &picked.uid, &picked.device_id, &picked.machine_id,
                                    &super::models_sync::load_models(&state.data_dir),
                                    &image_ids, true, &templates,
                                    seed, true,
                                );
                                // 净化+去重同步重放（PR #303 移植）：逆映射级联同主路径
                                if let Some(m) =
                                    super::payload::sanitize_dedupe_tool_names(&mut converted)
                                {
                                    super::payload::merge_tool_reverse_into_alias(&mut tool_alias, m);
                                }
                                std::thread::sleep(std::time::Duration::from_millis(200));
                                // 断连检测：重试等待期间客户端离开则终止（审查 M5：补记失败终态用量）
                                if tx.is_closed() {
                                    state.record_usage(
                                        false, &model, &picked.uid, &key_id, false, stream,
                                        start_ts.elapsed().as_millis() as u64, 0, 0,
                                    );
                                    return;
                                }
                                continue;
                            }
                            // 清洗已启用仍命中（issue #99 诊断闭环）：落原始指纹样本
                            // + 按请求去重（换号轮换重复命中样本恒定）；Fatal 透传前
                            // 附排查指引（仅日志，客户端响应体不变）
                            let sample = super::wb_payload::fingerprint_sample(&body_vec);
                            if last_11128_sample.as_deref() != Some(sample.as_str()) {
                                last_11128_sample = Some(sample.clone());
                                let note = super::wb_payload::template_hit_note();
                                state.logger.log_sched_event(&format!(
                                    "11128 指纹样本: {}{}",
                                    sample, note
                                ));
                                // issue #125 增强：同步入内存样本环形缓冲（UI「指纹清洗」tab 一键生成规则）
                                super::wb_payload::record_fingerprint_sample(
                                    "11128",
                                    "trae",
                                    &sample,
                                    &note,
                                );
                                state.logger.log_sched_event(
                                    "11128 清洗已启用仍被拦截：模板需更新（UI「指纹清洗」tab 热更新 wb_template_map.json），指纹样本见上方日志",
                                );
                            }
                        }
                        // 分级重试策略表（T2.2/F-33 v1.2，与 wb_route 保持一致）；
                        // issue #277 / #327 U002 前置判别：403 + access_rejected 属上游
                        // 端点策略级拒绝（与账号质量无关）——不冷却、不换号，跳出取号循环
                        // 优先尝试跨池移交（建流前 HTTP 403 尚未向 tx 发送任何上游数据帧，
                        // 移交安全），不进共享 retry_plan（池专属短语不进共享判定路径，
                        // 2026-12-24 C 同款纪律）；其余 403 换号口径不变
                        if is_trae_pool_level_reject(status, &resp_body) {
                            // 审查修复（2026-12-24 二轮 M2）：补写 last_error 供 /status 诊断
                            *safe_lock(&state.last_error) = Some(format!(
                                "uid={} status={} body={}",
                                picked.uid,
                                status,
                                safe_slice(&resp_body, 200)
                            ));
                            if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                let dbg_msg = format!(
                                    "upstream {} error: {}",
                                    status,
                                    safe_slice(&resp_body, 300)
                                );
                                state.logger.log_debug(
                                    &picked.uid,
                                    &converted,
                                    Some(resp_body.as_bytes()),
                                    status,
                                    Some(&dbg_msg),
                                );
                            }
                            pool_level_reject = Some((status, resp_body, picked.uid.clone()));
                            break 'rotate;
                        }
                        let action = retry_plan(status, &resp_body, same_attempt, retry_after);
                        match action {
                            RetryAction::RetrySame { delay_ms } => {
                                // 同账号重试：不 note_error 不冷却
                                same_attempt += 1;
                                std::thread::sleep(std::time::Duration::from_millis(delay_ms.min(60_000)));
                                // 断连检测：重试等待期间客户端离开则终止（审查 M5：补记失败终态用量）
                                if tx.is_closed() {
                                    state.record_usage(
                                        false, &model, &picked.uid, &key_id, false, stream,
                                        start_ts.elapsed().as_millis() as u64, 0, 0,
                                    );
                                    return;
                                }
                                continue;
                            }
                            RetryAction::SwitchKey => {
                                // Trae 401 自愈（issue #27 方案 B，对齐 wb_route T2.6）：
                                // 强制刷新一次凭证后同号重试（每请求每账号一次）；成功则
                                // 不冷却不换号。失败/无回调维持原「note_error + 换号」语义。
                                if status == 401
                                    && !refreshed_401.contains(&picked.uid)
                                    && state.trae_jwt_refresh.is_some()
                                {
                                    refreshed_401.insert(picked.uid.clone());
                                    let refresh = state.trae_jwt_refresh.as_ref().unwrap();
                                    match refresh(&picked.uid) {
                                        Ok(new_jwt) => {
                                            let clean = new_jwt
                                                .strip_prefix("Cloud-IDE-JWT ")
                                                .unwrap_or(&new_jwt)
                                                .trim()
                                                .to_string();
                                            state.pool.update_jwt(&picked.uid, &clean);
                                            picked.jwt = clean;
                                            same_attempt += 1;
                                            continue; // 同号重试（新 JWT）
                                        }
                                        Err(e) => {
                                            state.logger.log_request(
                                                "trae", "POST", proto.log_path(), &model, stream,
                                                status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                                &key_name, &state.pool.name_of(&picked.uid),
                                                Some(&format!("401 自愈刷新失败: {}", e)),
                                            );
                                        }
                                    }
                                }
                                // Trae 池专用分类（审查修复 2026-12-24 C）：前置
                                // agent-v3 请求级错误判定（key/模板/agent 形态问题
                                // 不冷却），再走通用 classify_error
                                let kind = classify_trae_error(status, &resp_body);
                                // issue #178：429 带上游 Retry-After（秒）时以其为账号解冻时刻；
                                // ErrKind::None 属请求级错误，不落池（对齐 solo 路径守卫）
                                if kind != ErrKind::None {
                                    state.pool.note_error_retry_after(&picked.uid, kind, retry_after);
                                }
                                // issue #67（移植 main@36d628f）：硬冷却/禁用类错误解绑该账号粘性
                                if kind.unbinds_sticky() {
                                    state.trae_sticky.unbind_uid(&picked.uid);
                                }
                                let preview = safe_slice(&resp_body, 200);
                                *safe_lock(&state.last_error) =
                                    Some(format!("uid={} status={} body={}", picked.uid, status, preview));
                                // 每请求终态单行（审查问题6）：SwitchKey → 换号是中间态，
                                // 不落账（对齐 wb 流式路径），由终局分支统一落行
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                    &key_name, &state.pool.name_of(&picked.uid),
                                    Some(&format!("upstream status={}", status)),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, Some(resp_body.as_bytes()), status, Some(&preview));
                                }
                                break; // 换号（same_attempt 随新账号归零）
                            }
                            RetryAction::Fatal => {
                                // 不冷却：请求本身问题（换号无意义），终止并透传上游错误体
                                let msg = format!("upstream {} error: {}", status, safe_slice(&resp_body, 300));
                                // 终态记账补齐（审查问题6，对齐 wb_route Fatal F3 口径）：
                                // Fatal 是请求终局，此前仅 log_request 导致用量统计页缺口
                                state.record_usage(
                                    false, &model, &picked.uid, &key_id, false, stream,
                                    start_ts.elapsed().as_millis() as u64, 0, 0,
                                );
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                    &key_name, &state.pool.name_of(&picked.uid),
                                    Some(&msg),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, Some(resp_body.as_bytes()), status, Some(&msg));
                                }
                                if status == 400 && super::is_context_length_body(&resp_body) {
                                    send_stream_error_typed(
                                        &tx,
                                        proto,
                                        &model,
                                        "invalid_request_error",
                                        json!("context_length_exceeded"),
                                        &msg,
                                    );
                                } else {
                                    send_stream_error(&tx, proto, status as i64, &msg);
                                }
                                return;
                            }
                        }
                    }
                }
            }
        }

        // issue #327：Trae 池级拒绝（U002）收尾——与普通池耗尽 503 隔离，避免先记 503
        // 日志/诊断或重复下发错误帧。
        // 安全前提：流式 U002 为建流前 HTTP 403，此时尚未向 tx 发送任何上游数据帧，
        // 优先尝试跨池移交；移交成功由接收池接管流与终态记账（本池不落 record_usage，
        // 杜绝双记账）；无目标或移交失败再按原 Fatal 403 透传收尾（不冷却账号）
        if let Some((status, resp_body, reject_uid)) = pool_level_reject {
            let duration_ms = start_ts.elapsed().as_millis() as u64;
            let msg = format!("upstream {} error: {}", status, safe_slice(&resp_body, 300));
            let can_transfer =
                should_transfer_trae_pool_reject(status, &resp_body, &fallback) && !tx.is_closed();
            let log_msg = if can_transfer {
                format!("{msg}（Trae 池级拒绝，准备跨池移交）")
            } else {
                msg.clone()
            };
            // 请求行先于移交落盘（M-2 口径：移交成功同样留一条本池 403 尝试记录）；
            // 终态 usage 后置到移交失败之后（A-1 口径：避免与接收池双记账）
            state.logger.log_request(
                "trae", "POST", proto.log_path(), &model, stream,
                status, &reject_uid, duration_ms,
                &key_name, &state.pool.name_of(&reject_uid),
                Some(&log_msg),
            );
            if can_transfer {
                let ok = super::cross_pool::continue_stream_on_next_pool(
                    &state, "trae", &fallback, &body_vec, proto, &key_id, &chat_id,
                    &tx, guard, &std::collections::HashSet::new(), start_ts,
                );
                if ok {
                    return;
                }
            }
            state.record_usage(
                false, &model, &reject_uid, &key_id, false, stream,
                duration_ms, 0, 0,
            );
            send_stream_error(&tx, proto, status as i64, &msg);
            return;
        }

        // 所有账号不可用（空完成/传输掐断主导 → 明示对应归因，否则维持原文案）
        let duration_ms = start_ts.elapsed().as_millis() as u64;
        let (healthy_total, _) = state.pool.selectable_stats_in(None, false);
        let (hard_credit_cnt, _) = state.pool.hard_credit_stats();
        let (exhaust_msg, exhaust_tag) = exhaust_message_with_transport_cut(
            "trae", empty_hits, tried.len(), healthy_total, hard_credit_cnt, cut_hits,
        );
        // 池级指纹拦截短记忆（issue #122 缺口2）：空完成主导（指纹拦截）才标记，
        // TTL 内同池新请求直接激进起步，不再从零试探烧账号
        super::wb_payload::mark_channel_fp_block("trae", exhaust_tag == "CHANNEL_FINGERPRINT_BLOCK");
        // 503 请求行前移到移交块之前（M-2 口径与 wb/qoder 三池同构：移交成功同样
        // 留行 = 本池尝试记录）
        state.logger.log_request(
            "trae", "POST", proto.log_path(), &model, stream,
            503, "none", duration_ms, &key_name, "",
            Some(&exhaust_msg),
        );
        // F-81 跨池移交（Trae 目标第一期不支持，见 cross_pool 注释）。
        // 审查 A-1：usage 行后置到移交失败之后——移交成功由接收池落终态用量
        //（含真实账号），本池不再补 "none" 行，避免同一请求两条用量行（双记账）
        if !fallback.is_empty() && !tx.is_closed() {
            let ok = super::cross_pool::continue_stream_on_next_pool(&state, "trae", &fallback, &body_vec, proto, &key_id, &chat_id, &tx, guard, &std::collections::HashSet::new(), start_ts);
            if ok { return; }
        }
        state.record_usage(false, &model, "none", &key_id, false, true, duration_ms, 0, 0);
        let diag = state.pool.diagnose();
        let diag_summary: Vec<String> = diag
            .iter()
            .map(|d| {
                let credits_str = d.credits.map(|c| format!("{:.0}", c)).unwrap_or_else(|| "N/A".to_string());
                let cd_str = if d.until > 0 { format!(",cd={}s", d.until.saturating_sub(now_ts() as i64)) } else { String::new() };
                let exp_str = d.credits_expire_at.filter(|&e| e > 0).map(|e| format!(",exp={}", e)).unwrap_or_default();
                let dis_str = if d.disabled { ",DIS" } else { "" };
                format!("{}({}:{},cr={}{}{}{})", d.name, d.uid.get(..8).unwrap_or(&d.uid), d.reason, credits_str, cd_str, exp_str, dis_str)
            })
            .collect();
        // 写入 app.log 供排查
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let local_ts = now + 8 * 3600;
            let h = (local_ts % 86400) / 3600;
            let m = (local_ts % 3600) / 60;
            let s = local_ts % 60;
            // issue #99 ① + #125 增强：影子风控收尾采样入内存环形缓冲（kind=empty），
            // 并返回日志注记供反查漏网触发句
            let sample_note = super::wb_payload::empty_sample_note(&exhaust_tag, "trae", &body_vec);
            let diag_line = format!(
                "{exhaust_tag} [{:02}:{:02}:{:02}] tried={} empty_hits={} cut_hits={} pool=trae reasons=[{}]{}",
                h, m, s, tried.len(), empty_hits, cut_hits, diag_summary.join(", "), sample_note,
            );
            state.logger.log_debug_line(format!("[DEBUG] {diag_line}"));
        }
        // 审查修复（批次 2 复审）：统一走 send_stream_error_full——此前此处仍为
        // 内联三臂旧形态（Responses 6 字段裸骨架缺 SDK 必读字段、Anthropic 臂
        // 无合成收口），与 wb/qoder 耗尽出口不一致。code 保持字符串
        // no_healthy_account 客户端兼容（main 审查 #7 口径，OpenAI 臂原值透传）
        send_stream_error_full(&tx, proto, &model, json!("no_healthy_account"), &exhaust_msg);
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

// ==================== Non-streaming ====================

/// 非流式 JSON 聚合入口（Trae 池）：支持 U002 池级拒绝时经 `fallback` 移交至
/// WB 族同步 JSON 内核（`wb_route::wb_aggregate_core`），避免短路直接报错
#[allow(clippy::too_many_arguments)]
async fn aggregate_chat(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    stream: bool,
    start_ts: std::time::Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
    fallback: Vec<super::dispatch::PoolCandidate>,
) -> Response {
    // 保留轻量句柄供非流式 U002 跨池移交分支使用
    let state_handoff = state.clone();
    let key_id_handoff = key_id.clone();
    // P2 修复：聚合含分级重试（RetrySame 退避 std::thread::sleep 最长 60s×N），
    // 长阻塞占主池会饿死鉴权等短任务，迁入 stream_runtime 专用阻塞池
    let result = run_trae_aggregate_inner(
        state, body_vec, model, stream, start_ts, proto, key_id, guard, fallback,
        TraeAggregateSink::Json,
    )
    .await;

    match result {
        Ok(resp) => Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(resp.to_string()))
            .unwrap_or_else(|_| {
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("internal server error"))
                    .unwrap()
            }),
        Err(AggregateFail::NoHealthy(msg)) => match proto {
            Protocol::OpenAi | Protocol::OpenAiText | Protocol::Responses => {
                openai_error(StatusCode::SERVICE_UNAVAILABLE, "no_healthy_account", &msg)
            }
            Protocol::Anthropic => anthropic_error(StatusCode::SERVICE_UNAVAILABLE, "api_error", &msg),
        },
        // 仅 Sse 出口会产出 Transferred；Json 出口不可达，对齐完备性兜底为 503
        Err(AggregateFail::Transferred) => match proto {
            Protocol::OpenAi | Protocol::OpenAiText | Protocol::Responses => {
                openai_error(StatusCode::SERVICE_UNAVAILABLE, "no_healthy_account", "cross-pool transfer state leak")
            }
            Protocol::Anthropic => anthropic_error(StatusCode::SERVICE_UNAVAILABLE, "api_error", "cross-pool transfer state leak"),
        },
        Err(AggregateFail::PoolReject {
            status,
            msg,
            body_vec,
            fallback,
            guard,
        }) => {
            // 安全前提（issue #327）：非流式 JSON 在返回 Response 前尚未向客户端发送任何
            // 响应体，可安全移交至候选链中首个支持同步 JSON 内核（wb_aggregate_core）的
            // WB 族池（Buddy / BuddyAi；Qoder / CodeArts 无现成同步 JSON 内核，跳过）。
            // guard 经 PoolReject 原样 move 进 wb_aggregate_core（不 clone、无 unsafe；
            // wb 取号时 bind_account 自动解绑 Trae 旧账号计数并绑定 WB 新账号计数，
            // 失败时 Drop 兜底释放）。Trae 侧未调用 record_usage，终态记账统一由
            // wb_aggregate_core 落一次（杜绝双记账）
            if let Some((cand, _rest)) = pick_json_handoff_wb_candidate(&fallback) {
                let buddy_ai = cand.pool == TargetPool::BuddyAi;
                let wb_model = cand.model.clone();
                let target_pool = cand.pool.as_str();
                state_handoff.logger.log_sched_event(&format!(
                    "cross_pool_retry: from=trae to={} model={}（U002 非流式跨池移交）",
                    target_pool, wb_model,
                ));
                let wb_body = super::cross_pool::prepare_wb_body(&state_handoff, cand, &body_vec);
                let wb_model_core = wb_model.clone();
                let wb_res = super::stream_runtime()
                    .spawn_blocking(move || {
                        wb_route::wb_aggregate_core(
                            state_handoff,
                            buddy_ai,
                            wb_body,
                            wb_model_core,
                            stream,
                            start_ts,
                            key_id_handoff,
                            guard,
                            std::collections::HashSet::new(),
                            // wb_aggregate_core 仅在 Sse 出口消费 fallback，Json 出口恒传空链
                            Vec::new(),
                            wb_route::AggregateSink::Json,
                        )
                    })
                    .await;
                return match wb_res {
                    Ok(Ok(wb_route::AggregateOutcome::Completion(resp))) => {
                        // 按客户端协议投影 JSON 响应（对齐 wb_aggregate_chat 投影口径）
                        let body = match proto {
                            Protocol::Anthropic => super::wb_sse::completion_to_anthropic(
                                &resp,
                                &format!("msg_{}", now_ts()),
                                &wb_model,
                                None,
                            ),
                            Protocol::OpenAiText => {
                                super::wb_sse::completion_to_text(&resp, &wb_model)
                            }
                            Protocol::Responses => super::wb_responses::completion_to_responses(
                                &resp,
                                &format!("resp_{}", now_ts()),
                                &wb_model,
                                &std::collections::HashSet::new(),
                            ),
                            Protocol::OpenAi => resp,
                        };
                        Response::builder()
                            .header("content-type", "application/json")
                            .body(Body::from(body.to_string()))
                            .unwrap_or_else(|_| internal_error_response())
                    }
                    Ok(Err(wb_err)) => {
                        let combined = format!(
                            "{msg}; cross-pool handoff to {target_pool} failed: {wb_err}"
                        );
                        // 状态码派生对齐 wb_aggregate_chat：4xx（除 401/403/429）透传，其余 503
                        let upstream_status = wb_err
                            .strip_prefix("upstream ")
                            .and_then(|rest| rest.split(' ').next())
                            .and_then(|s| s.parse::<u16>().ok());
                        let sc = match upstream_status {
                            Some(s)
                                if (400..500).contains(&s) && !matches!(s, 401 | 403 | 429) =>
                            {
                                StatusCode::from_u16(s).unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
                            }
                            _ => StatusCode::SERVICE_UNAVAILABLE,
                        };
                        match proto {
                            Protocol::Anthropic => anthropic_error(sc, "api_error", &combined),
                            _ => openai_error(sc, "upstream_error", &combined),
                        }
                    }
                    Ok(Ok(wb_route::AggregateOutcome::SseSent)) => {
                        let combined = format!(
                            "{msg}; cross-pool handoff to {target_pool} returned unexpected SseSent"
                        );
                        match proto {
                            Protocol::Anthropic => anthropic_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "api_error",
                                &combined,
                            ),
                            _ => openai_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "internal_error",
                                &combined,
                            ),
                        }
                    }
                    Err(join_err) => {
                        let combined = format!(
                            "{msg}; cross-pool handoff task join error: {join_err}"
                        );
                        match proto {
                            Protocol::Anthropic => anthropic_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "api_error",
                                &combined,
                            ),
                            _ => openai_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "internal_error",
                                &combined,
                            ),
                        }
                    }
                };
            }
            // 防御兜底（内核仅在存在可移交 WB 候选时才产出 PoolReject）
            let sc = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            match proto {
                Protocol::Anthropic => anthropic_error(sc, "api_error", &msg),
                _ => openai_error(sc, "upstream_error", &msg),
            }
        }
        Err(AggregateFail::ContextLength(msg)) => context_length_http_response(proto, &msg),
        Err(AggregateFail::Upstream(status, msg)) => {
            // Fatal：上游错误体透传（不冷却），按协议格式化并保留上游状态码
            //（join error 已由内核映射为 Upstream(500)，独立 join 臂不再需要）
            let sc = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            match proto {
                Protocol::Anthropic => anthropic_error(sc, "api_error", &msg),
                _ => openai_error(sc, "upstream_error", &msg),
            }
        }
    }
}

/// Trae 聚合内核出口（issue #241）：Json = 现状聚合行为；Sse = 伪流式壳使用
pub(crate) enum TraeAggregateSink {
    /// 现状聚合：成功 completion 由薄壳投影 JSON 响应
    Json,
    /// 伪流式（issue #241）：成功 completion 就地合成 SSE 帧序列下发；
    /// 轮换耗尽 / Fatal 均内核内错误帧收尾（防 HTTP 200 后静默断流）
    Sse {
        tx: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    },
}

/// Trae 聚合内核（issue #241 抽出）：aggregate_chat 闭包主体参数化——
/// Json 出口行为与抽出前一致；Sse 出口供 trae_pseudo_stream_chat 复用同一
/// 取号/重试/换号/粘性/指纹清洗管线（流内 4054/断流/空完成全部可无损换号重试）
#[allow(clippy::too_many_arguments)]
async fn run_trae_aggregate_inner(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    stream: bool,
    start_ts: std::time::Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
    // S3：聚合路径恒空链（现状，wb_aggregate_chat 同口径）；S5 伪流式入口传
    // 调度链 r.fallback_chain——耗尽时 Trae 作为移交发起方跨池移交
    fallback: Vec<super::dispatch::PoolCandidate>,
    sink: TraeAggregateSink,
) -> Result<serde_json::Value, AggregateFail> {
    // 审查修复（C）：与流式入口同口径的图片门控——请求确带图片且模型目录未声明
    // supports_image=true 时 400。Sse 出口（伪流式壳）HTTP 200 已发出，内核内
    // 错误帧收尾防静默断流（口径同下方 Fatal 分支）。
    // 审查修复（2026-12-24 D）：前置 body_may_contain_images 字节级预扫，无图
    // 热路径不整包 JSON 解析（口径同流式入口）
    if super::trae_images::body_may_contain_images(&body_vec)
        && super::trae_images::body_has_images(&body_vec)
        && trae_model_supports_images(&super::models_sync::load_models(&state.data_dir), &model)
            != Some(true)
    {
        let msg = format!(
            "upstream 400 error: 模型 {model} 不支持图片输入或模型目录缺少该模型的多模态标记，请刷新模型目录后重试"
        );
        state.logger.log_request(
            "trae", "POST", proto.log_path(), &model, stream,
            400, "-", start_ts.elapsed().as_millis() as u64,
            // 审查修复（2026-12-24 M3）：与流式入口同口径落 key 名——聚合路径
            // 此前写死 "-"，无法定位是哪个 API key 触发的图片门控 400
            &super::api_keys::key_name_for(&state.data_dir, &key_id), "", Some(&msg),
        );
        if let TraeAggregateSink::Sse { tx } = &sink {
            send_trae_pseudo_error_frame(&tx, proto, 400, &msg);
        }
        return Err(AggregateFail::Upstream(400, msg));
    }
    // Key 绑定 trae 的约束在闭包外解析（clone 进闭包，锁外取号）
    let (trae_allowed, trae_dedicated) = trae_pool_constraints(&state, &key_id);
    let result = super::stream_runtime().spawn_blocking(move || {
        // inflight guard 随后台任务存续至聚合完成（§4.5）；F-77 取号后绑定账号级计数
        let mut guard = guard;
        // 请求日志附带的 API Key 展示名（匿名/未知 → 空串，日志显示 "-"）
        let key_name = super::api_keys::key_name_for(&state.data_dir, &key_id);
        // 会话→账号粘性（per-pool 三参数批次，与流式路径同构）：显式
        // conversationId / 消息指纹命中且账号健康 → 首选粘住账号；子 Key 限定
        // 上游不含粘性账号时忽略粘性。issue #138 P0：改窄探测（from_slice），
        // 不再整包 Value DOM
        let sticky_key = SessionKey::from_slice(&body_vec);
        // 空指纹（无 messages / 无 conversation_id）不可粘
        let sticky_usable = !sticky_key.cache_key().ends_with(':');
        let sticky0: Option<(String, bool)> = if sticky_usable {
            state
                .trae_sticky
                .resolve(&sticky_key, now_ts() as i64)
                .and_then(|b| {
                    if trae_allowed.as_ref().is_some_and(|a| !a.contains(&b.uid)) {
                        return None;
                    }
                    state
                        .pool
                        .pick_by_uid(&b.uid, false)
                        .map(|_| (b.uid, b.explicit))
                })
        } else {
            None
        };
        // 首选：粘性 > 调度策略；绑定回写用会话键占位 conv_id（仅落库留档）
        let sticky_conv = sticky_key.cache_key();
        let mut first_pick: Option<super::pool::PickedAccount> = sticky0.as_ref().and_then(|(u, explicit)| {
            state
                .pool
                .pick_sticky_yield(u, trae_allowed.as_ref(), false, *explicit)
                .map(|(p, ev)| {
                    if let Some(ev) = ev {
                        state.logger.log_sched_event(&ev);
                    }
                    p
                })
        });
        let mut tried = HashSet::new();
        // 401 自愈去重（issue #27 方案 B）：每账号每请求最多强制刷新一次（对齐 wb_route T2.6）
        let mut refreshed_401 = HashSet::new();
        // 空完成计数（issue #57 后续可观测）：轮换耗尽收尾时区分「渠道指纹拦截」与「账号池耗尽」
        let mut empty_hits: usize = 0;
        // 传输掐断计数：与空完成分开归因，耗尽时用于修正 "no healthy account" 文案
        let mut cut_hits: usize = 0;
        // 11128 诊断样本按请求去重（换号轮换重复命中不重复打样）
        let mut last_11128_sample: Option<String> = None;
        // 指纹清洗（issue #57）：请求级快照（对齐 wb_route）——11128 强制开启后
        // 跨账号保持，换号不再以未清洗状态重烧一次拦截；热更新开关下请求生效
        let mut sanitize = state.wb_sanitize.load(std::sync::atomic::Ordering::Relaxed);
        // 11128 显式指纹确认置位（issue #122 缺口3 审查补口）：强制清洗 rebuild 后
        // 同号重试直接消费 rebuild 结果（内层循环不重算 converted），但换号到下一
        // 账号 / 触发对冲竞速时循环顶会以 empty_hits>0 || fp_block_recent 重算激进
        // 位——纯 11128 首拦两条件均假，激进意图被丢弃且主/对冲清洗强度不一致。
        // 此处置位后循环顶与对冲重建统一沿用全力清洗
        let mut force_aggressive = false;
        let templates = super::wb_route::load_templates(&super::wb_route::WbView::wb(state.clone()));
        // 工具别名表（issue #150）：sanitize 门控下请求侧正向改写 + 响应侧逆映射
        // 回改（客户端按名匹配 tool_calls，单向改名即废）；表热更新、保存即生效
        let tool_alias_rules =
            super::wb_route::load_tool_alias_rules(&super::wb_route::WbView::wb(state.clone()));
        let mut last_residual_note: Option<String> = None; // 残指纹自检按请求去重（issue #122 C3）
        // 多候选改写种子基底（issue #122 方案 C1）：会话键 + 请求时间戳绑定请求，
        // tried.len() 随换号轮换递增——跨重试候选必变
        let seed_base = format!("{}#{}", sticky_conv, now_ts());

        // 工具别名正向改写时机前移（审查修复 2026-12-24 M，口径同流式路径）：
        // 对原始 OpenAI 请求体一次改齐 tools 声明 + tool_choice 回指 + 历史轮
        // tool_calls[].function.name，主请求/11128 重建全部消费改写后 body 做
        // prepare；响应侧逆映射消费点（sse::aggregate 等的 tool_alias）不变；
        // 零命中回落原体；sticky 键/指纹样本仍取原始 body_vec
        let (upstream_body, mut tool_alias): (
            std::borrow::Cow<'_, [u8]>,
            Option<std::collections::HashMap<String, String>>,
        ) = if tool_alias_rules.is_empty() {
            (std::borrow::Cow::Borrowed(&body_vec), None)
        } else {
            let mut aliased = body_vec.clone();
            let reverse =
                super::wb_payload::apply_tool_alias_forward(&mut aliased, &tool_alias_rules);
            if reverse.is_some() {
                (std::borrow::Cow::Owned(aliased), reverse)
            } else {
                (std::borrow::Cow::Borrowed(&body_vec), None)
            }
        };

        // issue #327：Trae 池级策略拒绝（403 access_rejected [U002]）标志——
        // 命中时不冷却、不换号，保存 (status, resp_body, uid) 跳出取号循环，
        // 按 Sse / Json 各自出口尝试跨池移交（无可用目标再回落原 Fatal 透传）
        let mut pool_level_reject: Option<(u16, String, String)> = None;

        'rotate: for _ in 0..MAX_ROTATE {
            // 取号：粘性命中优先（每请求仅首轮），否则按 Key 约束 + 调度策略；
            // 换号重试后仅走策略
            let mut picked = match first_pick.take() {
                Some(p) => p,
                None => match state
                    .pool
                    .pick_excluding_constrained(&tried, trae_allowed.as_ref(), trae_dedicated.as_deref())
                {
                    Some(p) => p,
                    None => break,
                },
            };
            tried.insert(picked.uid.clone());
            // F-77 账号级在途计数：取号即绑定（换号时自动解绑旧账号）。
            // 审查 P1-4 TOCTOU 收紧：普通候选 CAS 复核「在途 < 并发上限」，已满则
            // 不发起请求换下一候选（不计错误不冷却）；over_limit 候选（专一/粘性
            // 锁定、busy_fallback 降级）保留原无条件绑定语义。
            // active_uid 仅在绑定成功后更新（CAS 拒绝的候选不得污染「当前账号」展示）
            let bound = if picked.over_limit {
                guard = guard.bind_account(state.pool.inflight_handle(&picked.uid));
                true
            } else {
                guard.bind_account_cas(
                    state.pool.inflight_handle(&picked.uid),
                    state.pool.concurrency_limit(),
                )
            };
            if !bound {
                continue;
            }
            *safe_lock(&state.active_uid) = Some(picked.uid.clone());

            // 多候选改写种子（issue #122 方案 C1）：tried.len() 随换号轮换递增；
            // 空完成后（empty_hits>0）、池级指纹拦截 TTL 内（issue #122 缺口2）
            // 或 11128 强制清洗置位（force_aggressive）时追加激进清洗（方案 C2）
            let seed = super::wb_payload::variant_seed(&seed_base, tried.len() as u64);
            // cloud_agent 图片（PR #302 移植）：image_id 为账号维度资源——选定账号
            // 后上传，换号重试按新账号重新上传（(uid,url) 缓存 1h；失败降级
            // [image] 文本占位，不阻断请求）
            // 四审修复（2026-12-24，M3）：prescan 无 "image" 子串的请求跳过整包
            // JSON 解析与账号上传（热路径 99% 请求为纯文本，直接零开销）
            let image_ids = if super::trae_images::body_may_contain_images(&upstream_body) {
                super::trae_images::prepare_images_for_account(
                    &upstream_body, &state.data_dir, &picked.jwt, &picked.uid, &picked.device_id, &picked.machine_id,
                )
            } else {
                HashMap::new()
            };
            let mut converted = super::payload::prepare_llm_chat_body_with_images(
                &upstream_body, &state.default_model, &picked.uid, &picked.device_id, &picked.machine_id,
                // 模型目录（config_cache 缓存，热路径）：function 查表优先
                &super::models_sync::load_models(&state.data_dir),
                &image_ids, sanitize, &templates,
                seed, empty_hits > 0 || super::wb_payload::fp_block_recent("trae") || force_aggressive,
            );
            // 工具名安全净化+去重（PR #303 移植）：防非法字符/重复工具定义直达
            // 上游；逆映射级联到客户端原名（净化前名可能已是别名改写名）。
            // 别名正向改写已前移到轮换循环外（见循环顶注记），此处仅级联净化逆映射
            if let Some(m) = super::payload::sanitize_dedupe_tool_names(&mut converted) {
                super::payload::merge_tool_reverse_into_alias(&mut tool_alias, m);
            }
            // 残指纹自检（issue #122 方案 C3）：改写后首条 system 仍命中已知特征词
            // → debug 日志（按请求去重），提示模板表需经 UI「指纹清洗」tab 热更新
            if sanitize {
                if let Some(note) = super::wb_payload::residual_fingerprint_note(&converted) {
                    if last_residual_note.as_deref() != Some(note.as_str()) {
                        last_residual_note = Some(note.clone());
                        state.logger.log_debug_line(format!(
                            "[DEBUG] 残指纹自检命中: {note} pool=trae uid={}",
                            picked.uid
                        ));
                    }
                }
            }

            // 分级重试（T2.2/F-33，与 wb_route 同一张表）：same_attempt 为同账号
            // 重试计数，换号后随新账号归零；总轮换上限仍受 MAX_ROTATE 约束
            let mut same_attempt: u32 = 0;
            loop {
                match make_upstream_request(&picked.jwt, &picked.uid, &picked.device_id, &picked.machine_id, &state.data_dir, &converted) {
                    Ok((reader, primary_hdr)) => {
                        // issue #251：metadata session_id 嗅探旁路——字节原样透传，
                        // 聚合器无感；转换完成后取值供回查触发判据使用
                        let (mut sniff_reader, _session_sniff) =
                            super::trae_reconcile::SniffingReader::new(reader);
                        let chat_id = match proto {
                            Protocol::OpenAi => format!("chatcmpl-{}", now_ts()),
                            Protocol::OpenAiText => format!("cmpl-{}", now_ts()),
                            Protocol::Anthropic => format!("msg_{}", now_ts()),
                            Protocol::Responses => format!("resp_{}", now_ts()),
                        };
                        let (resp, error_info) = match proto {
                            Protocol::OpenAi => sse::aggregate(&mut sniff_reader, &chat_id, tool_alias.as_ref()),
                            Protocol::OpenAiText => sse::aggregate_text(&mut sniff_reader, &chat_id, &model),
                            Protocol::Anthropic => sse::aggregate_anthropic(&mut sniff_reader, &chat_id, &model, tool_alias.as_ref()),
                            // Responses 仅走 WB 上游；solo 管线兜底按 OpenAI 聚合
                            Protocol::Responses => sse::aggregate(&mut sniff_reader, &chat_id, tool_alias.as_ref()),
                        };
                        let duration_ms = start_ts.elapsed().as_millis() as u64;
                        match (resp, error_info) {
                            (Some(r), None) => {
                                if super::aggregated_response_is_empty(&r) {
                                    // 空完成（影子风控/上游异常，issue #57）：换号重试，
                                    // 口径同下方「empty response」（Server 级短冷却）
                                    empty_hits += 1;
                                    state.pool.note_error(&picked.uid, ErrKind::Server);
                                    // 每请求终态单行（审查问题6）：换号是中间态不落账
                                    // （终局由后续成功行/耗尽 none 行统一落）
                                    state.logger.log_request(
                                        "trae", "POST", proto.log_path(), &model, stream,
                                        502, &picked.uid, duration_ms, &key_name,
                                        &state.pool.name_of(&picked.uid),
                                        Some(&format!(
                                            "空完成 → 换号重试{} [upstream: {}]",
                                            super::wb_payload::template_hit_note(),
                                            primary_hdr
                                        )),
                                    );
                                    break; // 换号
                                }
                                // 用量记账（成功：token 数从聚合响应 usage 提取）
                                let (pt, ct) = r.get("usage").map(extract_tokens).unwrap_or((0, 0));
                                // M4 审查修复：缓存读 tokens 旁路入账（未下发得 0 不入账）
                                let sse_cached =
                                    r.get("usage").map(super::wb_sse::cached_tokens_of).unwrap_or(0);
                                state.record_usage_cached(
                                    super::usage::UsageBucket::Trae,
                                    sse_cached,
                                );
                                // issue #251 请求级缓存回查（判据 1 三条同判，与流式
                                // 路径同口径）：异步旁路差值对账，独立维度不混算
                                if pt > 0 && sse_cached == 0 {
                                    if let Some(sid) = sniff_reader.take_session_id() {
                                        super::trae_reconcile::spawn_reconcile(
                                            state.clone(),
                                            picked.uid.clone(),
                                            sid,
                                            pt,
                                        );
                                    }
                                }
                                state.record_usage(
                                    false, &model, &picked.uid, &key_id, true, stream,
                                    duration_ms, pt, ct,
                                );
                                state.pool.note_success(&picked.uid);
                                // 绑定会话→账号粘性（仅 clean success；save 1s 节流）
                                if sticky_usable {
                                    state.trae_sticky.bind(&sticky_key, &picked.uid, &sticky_conv, now_ts() as i64);
                                    state.trae_sticky.save(&state.data_dir);
                                }
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    200, &picked.uid, duration_ms, &key_name,
                                    &state.pool.name_of(&picked.uid), None,
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, Some(r.to_string().as_bytes()), 200, None);
                                }
                                // 出口分流（issue #241）：Json 带出 completion 由薄壳
                                // 投影；Sse 就地合成下发（chat_id 已带前缀，对齐
                                // wb_route::synthesize_sse 口径）
                                return match sink {
                                    TraeAggregateSink::Json => Ok(r),
                                    TraeAggregateSink::Sse { tx } => {
                                        super::wb_route::synthesize_sse(
                                            &tx, proto, &r, &chat_id, &model,
                                            &std::collections::HashSet::new(),
                                        );
                                        Ok(json!({}))
                                    }
                                };
                            }
                            (None, Some((code, msg))) => {
                                // 传输层掐断预检（issue #158 报错A，P2-1 聚合侧补齐，
                                // 须在 classify_solo_error 之前——与流式侧同口径）：
                                // 账号无关传输故障，不冷却、不解绑粘性、不计空完成指纹；
                                // 非流式未向客户端发出任何内容，直接丢弃截断响应 break 换号
                                //（截断的部分响应可能含残缺 tool_calls，不得当成功交付）。
                                // PR #162：cut_hits 计入轮换耗尽归因——全池被掐时
                                // exhaust_message_with_transport_cut 报传输掐断而非
                                // "no healthy account available"；日志 502 对齐
                                // empty response 分支（本次尝试未向客户端交付）
                                if super::is_transport_cut(code, &msg) {
                                    cut_hits += 1;
                                    state.logger.log_request(
                                        "trae", "POST", proto.log_path(), &model, stream,
                                        502, &picked.uid, duration_ms, &key_name,
                                        &state.pool.name_of(&picked.uid),
                                        Some(&format!(
                                            "传输层掐断（聚合响应已丢弃）→ 换号重试：{} [upstream: {}]",
                                            safe_slice(&msg, 160),
                                            primary_hdr
                                        )),
                                    );
                                    if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                        state.logger.log_debug(&picked.uid, &converted, None, 502, Some(&msg));
                                    }
                                    break; // 换号，不冷却、不计空完成指纹
                                }
                                // 空完成哨兵（-9901，影子风控）计入指纹拦截观测；
                                // 冷却行为维持现状（classify_solo_error → Server）
                                if super::is_empty_completion(code, &msg) {
                                    empty_hits += 1;
                                }
                                let kind = classify_solo_error(code, &msg);
                                // 请求级错误（ErrKind::None）不计账号错误——与流式路径
                                // 守卫一致；误计会在连续 3 次后熔断健康账号
                                if kind != ErrKind::None {
                                    state.pool.note_error(&picked.uid, kind);
                                    // issue #67（移植 main@36d628f）：硬冷却/禁用类错误解绑该账号粘性
                                    if kind.unbinds_sticky() {
                                        state.trae_sticky.unbind_uid(&picked.uid);
                                    }
                                }
                                *safe_lock(&state.last_error) = Some(format!(
                                    "uid={} code={} msg={}",
                                    picked.uid,
                                    code,
                                    safe_slice(&msg, 300)
                                ));
                                // 每请求终态单行（审查问题6）：账号级错误换号是中间态
                                // 不落账（终局由后续成功行/耗尽 none 行统一落）；请求级
                                // 错误（kind==None）为终态透传，恰在此落一行
                                if kind == ErrKind::None {
                                    state.record_usage(
                                        false, &model, &picked.uid, &key_id, false, stream,
                                        duration_ms, 0, 0,
                                    );
                                }
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    200, &picked.uid, duration_ms, &key_name,
                                    &state.pool.name_of(&picked.uid), Some(&msg),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, None, 200, Some(&msg));
                                }
                                if kind == ErrKind::None {
                                    // issue #38-2/T5 & T6a：请求级错误（4001 param invalid /
                                    // model config mismatch / 4026 context length exceeded）
                                    // 与账号无关——换任何账号都会复现同类错误，轮换只会打满整池
                                    // 后报 503。终止轮换，按 400 透传上游错误（不记 note_error，
                                    // 账号健康度不受影响）。
                                    // Sse 出口（伪流式）：HTTP 200 已发出，内核内错误帧
                                    // 收尾防静默断流（口径同 wb_route Sse Fatal）
                                    let fatal_msg = format!(
                                        "upstream code={} msg={}",
                                        code,
                                        safe_slice(&msg, 300)
                                    );
                                    if super::is_context_length_error(code, &msg) {
                                        if let TraeAggregateSink::Sse { tx } = &sink {
                                            send_stream_error_typed(
                                                &tx,
                                                proto,
                                                &model,
                                                "invalid_request_error",
                                                json!("context_length_exceeded"),
                                                &fatal_msg,
                                            );
                                        }
                                        return Err(AggregateFail::ContextLength(fatal_msg));
                                    }
                                    if let TraeAggregateSink::Sse { tx } = &sink {
                                        send_trae_pseudo_error_frame(&tx, proto, 400, &fatal_msg);
                                    }
                                    return Err(AggregateFail::Upstream(400, fatal_msg));
                                }
                                break; // 账号级错误：冷却换号
                            }
                            _ => {
                                state.pool.note_error(&picked.uid, ErrKind::Server);
                                // 每请求终态单行（审查问题6）：换号是中间态不落账
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    502, &picked.uid, duration_ms, &key_name,
                                    &state.pool.name_of(&picked.uid), Some("empty response"),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, None, 502, Some("empty response"));
                                }
                                break; // 换号
                            }
                        }
                    }
                    Err((status, resp_body, retry_after)) => {
                        // 11128 渠道风控（issue #57）：清洗未启用时强制清洗后同号重试一次；
                        // 已清洗仍命中 → 走下方 retry_plan 原样 Fatal
                        if status == 400 && super::retry::is_illegal_channel_error(&resp_body) {
                            if !sanitize {
                                sanitize = true;
                                // 激进口径贯穿（issue #122 缺口3）：置位后换号重建
                                // 仍全力清洗，不被循环顶重算丢弃
                                force_aggressive = true;
                                state.logger.log_sched_event(&format!(
                                    "11128 强制清洗重试{}", super::wb_payload::template_hit_note()
                                ));
                                // aggressive=true（issue #122 缺口3）：11128 是显式
                                // 指纹确认，强制清洗即全力清洗（激进规则一并生效）
                                // 同号重试：image_ids 沿用主请求（同账号缓存命中）；
                                // rebuild 消费改写后 body（别名正向改写已前移到
                                // 轮换循环外，无需重放别名）
                                converted = super::payload::prepare_llm_chat_body_with_images(
                                    &upstream_body, &state.default_model, &picked.uid, &picked.device_id, &picked.machine_id,
                                    &super::models_sync::load_models(&state.data_dir),
                                    &image_ids, true, &templates,
                                    seed, true,
                                );
                                // 净化+去重同步重放（PR #303 移植）：逆映射级联同主路径
                                if let Some(m) =
                                    super::payload::sanitize_dedupe_tool_names(&mut converted)
                                {
                                    super::payload::merge_tool_reverse_into_alias(&mut tool_alias, m);
                                }
                                std::thread::sleep(std::time::Duration::from_millis(200));
                                continue;
                            }
                            // 清洗已启用仍命中（issue #99 诊断闭环）：落原始指纹样本
                            // + 按请求去重（换号轮换重复命中样本恒定）；Fatal 透传前
                            // 附排查指引（仅日志，客户端响应体不变）
                            let sample = super::wb_payload::fingerprint_sample(&body_vec);
                            if last_11128_sample.as_deref() != Some(sample.as_str()) {
                                last_11128_sample = Some(sample.clone());
                                let note = super::wb_payload::template_hit_note();
                                state.logger.log_sched_event(&format!(
                                    "11128 指纹样本: {}{}",
                                    sample,
                                    note
                                ));
                                // issue #125 增强：同步入内存样本环形缓冲（UI「指纹清洗」tab 一键生成规则）
                                super::wb_payload::record_fingerprint_sample("11128", "trae", &sample, &note);
                                state.logger.log_sched_event(
                                    "11128 清洗已启用仍被拦截：模板需更新（UI「指纹清洗」tab 热更新 wb_template_map.json），指纹样本见上方日志",
                                );
                            }
                        }
                        // 分级重试策略表（T2.2/F-33 v1.2，与 wb_route 保持一致）；
                        // issue #277 / #327 U002 前置判别：403 + access_rejected 属上游
                        // 端点策略级拒绝（与账号质量无关）——不冷却、不换号，跳出取号循环
                        // 优先尝试跨池移交（建流前 403 / 非流式未写响应体，移交安全），
                        // 不进共享 retry_plan（池专属短语不进共享判定路径，2026-12-24 C
                        // 同款纪律）；其余 403 换号口径不变
                        if is_trae_pool_level_reject(status, &resp_body) {
                            // 审查修复（2026-12-24 二轮 M2）：补写 last_error 供 /status 诊断
                            *safe_lock(&state.last_error) = Some(format!(
                                "uid={} status={} body={}",
                                picked.uid,
                                status,
                                safe_slice(&resp_body, 200)
                            ));
                            if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                let dbg_msg = format!(
                                    "upstream {} error: {}",
                                    status,
                                    safe_slice(&resp_body, 300)
                                );
                                state.logger.log_debug(
                                    &picked.uid,
                                    &converted,
                                    Some(resp_body.as_bytes()),
                                    status,
                                    Some(&dbg_msg),
                                );
                            }
                            pool_level_reject = Some((status, resp_body, picked.uid.clone()));
                            break 'rotate;
                        }
                        let action = retry_plan(status, &resp_body, same_attempt, retry_after);
                        match action {
                            RetryAction::RetrySame { delay_ms } => {
                                // 同账号重试：不 note_error 不冷却
                                same_attempt += 1;
                                std::thread::sleep(std::time::Duration::from_millis(delay_ms.min(60_000)));
                                continue;
                            }
                            RetryAction::SwitchKey => {
                                // Trae 401 自愈（issue #27 方案 B，对齐 wb_route T2.6）：
                                // 强制刷新一次凭证后同号重试（每请求每账号一次）；成功则
                                // 不冷却不换号。失败/无回调维持原「note_error + 换号」语义。
                                if status == 401
                                    && !refreshed_401.contains(&picked.uid)
                                    && state.trae_jwt_refresh.is_some()
                                {
                                    refreshed_401.insert(picked.uid.clone());
                                    let refresh = state.trae_jwt_refresh.as_ref().unwrap();
                                    match refresh(&picked.uid) {
                                        Ok(new_jwt) => {
                                            let clean = new_jwt
                                                .strip_prefix("Cloud-IDE-JWT ")
                                                .unwrap_or(&new_jwt)
                                                .trim()
                                                .to_string();
                                            state.pool.update_jwt(&picked.uid, &clean);
                                            picked.jwt = clean;
                                            same_attempt += 1;
                                            continue; // 同号重试（新 JWT）
                                        }
                                        Err(e) => {
                                            state.logger.log_request(
                                                "trae", "POST", proto.log_path(), &model, stream,
                                                status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                                &key_name, &state.pool.name_of(&picked.uid),
                                                Some(&format!("401 自愈刷新失败: {}", e)),
                                            );
                                        }
                                    }
                                }
                                // Trae 池专用分类（审查修复 2026-12-24 C）：前置
                                // agent-v3 请求级错误判定（key/模板/agent 形态问题
                                // 不冷却），再走通用 classify_error
                                let kind = classify_trae_error(status, &resp_body);
                                // issue #178：429 带上游 Retry-After（秒）时以其为账号解冻时刻；
                                // ErrKind::None 属请求级错误，不落池（对齐 solo 路径守卫）
                                if kind != ErrKind::None {
                                    state.pool.note_error_retry_after(&picked.uid, kind, retry_after);
                                }
                                // issue #67（移植 main@36d628f）：硬冷却/禁用类错误解绑该账号粘性
                                if kind.unbinds_sticky() {
                                    state.trae_sticky.unbind_uid(&picked.uid);
                                }
                                *safe_lock(&state.last_error) =
                                    Some(format!("uid={} status={}", picked.uid, status));
                                // 每请求终态单行（审查问题6）：SwitchKey → 换号是中间态，
                                // 不落账（对齐流式路径），由终局分支统一落行
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                    &key_name, &state.pool.name_of(&picked.uid),
                                    Some(&format!("upstream status={}", status)),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, Some(resp_body.as_bytes()), status, Some(&resp_body));
                                }
                                break; // 换号（same_attempt 随新账号归零）
                            }
                            RetryAction::Fatal => {
                                // 不冷却：请求本身问题（换号无意义），终止并透传上游错误体
                                let msg = format!("upstream {} error: {}", status, safe_slice(&resp_body, 300));
                                // 终态记账补齐（审查问题6，对齐流式路径/wb/qoder Fatal 口径）：
                                // Fatal 是请求终局，此前仅 log_request 导致用量统计页缺口
                                state.record_usage(
                                    false, &model, &picked.uid, &key_id, false, stream,
                                    start_ts.elapsed().as_millis() as u64, 0, 0,
                                );
                                state.logger.log_request(
                                    "trae", "POST", proto.log_path(), &model, stream,
                                    status, &picked.uid, start_ts.elapsed().as_millis() as u64,
                                    &key_name, &state.pool.name_of(&picked.uid),
                                    Some(&msg),
                                );
                                if state.debug_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                                    state.logger.log_debug(&picked.uid, &converted, Some(resp_body.as_bytes()), status, Some(&msg));
                                }
                                // Sse 出口（伪流式）：HTTP 200 已发出，内核内错误帧收尾
                                // 防静默断流（口径同 wb_route Sse Fatal）
                                if status == 400 && super::is_context_length_body(&resp_body) {
                                    if let TraeAggregateSink::Sse { tx } = &sink {
                                        send_stream_error_typed(
                                            &tx,
                                            proto,
                                            &model,
                                            "invalid_request_error",
                                            json!("context_length_exceeded"),
                                            &msg,
                                        );
                                    }
                                    return Err(AggregateFail::ContextLength(msg));
                                }
                                if let TraeAggregateSink::Sse { tx } = &sink {
                                    send_trae_pseudo_error_frame(&tx, proto, i64::from(status), &msg);
                                }
                                return Err(AggregateFail::Upstream(status, msg));
                            }
                        }
                    }
                }
            }
        }

        // 释放对 body_vec 的借用，便于 Json 出口移交时按值迁出 body_vec
        drop(upstream_body);
        // issue #327：Trae 池级拒绝（U002）跨池移交 / 透传收尾（与普通池耗尽 503 隔离）
        if let Some((status, resp_body, reject_uid)) = pool_level_reject {
            let duration_ms = start_ts.elapsed().as_millis() as u64;
            let msg = format!("upstream {} error: {}", status, safe_slice(&resp_body, 300));
            match sink {
                TraeAggregateSink::Sse { tx } => {
                    // 安全前提（issue #327）：伪流式 U002 为建流前 HTTP 403，尚未向 tx
                    // 发送任何上游数据帧，优先尝试跨池移交；移交成功返 Transferred，
                    // 由接收池接管流与终态记账（本池不落 record_usage，外层壳不补帧）
                    let can_transfer = should_transfer_trae_pool_reject(
                        status, &resp_body, &fallback,
                    ) && !tx.is_closed();
                    let log_msg = if can_transfer {
                        format!("{msg}（Trae 池级拒绝，准备跨池移交）")
                    } else {
                        msg.clone()
                    };
                    state.logger.log_request(
                        "trae", "POST", proto.log_path(), &model, stream,
                        status, &reject_uid, duration_ms,
                        &key_name, &state.pool.name_of(&reject_uid),
                        Some(&log_msg),
                    );
                    if can_transfer {
                        let chat_id = match proto {
                            Protocol::OpenAi => format!("chatcmpl-{}", now_ts()),
                            Protocol::OpenAiText => format!("cmpl-{}", now_ts()),
                            Protocol::Anthropic => format!("msg_{}", now_ts()),
                            Protocol::Responses => format!("resp_{}", now_ts()),
                        };
                        let ok = super::cross_pool::continue_stream_on_next_pool(
                            &state, "trae", &fallback, &body_vec, proto, &key_id, &chat_id, &tx,
                            guard, &std::collections::HashSet::new(), start_ts,
                        );
                        if ok {
                            return Err(AggregateFail::Transferred);
                        }
                    }
                    // 移交未发起或失败：回落原 U002 Fatal 透传（发错误帧 + 记终态用量，不冷却）
                    state.record_usage(
                        false, &model, &reject_uid, &key_id, false, stream,
                        duration_ms, 0, 0,
                    );
                    send_trae_pseudo_error_frame(&tx, proto, i64::from(status), &msg);
                    return Err(AggregateFail::Upstream(status, msg));
                }
                TraeAggregateSink::Json => {
                    // 安全前提（issue #327）：非流式 JSON 在返回 Response 前尚未向客户端发送
                    // 任何响应体；若存在可同步移交的 WB 族候选，仅留本池 403 尝试日志，
                    // 不落终态 record_usage，把 guard/body_vec/fallback 归还外层 aggregate_chat 移交
                    if pick_json_handoff_wb_candidate(&fallback).is_some() {
                        state.logger.log_request(
                            "trae", "POST", proto.log_path(), &model, stream,
                            status, &reject_uid, duration_ms,
                            &key_name, &state.pool.name_of(&reject_uid),
                            Some(&format!("{msg}（Trae 池级拒绝，移交非流式候选池）")),
                        );
                        return Err(AggregateFail::PoolReject {
                            status,
                            msg,
                            body_vec,
                            fallback,
                            guard,
                        });
                    }
                    // 无可用同步移交候选：按原 U002 Fatal 透传收尾（不冷却账号）
                    state.record_usage(
                        false, &model, &reject_uid, &key_id, false, stream,
                        duration_ms, 0, 0,
                    );
                    state.logger.log_request(
                        "trae", "POST", proto.log_path(), &model, stream,
                        status, &reject_uid, duration_ms,
                        &key_name, &state.pool.name_of(&reject_uid),
                        Some(&msg),
                    );
                    return Err(AggregateFail::Upstream(status, msg));
                }
            }
        }

        let duration_ms = start_ts.elapsed().as_millis() as u64;
        // 轮换耗尽收尾：空完成/传输掐断主导 → 明示对应归因，否则维持原文案
        let (healthy_total, _) = state.pool.selectable_stats_in(None, false);
        let (hard_credit_cnt, _) = state.pool.hard_credit_stats();
        let (exhaust_msg, exhaust_tag) = exhaust_message_with_transport_cut(
            "trae", empty_hits, tried.len(), healthy_total, hard_credit_cnt, cut_hits,
        );
        // 池级指纹拦截短记忆（issue #122 缺口2）：空完成主导（指纹拦截）才标记，
        // TTL 内同池新请求直接激进起步，不再从零试探烧账号
        super::wb_payload::mark_channel_fp_block("trae", exhaust_tag == "CHANNEL_FINGERPRINT_BLOCK");
        // 503 请求行前移到移交块之前（M-2 口径与 wb/qoder 三池同构：移交成功同样
        // 留行 = 本池尝试记录）
        let diag = state.pool.diagnose();
        state.logger.log_request(
            "trae", "POST", proto.log_path(), &model, stream,
            503, "none", duration_ms, &key_name, "",
            Some(&exhaust_msg),
        );
        // F-81 跨池移交（Trae 作为发起方：trae → buddy/qoder/codearts；wb_pseudo_stream
        // 同构先例）。A-1：usage none 行后置——移交成功由接收池落终态用量（含真实账号），
        // 本池不再补 "none" 行，避免同一请求两条用量行（双记账）
        if !fallback.is_empty() {
            if let TraeAggregateSink::Sse { tx } = &sink {
                if !tx.is_closed() {
                    let chat_id = match proto {
                        Protocol::OpenAi => format!("chatcmpl-{}", now_ts()),
                        Protocol::OpenAiText => format!("cmpl-{}", now_ts()),
                        Protocol::Anthropic => format!("msg_{}", now_ts()),
                        Protocol::Responses => format!("resp_{}", now_ts()),
                    };
                    let ok = super::cross_pool::continue_stream_on_next_pool(
                        &state, "trae", &fallback, &body_vec, proto, &key_id, &chat_id, tx,
                        guard, &std::collections::HashSet::new(), start_ts,
                    );
                    if ok {
                        return Err(AggregateFail::Transferred);
                    }
                }
            }
        }
        // 用量记账（所有账号不可用，且移交未成功）
        state.record_usage(false, &model, "none", &key_id, false, stream, duration_ms, 0, 0);
        let diag_summary: Vec<String> = diag
            .iter()
            .map(|d| {
                let credits_str = d.credits.map(|c| format!("{:.0}", c)).unwrap_or_else(|| "N/A".to_string());
                let cd_str = if d.until > 0 { format!(",cd={}s", d.until.saturating_sub(now_ts() as i64)) } else { String::new() };
                let exp_str = d.credits_expire_at.filter(|&e| e > 0).map(|e| format!(",exp={}", e)).unwrap_or_default();
                let dis_str = if d.disabled { ",DIS" } else { "" };
                format!("{}({}:{},cr={}{}{}{})", d.name, d.uid.get(..8).unwrap_or(&d.uid), d.reason, credits_str, cd_str, exp_str, dis_str)
            })
            .collect();
        // 写入诊断日志
        {
            // issue #99 ① + #125 增强：影子风控收尾采样入内存环形缓冲（kind=empty），
            // 并返回日志注记供反查漏网触发句
            let sample_note = super::wb_payload::empty_sample_note(&exhaust_tag, "trae", &body_vec);
            state.logger.log_debug_line(format!(
                "[DEBUG] {exhaust_tag}(non-stream) tried={} empty_hits={} cut_hits={} pool=trae reasons=[{}]{}",
                tried.len(), empty_hits, cut_hits, diag_summary.join(", "), sample_note,
            ));
        }
        // Sse 出口（伪流式）：耗尽收尾错误帧防客户端静默断流（口径同
        // wb_route::send_pseudo_exhaust_frame / 既有 stream_chat 耗尽收尾）
        if let TraeAggregateSink::Sse { tx } = &sink {
            match proto {
                Protocol::OpenAi | Protocol::OpenAiText => {
                    let err_body = json!({
                        "error": {"message": exhaust_msg, "type": "api_error", "code": "no_healthy_account"}
                    });
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!("data: {err_body}\n\n"))));
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                }
                Protocol::Anthropic => {
                    let err = json!({
                        "type": "error",
                        "error": {"type": "api_error", "message": exhaust_msg},
                    });
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                        "event: error\ndata: {err}\n\n"
                    ))));
                }
                Protocol::Responses => {
                    let body = json!({
                        "type": "response.failed",
                        "response": {
                            "id": format!("resp_{}", now_ts()),
                            "object": "response",
                            "status": "failed",
                            "output": [],
                            "error": {"code": "no_healthy_account", "message": exhaust_msg},
                        },
                    });
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                        "event: response.failed\ndata: {body}\n\n"
                    ))));
                }
            }
        }
        Err(AggregateFail::NoHealthy(exhaust_msg))
    })
    .await;
    // 外层 unwrap JoinError（panic 展开兜底为 500 Upstream），内层透传内核结果
    match result {
        Ok(inner) => inner,
        Err(join_err) => Err(AggregateFail::Upstream(
            500,
            format!("task join error: {}", join_err),
        )),
    }
}

/// 伪流式 Fatal 错误帧（issue #241）：按客户端协议发错误帧收尾，防 HTTP 200
/// 后静默断流。帧形态对齐 send_stream_error / send_pseudo_exhaust_frame
fn send_trae_pseudo_error_frame(
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    proto: Protocol,
    code: i64,
    msg: &str,
) {
    match proto {
        Protocol::OpenAi | Protocol::OpenAiText => {
            let body = json!({
                "error": {"message": msg, "type": "api_error", "code": code}
            });
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!("data: {body}\n\n"))));
            let _ = tx.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
        }
        Protocol::Anthropic => {
            let err = json!({
                "type": "error",
                "error": {"type": "api_error", "message": msg},
            });
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                "event: error\ndata: {err}\n\n"
            ))));
        }
        Protocol::Responses => {
            let body = json!({
                "type": "response.failed",
                "response": {
                    "id": format!("resp_{}", now_ts()),
                    "object": "response",
                    "status": "failed",
                    "output": [],
                    "error": {"code": code.to_string(), "message": msg},
                },
            });
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                "event: response.failed\ndata: {body}\n\n"
            ))));
        }
    }
}

/// Trae 池伪流式（issue #241）：客户端 stream:true 时内部走 Trae 聚合内核，
/// 成功后按 proto 合成 SSE 下发——流内 4054/断流/空完成全部可无损换号重试
///（原流式路径流中报错只能透传给客户端）。keep-alive 注释帧间隔复用全局
/// pseudo_keepalive_secs（issue #213 同款，防中间层空闲超时断连）
pub(crate) fn trae_pseudo_stream_chat(
    state: Arc<ApiSharedState>,
    body_vec: Vec<u8>,
    model: String,
    start_ts: std::time::Instant,
    proto: Protocol,
    key_id: String,
    guard: InflightGuard,
    fallback: Vec<super::dispatch::PoolCandidate>,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel(64);

    // keep-alive ticker：wb_pseudo_stream 同款 watch + DoneSignal 范式；
    // done_tx 随下方后台任务存续（keepalive=0 时无 ticker、也无 DoneSignal，
    // 流由 SSE 帧发完自然终结）
    let keepalive_secs = state
        .pseudo_keepalive_secs
        .load(std::sync::atomic::Ordering::Relaxed);
    let done_tx = if keepalive_secs > 0 {
        let (done_tx, mut done_rx) = tokio::sync::watch::channel(false);
        let tx2 = tx.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(keepalive_secs));
            tick.tick().await; // 首个 tick 立即返回，跳过
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if tx2.send(Ok(bytes::Bytes::from(": keep-alive\n\n"))).await.is_err() {
                            break;
                        }
                    }
                    // 主任务已结束：ticker 退出，放行流终结
                    _ = done_rx.changed() => break,
                }
            }
        });
        Some(done_tx)
    } else {
        None
    };

    // 聚合含分级重试退避，迁入 stream_runtime 专用阻塞池（对齐 wb_pseudo_stream）。
    // DoneSignal 随后台 async 任务存续（主任务结束 Drop → ticker 退出放行流终结），
    // 不得创建在同步函数体（构造完 Response 返回即 drop，keep-alive 会立即失效）
    let state2 = state.clone();
    tokio::spawn(async move {
        let _done = done_tx.map(DoneSignal);
        let _ = run_trae_aggregate_inner(
            state2, body_vec, model, true, start_ts, proto, key_id, guard, fallback,
            TraeAggregateSink::Sse { tx },
        )
        .await;
        // 成功（SSE 已合成）/ 失败（错误帧已内核内收尾）均无需额外处理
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

// ==================== F-76③ 慢请求竞速对冲（Trae 池，wb_route/qoder_route 同构） ====================

/// 对冲账号在途计数租约（镜像 wb_route::HedgeLease，P0 泄漏修复）：
/// 构造即 +1（竞速窗口占用），Drop 即 -1——建连失败（闭包内 `?` 提前返回）、
/// 双败（`lines_with_first_byte_hedged` Err 路径内 Drop）、竞速胜出（随
/// `RaceOutcome.hedge` 移交调用方，`settle_trae_hedge` 落定后 Drop）三类
/// 退出路径均恰好释放一次，杜绝计数泄漏导致的账号永久 busy
struct TraeHedgeLease {
    uid: String,
    counter: Arc<std::sync::atomic::AtomicU32>,
    /// 对冲请求的上游响应头摘要（空 = 建连后未捕获）；对冲接管时用于空完成取证
    upstream_hdr: String,
}

impl TraeHedgeLease {
    fn acquire(state: &ApiSharedState, uid: &str) -> Self {
        let counter = state.pool.inflight_handle(uid);
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { uid: uid.to_string(), counter, upstream_hdr: String::new() }
    }
}

impl Drop for TraeHedgeLease {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 首字竞速胜者信息（镜像 wb_route::RaceWin）：生效账号 + 对冲计数租约
struct TraeRaceWin {
    lines: Box<dyn Iterator<Item = String> + Send>,
    /// 生效账号 uid（对冲接管时为对冲账号）
    uid: String,
    /// 对冲侧计数租约（None = 未触发对冲；Some = 竞速已定，待 settle 释放）
    hedge: Option<TraeHedgeLease>,
    /// 对冲接管（对冲请求先出首字）
    takeover: bool,
    /// 生效请求的上游响应头摘要：主请求胜出 → 主请求摘要；对冲接管 → 对冲侧
    /// 摘要（未捕获时降级保留主请求摘要）。空完成日志取证用
    upstream_hdr: String,
}

/// 首字竞速（Trae 池，镜像 wb_route::race_first_byte）：对冲关闭（阈值 0）
/// 时与纯首字超时语义完全一致；开启时主请求首字节超阈值 → 从池内取第二账号
/// （走同一 busy 过滤/负载因子——主账号已 inflight 天然让位）发对冲请求，
/// 先出首字者胜。对冲请求体按对冲账号指纹重建（device/machine id 逐账号
/// 注入，不能复用主请求体）。`seed`/`aggressive`（issue #122 方案 C1/C2）：
/// 对冲侧种子做黄金比例翻搅——候选与主请求不同，避免主/对冲同指纹改写；
/// aggressive 沿用主请求口径。
/// 审查修复（2026-12-24 M）：入参 body 为别名正向改写后的请求体（改写前移
/// 到轮换循环外，主/对冲消费同一 body；本函数不再重放别名改写）
#[allow(clippy::too_many_arguments)]
fn race_trae_first_byte(
    state: &Arc<ApiSharedState>,
    primary_uid: &str,
    reader: Box<dyn Read + Send>,
    primary_hdr: String,
    tried: &HashSet<String>,
    allowed: Option<&HashSet<String>>,
    dedicated: Option<&str>,
    body_vec: &[u8],
    sanitize: bool,
    templates: &[(String, String)],
    seed: u64,
    aggressive: bool,
) -> Result<TraeRaceWin, ()> {
    let hedge_ms = state
        .trae_hedge_threshold_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    // issue #138 P1：大 body 跳过首字对冲——对冲请求体需按账号整包重建
    // （device/machine id 逐账号注入），大包下内存瞬时翻倍，得不偿失
    // PR #302 移植：含图请求同样跳过——image_id 归属主账号，对冲副号重建
    // 请求体会出现资源归属错乱（副号上传的 image_id 与主号 body 不匹配）。
    // body_has_images 置于短路链末位，无图/大 body 热路径不做 JSON 解析
    if hedge_ms == 0 || body_vec.len() > HEDGE_SKIP_BODY_BYTES || super::trae_images::body_has_images(body_vec) {
        let lines = super::wb_upstream::lines_with_first_byte_timeout(reader)?;
        return Ok(TraeRaceWin {
            lines,
            uid: primary_uid.to_string(),
            hedge: None,
            takeover: false,
            upstream_hdr: primary_hdr,
        });
    }
    let state2 = state.clone();
    let tried2 = tried.clone();
    let allowed2 = allowed.cloned();
    let dedicated2 = dedicated.map(str::to_string);
    let body = body_vec.to_vec();
    let templates2 = templates.to_vec();
    // 对冲侧种子：黄金比例翻搅（候选与主请求不同，issue #122 方案 C1）
    let hedge_seed = seed ^ 0x9E37_79B9_7F4A_7C15;
    let spawn_backup = move || -> Option<(Box<dyn Read + Send>, TraeHedgeLease)> {
        let (picked2, ev) = state2
            .pool
            .pick_excluding_constrained_ev(&tried2, allowed2.as_ref(), dedicated2.as_deref(), false)?;
        // F-77⑤ 可观测：对冲取号同样记录 busy 让位/降级事件
        if let Some(ev) = ev {
            state2.logger.log_sched_event(&ev);
        }
        // 租约先于建连获取：建连失败（下行 `?`）时随闭包局部变量 Drop 自动 -1
        let mut lease = TraeHedgeLease::acquire(&state2, &picked2.uid);
        // 对冲请求体按对冲账号指纹重建（含图请求已在函数入口跳过对冲，
        // 此处图片映射恒为空图便捷入口）。入参 body 已是别名正向改写后的
        // 请求体（审查修复 2026-12-24 M：改写前移到轮换循环外，主/对冲消费
        // 同一改写后 body）——别名集跨主/对冲天然一致（表不依赖种子），
        // 任一侧胜出，响应侧逆映射（stream_chat 持有）均能正确回改，
        // 此处无需重放别名改写
        let mut converted2 = super::payload::prepare_llm_chat_body(
            &body,
            &state2.default_model,
            &picked2.uid,
            &picked2.device_id,
            &picked2.machine_id,
            &super::models_sync::load_models(&state2.data_dir),
            sanitize,
            &templates2,
            hedge_seed,
            aggressive,
        );
        // 工具名净化+去重同步重放（审查修复：与主请求同 body 同规则 → 净化确定性
        // 一致）——不重放则对冲请求体携带未净化/未去重的原名直达上游（重复工具
        // 定义正是本净化要防的形态），主/对冲请求体不一致
        let _ = super::payload::sanitize_dedupe_tool_names(&mut converted2);
        let (reader2, hdr2) = make_upstream_request(
            &picked2.jwt,
            &picked2.uid,
            &picked2.device_id,
            &picked2.machine_id,
            &state2.data_dir,
            &converted2,
        )
        .ok()?;
        lease.upstream_hdr = hdr2;
        Some((reader2, lease))
    };
    match super::wb_upstream::lines_with_first_byte_hedged(reader, hedge_ms, spawn_backup) {
        Ok(out) => {
            let uid = if out.takeover {
                out.hedge
                    .as_ref()
                    .map(|l| l.uid.clone())
                    .unwrap_or_else(|| primary_uid.to_string())
            } else {
                primary_uid.to_string()
            };
            // 生效侧响应头摘要：主请求胜出 → 主请求摘要；对冲接管 → 对冲侧摘要
            //（对冲侧未捕获到时降级保留主请求摘要，仍可凭主请求凭据追溯/申诉）
            let mut upstream_hdr = primary_hdr;
            if out.takeover {
                if let Some(l) = out.hedge.as_ref() {
                    if !l.upstream_hdr.is_empty() {
                        upstream_hdr = l.upstream_hdr.clone();
                    }
                }
            }
            Ok(TraeRaceWin {
                lines: out.lines,
                uid,
                hedge: out.hedge,
                takeover: out.takeover,
                upstream_hdr,
            })
        }
        Err(_) => Err(()),
    }
}

/// 竞速结束后处理对冲计数与日志（镜像 wb_route::settle_hedge）：
/// 释放对冲账号竞速窗口占用；接管时 guard 重绑到对冲账号；[SCHED] 日志记录
/// hedge_takeover / hedge_lost
fn settle_trae_hedge(
    state: &ApiSharedState,
    win: &mut TraeRaceWin,
    mut guard: InflightGuard,
    primary_uid: &str,
) -> InflightGuard {
    let Some(lease) = win.hedge.take() else {
        return guard;
    };
    let hedge_uid = lease.uid.as_str();
    if win.takeover {
        state
            .logger
            .log_sched_event(&format!("hedge_takeover primary={} hedge={}", primary_uid, hedge_uid));
        guard = guard.bind_account(lease.counter.clone());
    } else {
        state
            .logger
            .log_sched_event(&format!("hedge_lost primary={} hedge={}", primary_uid, hedge_uid));
    }
    drop(lease); // 释放竞速窗口占用（接管路径先重绑流计数再释放，语义与原实现一致）
    guard
}

// ==================== Upstream Request ====================

/// 上游错误体读取上限（P2 修复11）：防止上游异常回包把整响应读进内存
const MAX_UPSTREAM_ERR_BYTES: usize = 64 * 1024;

/// 限量读取上游错误体（P2 修复11）：最多 MAX_UPSTREAM_ERR_BYTES，读满截断
fn read_limited_body(response: ureq::Response) -> String {
    let mut buf = Vec::new();
    let mut limited = response
        .into_reader()
        .take(MAX_UPSTREAM_ERR_BYTES as u64);
    let _ = limited.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// 空完成取证（issue #57）：上游 HTTP 200 零内容时，把响应侧可追溯标识
/// （logid / 网关请求 id / trace 类头）与我方发出的 trace/request-id 拼成一行
/// 紧凑摘要，追加进空完成日志，为向上游申诉或自查提供凭据。
/// 仅收录存在的头；值按字符截断到 96 防日志膨胀。agent_mode 标注本次传输形态
/// （encrypted(manual/env/auto) / plaintext / plaintext-fallback /
/// plaintext-breaker）。
fn upstream_header_digest(
    r: &ureq::Response,
    sent_trace: &str,
    sent_req_id: &str,
    agent_mode: &str,
) -> String {
    const CANDIDATES: [&str; 7] = [
        "logid",
        "x-tt-logid",
        "x-lgw-request-id",
        "x-lgw-trace-id",
        "x-request-id",
        "x-tt-envflags",
        "server-timing",
    ];
    let mut parts: Vec<String> = Vec::new();
    for name in CANDIDATES {
        if let Some(v) = r.header(name) {
            let v = v.trim();
            if !v.is_empty() {
                parts.push(format!("{}={}", name, v.chars().take(96).collect::<String>()));
            }
        }
    }
    parts.push(format!("sent_trace={}", sent_trace));
    parts.push(format!("sent_req={}", sent_req_id));
    parts.push(format!("agent_mode={}", agent_mode));
    parts.join("; ")
}

/// cloud_agent 上游请求公共头组（不含 pin/requested-at 头组——按传输形态追加）。
/// 版本头对齐官方 Trae CN 3.4.42 / 20261217（issue #277；与 models_sync/
/// trae_reconcile 旁路端点仍在用的 0.1.50 常量分离）
#[allow(clippy::too_many_arguments)]
fn agent_request_builder(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    trace_id: &str,
    request_id: &str,
    jwt: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
) -> ureq::Request {
    agent
        .post(url)
        .set("content-type", "application/json")
        .set("accept", "text/event-stream")
        .set("accept-encoding", "gzip, deflate, br, zstd")
        .set("user-agent", "TraeClient/TTNet")
        .set("x-ide-token", jwt)
        .set("x-uid", uid)
        .set("x-app-id", APP_ID)
        .set("x-app-version", super::trae_agent::AGENT_V3_VERSION)
        .set("x-app-version-code", super::trae_agent::AGENT_V3_VERSION_CODE)
        .set("x-ide-version", super::trae_agent::AGENT_V3_VERSION)
        .set("x-ide-version-code", super::trae_agent::AGENT_V3_VERSION_CODE)
        .set("x-ide-version-type", "stable")
        .set("x-plugin-channel", "stable_cn")
        .set("x-device-type", "windows")
        .set("x-device-brand", "CREFG-XX")
        .set("x-device-cpu", "Intel")
        .set("x-device-id", device_id)
        .set("x-machine-id", machine_id)
        .set("x-os-version", "Windows 11 Home China")
        .set("x-user-region", "CN")
        .set("x-harness", "1")
        .set("x-bridge-transport", "aha")
        .set("x-agent-host-type", "0")
        .set("request-traffic-type", "prod")
        .set("package-type", "stable_cn")
        .set("x-lgw-req-sdk-type", "3")
        .set("x-lscbd-aid", "787976")
        .set("x-lscbd-platform", "windows")
        .set("x-ss-dp", "787976")
        // trace_id 切片防御（issue #314 移植）：短 trace 形态不得切片越界 panic
        .set("x-custom-trace-id", trace_id.get(..16).unwrap_or(trace_id))
        .set(
            "x-flow-traceparent",
            &format!("04-{}-{}-01", trace_id.get(3..35).unwrap_or(trace_id), uuid_like_id()),
        )
        .set("x-tt-trace-id", trace_id)
        .set("x-request-id", request_id)
        .set("x-trae-request-id", &uuid_like_id())
        // X-Helios / X-Medusa（issue #314，2026-12-26 上游新增准入校验）：
        // create_agent_task 缺任一头即 403 4011 access_rejected [U002]
        //（magpie PR #3007 实证任意值可通过）——用请求自身 trace/request id 派生
        .set("x-helios", &helios_header_value(trace_id))
        .set("x-medusa", &medusa_header_value(request_id))
        .set("referer", referer)
}

/// X-Helios 头值派生（issue #314）：上游 2026-12-26 起对 create_agent_task
/// 增加请求准入校验，缺任一准入头即 403 4011 access_rejected [U002]
///（magpie PR #3007 实证任意值可通过）——值用请求自身 trace id 派生，形态
/// 参照 magpie `1:<trace>`；trae_agent 探针同口径复用
pub(crate) fn helios_header_value(trace_id: &str) -> String {
    format!("1:{trace_id}")
}

/// X-Medusa 头值派生（issue #314，同上）：`m<request_id>` 形态；trae_agent 探针同口径复用
pub(crate) fn medusa_header_value(request_id: &str) -> String {
    format!("m{request_id}")
}

/// 发送并归一化响应：Ok = (SSE reader, 空完成取证 digest)；Err = (状态码, 错误体, Retry-After)
fn send_agent_request(
    req: ureq::Request,
    body: &[u8],
    sent_trace: &str,
    sent_req_id: &str,
    agent_mode: &str,
) -> Result<(Box<dyn Read + Send>, String), (u16, String, Option<u64>)> {
    match req.send_bytes(body) {
        Ok(r) => {
            // 空完成取证：必须在 into_reader 消费响应前捕获响应头（与下方
            // retry-after 同一约束）；摘要随 reader 一并返回
            let digest = upstream_header_digest(&r, sent_trace, sent_req_id, agent_mode);
            Ok((Box::new(r.into_reader()), digest))
        }
        Err(ureq::Error::Status(code, response)) => {
            // Retry-After（秒）解析（P1 修复1）：供分级重试表 429 退避决策；
            // header 需在 into_reader 消费响应前读取
            let retry_after = response
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok());
            let body = read_limited_body(response);
            // 需求（2026-12-24）：非正确处理返回的响应详细信息落 app.log
            crate::fs_utils::log_upstream_response_detail("trae_chat", code, &body);
            Err((code, body, retry_after))
        }
        Err(e) => {
            let err_str = format!("{}", e);
            // 区分 DNS 解析失败 / 连接超时 / TLS 错误，提供更精准的诊断
            let detail = if err_str.contains("dns") || err_str.contains("resolve") || err_str.contains("name resolution") {
                format!("DNS解析失败（{} 无法解析），请检查网络或代理设置: {}", AGENT_HOST, e)
            } else if err_str.contains("timed out") || err_str.contains("timeout") {
                format!("连接超时（{} 10秒内未响应），请检查网络连通性: {}", AGENT_HOST, e)
            } else if err_str.contains("tls") || err_str.contains("certificate") || err_str.contains("ssl") {
                format!("TLS证书验证失败: {}", e)
            } else {
                format!("传输错误: {}", e)
            };
            crate::fs_utils::log_upstream_response_detail("trae_chat", 502, &detail);
            Err((502, detail, None))
        }
    }
}

/// cloud_agent 上游请求（issue #277 双模式，2026-12-23 决策重构）：
/// **明文优先 + 探路结果进程内缓存直达**（用户指定）：
/// 1. 决策缓存命中（`resolve_transport_mode` 返回 Some）：直接按缓存形态发送，
///    不做任何验证——明文直达 / 加密直达（熔断态下仍降明文）；
/// 2. 缓存未命中（进程首个请求）：先发明文探路——
///    - 明文被上游加密层拒绝（明文形态必 400 base64 decode failed）→ 切加密
///      重发一次（key 优先级：手动 > 环境变量 > 内置参考常量），成功后回写
///      缓存，后续请求加密直达；
///    - 明文通过 → 回写明文缓存，后续请求明文直达；
/// 3. 加密直达被加密层拒绝（key 失效/上游换版）：清除决策缓存 + 熔断计数，
///    本请求明文兜底重发，下一请求重新探路（明文通过则切回明文缓存）。
/// 非加密层错误（8000001/429/5xx）任何形态下都不降级不缓存，保持既有
/// 重试/冷却语义。
fn make_upstream_request(
    jwt: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
    data_dir: &std::path::Path,
    body: &[u8],
) -> Result<(Box<dyn Read + Send>, String), (u16, String, Option<u64>)> {
    let url = format!("{}{}", AGENT_HOST, super::trae_agent::EP_AGENT_TASK);
    let referer = format!("{}{}", REFERER_BASE, super::trae_agent::EP_AGENT_TASK);
    let trace_id = format!(
        "00-{}-{}-01",
        uuid_like_id(),
        uuid_like_id()
    );
    let request_id = format!("req_{}", uuid_like_id());
    let agent = streaming_agent();

    // 决策缓存命中：直达（不做任何验证）
    if let Some(mode) = super::trae_agent::resolve_transport_mode(data_dir) {
        return match mode {
            super::trae_agent::TransportMode::Encrypted(key, source, key_hex) => {
                // 熔断打开：缓存态下的保险丝——该 key 连续加密层失败达阈值时
                // 降明文直达（正常失败路径会瀑布换级，熔断只兜异常态）。
                // 审查修复（F）：不再直接发明文——先解析跳过熔断态 key 的下一级
                // 有效 key（resolve_active_encryption_key 天然跳过全部熔断态，
                // 含当前 key），解析出则走 send_encrypted 正常路径（内部含瀑布
                // 换级/明文兜底，且不回调 make_upstream_request，无递归环）；
                // 全部级均熔断时才保持明文直发
                if super::trae_agent::encryption_breaker_open(&key_hex) {
                    match super::trae_agent::resolve_active_encryption_key(data_dir) {
                        Some((key, source, key_hex)) => {
                            return send_encrypted(
                                &agent, &url, &referer, &trace_id, &request_id, jwt, uid,
                                device_id, machine_id, data_dir, body, &key, &source, &key_hex,
                            );
                        }
                        None => {
                            crate::fs_utils::app_log_once(data_dir, &format!(
                                "agent-v3 加密通道连续失败已熔断（key 来源 {}），本进程直接走明文；更新 key 后自动恢复加密",
                                source.as_str()
                            ));
                            let req = agent_request_builder(
                                &agent, &url, &referer, &trace_id, &request_id, jwt, uid, device_id, machine_id,
                            );
                            return send_agent_request(req, body, trace_id.get(..16).unwrap_or(&trace_id), &request_id, "plaintext-breaker");
                        }
                    }
                }
                send_encrypted(
                    &agent, &url, &referer, &trace_id, &request_id, jwt, uid, device_id,
                    machine_id, data_dir, body, &key, &source, &key_hex,
                )
            }
            super::trae_agent::TransportMode::Plaintext(reason) => {
                // 明文缓存直达；被上游加密层拒绝（上游策略变更开始要求加密）→
                // 置位加密必需标志 + 清明文缓存，转加密瀑布重发
                crate::fs_utils::app_log_once(data_dir, &format!("agent-v3 明文模式：{reason}"));
                let req = agent_request_builder(
                    &agent, &url, &referer, &trace_id, &request_id, jwt, uid, device_id, machine_id,
                );
                match send_agent_request(req, body, trace_id.get(..16).unwrap_or(&trace_id), &request_id, "plaintext") {
                    Ok(v) => Ok(v),
                    Err((code, err_body, retry_after)) => {
                        if super::trae_agent::is_encryption_layer_failure(&err_body) {
                            super::trae_agent::set_encryption_required(true);
                            super::trae_agent::set_transport_decision(None);
                            crate::fs_utils::app_log(
                                data_dir,
                                &format!(
                                    "agent-v3 明文直达被上游加密层拒绝（HTTP {code}，上游策略变更），切换加密通道重发"
                                ),
                            );
                            // 活跃 key 解析（跳过熔断态）：熔断 key 再试必败，直接
                            // 从下一级开始；全部级均熔断时上抛原错误（下一请求由
                            // 探路守卫收敛为明文直发）
                            match super::trae_agent::resolve_active_encryption_key(data_dir) {
                                Some((key, source, key_hex)) => send_encrypted(
                                    &agent, &url, &referer, &trace_id, &request_id, jwt, uid,
                                    device_id, machine_id, data_dir, body, &key, &source, &key_hex,
                                ),
                                None => Err((code, err_body, retry_after)),
                            }
                        } else {
                            Err((code, err_body, retry_after))
                        }
                    }
                }
            }
        };
    }

    // 决策缓存未命中：明文探路（用户指定明文优先）。ENCRYPTION_REQUIRED 置位时
    // resolve_transport_mode 应返回加密形态，落到此处 = 已确认上游要求加密但
    // 全部 key 均处于熔断态（resolve_active_encryption_key 返回 None）——
    // 明文直发一次即返回，不进加密瀑布：否则每请求「明文探路 + 全级加密 +
    // 明文兜底」最多 6 次上游尝试且永不收敛（审查修复：熔断稳态收敛，
    // 更新有效 key 后自动恢复加密）
    if super::trae_agent::encryption_required() {
        crate::fs_utils::app_log_once(
            data_dir,
            "agent-v3 已确认上游要求加密但全部 key 均熔断，本请求明文直发（更新有效 key 后自动恢复加密）",
        );
        let req = agent_request_builder(
            &agent, &url, &referer, &trace_id, &request_id, jwt, uid, device_id, machine_id,
        );
        return send_agent_request(req, body, trace_id.get(..16).unwrap_or(&trace_id), &request_id, "plaintext-nokey");
    }
    let req = agent_request_builder(
        &agent, &url, &referer, &trace_id, &request_id, jwt, uid, device_id, machine_id,
    );
    match send_agent_request(req, body, trace_id.get(..16).unwrap_or(&trace_id), &request_id, "plaintext-probe") {
        Ok(v) => {
            // 明文探路通过：记忆明文直达，后续请求免验证
            super::trae_agent::set_transport_decision(Some(None));
            crate::fs_utils::app_log(
                data_dir,
                "agent-v3 明文探路通过，已记忆明文直达（后续请求不再逐次验证）",
            );
            Ok(v)
        }
        Err((code, err_body, retry_after)) => {
            // 明文被上游加密层拒绝（上游要求加密）：置位加密必需标志（后续请求
            // 跳过明文探路）+ 切加密瀑布重发并回写缓存
            if super::trae_agent::is_encryption_layer_failure(&err_body) {
                super::trae_agent::set_encryption_required(true);
                // 活跃 key 解析（跳过熔断态 key）：明文已被证明拒绝，熔断 key 再试
                // 必败；全部级均熔断时直接上抛原错误（不进瀑布做无谓的明文兜底）
                let Some((key, source, key_hex)) = super::trae_agent::resolve_active_encryption_key(data_dir) else {
                    return Err((code, err_body, retry_after));
                };
                crate::fs_utils::app_log(
                    data_dir,
                    &format!(
                        "agent-v3 明文探路被上游加密层拒绝（HTTP {code}），已置位加密必需，切换加密通道重发（key 来源 {}）",
                        source.as_str()
                    ),
                );
                let result = send_encrypted(
                    &agent, &url, &referer, &trace_id, &request_id, jwt, uid, device_id,
                    machine_id, data_dir, body, &key, &source, &key_hex,
                );
                // 加密探路通过的决策缓存回写已移入 send_encrypted（审查修复 B）：
                // Ok 也可能是「全级 key 均被拒后的明文兜底成功」，调用方不得据此
                // 把刚被拒的 key_hex 写进决策缓存（缓存中毒）。此处仅在缓存确认
                // 为加密决策（Some(Some(hex))）时打探路通过日志；明文兜底成功时
                // 缓存保持 None，不打加密日志、不写加密决策
                if let Some(Some(effective_hex)) = super::trae_agent::transport_decision_cached() {
                    crate::fs_utils::app_log(
                        data_dir,
                        &format!(
                            "agent-v3 加密通道探路通过（key {}），已记忆加密直达（后续请求不再逐次验证）",
                            super::trae_agent::key_masked(&effective_hex)
                        ),
                    );
                }
                result
            } else {
                // 非加密层错误（网络/429/5xx/业务码）：不缓存不降级，保持既有语义
                Err((code, err_body, retry_after))
            }
        }
    }
}

/// 加密发送 + 加密层拒绝处置（决策缓存命中直达 / 明文探路切加密共用）：
/// 加密层拒绝 → **key 瀑布换级重试**（跳过已失败 hex，手动 → 环境变量 → 自动
/// 提取 → 内置参考常量，最多再试三级）+ 清决策缓存 + 熔断计数；全部级失败或
/// 加密内部失败 → 本请求明文兜底重发；非加密层错误原样上抛
#[allow(clippy::too_many_arguments)]
fn send_encrypted(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    trace_id: &str,
    request_id: &str,
    jwt: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
    data_dir: &std::path::Path,
    body: &[u8],
    key: &[u8; 32],
    source: &super::trae_agent::KeySource,
    key_hex: &str,
) -> Result<(Box<dyn Read + Send>, String), (u16, String, Option<u64>)> {
    let mut cur_key = *key;
    let mut cur_source = *source;
    let mut cur_hex = key_hex.to_string();
    let mut failed_hexes: Vec<String> = Vec::new();
    loop {
        let enc = match super::trae_agent::encrypt_body(&cur_key, body) {
            Ok(e) => e,
            // 加密内部失败（系统时钟异常等极端形态）：明文不依赖时间戳，兜底明文
            Err(e) => {
                crate::fs_utils::app_log(
                    data_dir,
                    &format!("agent-v3 请求体加密失败（{e}），明文兜底重发"),
                );
                let req = agent_request_builder(agent, url, referer, trace_id, request_id, jwt, uid, device_id, machine_id);
                return send_agent_request(req, body, trace_id.get(..16).unwrap_or(trace_id), request_id, "plaintext-fallback");
            }
        };
        let req = agent_request_builder(agent, url, referer, trace_id, request_id, jwt, uid, device_id, machine_id)
            .set("x-request-pin", &enc.pin)
            .set("x-requested-at", &enc.requested_at)
            .set("x-requested-at-ms", &enc.requested_at_ms);
        match send_agent_request(
            req,
            enc.body_b64.as_bytes(),
            trace_id.get(..16).unwrap_or(trace_id),
            request_id,
            &format!("encrypted({})", cur_source.as_str()),
        ) {
            Ok(v) => {
                // 加密成功：复位连续失败计数
                super::trae_agent::note_encryption_success(&cur_hex);
                // 加密级成功即回写决策缓存（审查修复 B）：调用方无法区分
                // 「加密成功」与「全级失败后的明文兜底成功」（两者都返回 Ok），
                // 决策写入必须在此完成——cur_hex 是本次请求内瀑布真正验证通过
                // 的 key；下方两处 plaintext-fallback 路径不回写加密决策
                super::trae_agent::set_transport_decision(Some(Some(cur_hex.clone())));
                return Ok(v);
            }
            Err((code, err_body, retry_after)) => {
                if !super::trae_agent::is_encryption_layer_failure(&err_body) {
                    return Err((code, err_body, retry_after));
                }
                // 当前级 key 被加密层拒绝：记录失败 + 熔断计数 + 清决策缓存
                // （缓存可能记着别的形态/旧 key，统一失效重新决策）
                super::trae_agent::set_transport_decision(None);
                let tripped = super::trae_agent::note_encryption_failure(&cur_hex);
                crate::fs_utils::app_log(
                    data_dir,
                    &format!(
                        "agent-v3 加密通道被上游加密层拒绝（HTTP {code}，key 来源 {}），清除传输决策缓存{}",
                        cur_source.as_str(),
                        if tripped {
                            "；该 key 连续失败已达熔断阈值"
                        } else {
                            ""
                        }
                    ),
                );
                failed_hexes.push(cur_hex.clone());
                match super::trae_agent::resolve_encryption_key_skipping(data_dir, &failed_hexes) {
                    Some((next_key, next_source, next_hex)) => {
                        // 换下一级 key 重试（瀑布，本请求内完成不拖到下请求）
                        crate::fs_utils::app_log(
                            data_dir,
                            &format!(
                                "agent-v3 加密 key 瀑布换级重试：{} → {}",
                                cur_source.as_str(),
                                next_source.as_str()
                            ),
                        );
                        cur_key = next_key;
                        cur_source = next_source;
                        cur_hex = next_hex;
                    }
                    None => {
                        // 全部级（含内置常量）都已失败：明文兜底，不缓存任何形态
                        //（下一请求重探路；若上游其实只认新 key，用户配置后生效）。
                        // 兜底明文自身的失败原样上抛（其错误形态对调用方更有诊断价值）
                        crate::fs_utils::app_log(
                            data_dir,
                            "agent-v3 加密 key 全部级已被上游加密层拒绝，明文兜底重发（下一请求重新探路）",
                        );
                        let req2 = agent_request_builder(agent, url, referer, trace_id, request_id, jwt, uid, device_id, machine_id);
                        return send_agent_request(req2, body, trace_id.get(..16).unwrap_or(trace_id), request_id, "plaintext-fallback");
                    }
                }
            }
        }
    }
}

// ==================== Helpers ====================

/// 空 message 兜底（issue #71）：上游错误体可能提取不到 message（如本地代理
/// 劫持 127.0.0.1 回环流量后返回的空体），透传空串会让客户端只看到
/// {"message":""}，缺乏诊断价值；统一回填含状态码的提示文案
pub(crate) fn msg_or_fallback(msg: &str, status: u16) -> Cow<'_, str> {
    if !msg.trim().is_empty() {
        return Cow::Borrowed(msg);
    }
    Cow::Owned(format!(
        "上游服务返回 {status} 但未提供错误详情：常见于网络波动、上游服务异常，或本地全局代理（Clash 等）劫持 127.0.0.1 回环流量；请检查网络与代理设置，详见应用运行日志"
    ))
}

/// 流式错误 message 兜底（issue #71）：code 可能是 HTTP 状态码也可能是业务码
/// （如 6004，或缺失时兜底的 0）；非 HTTP 语义时不冒充状态码，文案与
/// error.code 字段保持一致，避免客户端按 message 误判上游状态
pub(crate) fn stream_msg_or_fallback(msg: &str, code: i64) -> Cow<'_, str> {
    if !msg.trim().is_empty() {
        return Cow::Borrowed(msg);
    }
    if (100..=599).contains(&code) {
        return msg_or_fallback(msg, code as u16);
    }
    Cow::Owned(format!(
        "上游返回错误码 {code} 但未提供错误详情：常见于网络波动、上游服务异常，或本地全局代理（Clash 等）劫持 127.0.0.1 回环流量；请检查网络与代理设置，详见应用运行日志"
    ))
}

/// OpenAI 错误响应格式（指定 error.type，供 context_length_exceeded 等请求级错误复用）
pub(crate) fn openai_error_typed(
    status: StatusCode,
    err_type: &str,
    code: &str,
    msg: &str,
) -> Response {
    let msg = msg_or_fallback(msg, status.as_u16());
    let body = json!({
        "error": {
            "message": msg,
            "type": err_type,
            "code": code,
        }
    });
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("{\"error\":{\"message\":\"internal error\"}}"))
                .unwrap()
        })
}

/// OpenAI 错误响应格式（wb_route 复用）
pub(crate) fn openai_error(status: StatusCode, code: &str, msg: &str) -> Response {
    openai_error_typed(status, "api_error", code, msg)
}

/// T6a：上下文长度超限非流式 HTTP 400 统一构造——OpenAI/Responses 家族返回
/// `code="context_length_exceeded", type="invalid_request_error"`，Anthropic 返回
/// `error.type="invalid_request_error"`
fn context_length_http_response(proto: Protocol, msg: &str) -> Response {
    match proto {
        Protocol::OpenAi | Protocol::OpenAiText | Protocol::Responses => openai_error_typed(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "context_length_exceeded",
            msg,
        ),
        Protocol::Anthropic => {
            anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", msg)
        }
    }
}

/// Anthropic 错误响应格式：{"type":"error","error":{"type","message"}}（wb_route 复用）
pub(crate) fn anthropic_error(status: StatusCode, err_type: &str, msg: &str) -> Response {
    let msg = msg_or_fallback(msg, status.as_u16());
    let body = json!({
        "type": "error",
        "error": {
            "type": err_type,
            "message": msg,
        }
    });
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("{\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"internal error\"}}"))
                .unwrap()
        })
}

/// 统一流式错误帧下发核心（可指定 `error.type`，供 `invalid_request_error` 等
/// 请求级错误与默认 `api_error` 共享三协议收尾逻辑）
pub(crate) fn send_stream_error_typed(
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    proto: Protocol,
    model: &str,
    err_type: &str,
    // 数字 HTTP 状态码（400/上游 status）或字符串业务码（no_healthy_account /
    // context_length_exceeded）——OpenAI 臂按原值透传不变形
    code: serde_json::Value,
    msg: &str,
) {
    // 空 message 兜底（issue #71）：字符串业务码无数字语义，仅用于空 message
    // 的等级兜底（耗尽出口文案由 exhaust_message 构造、恒非空，不触达此兜底）
    let msg = stream_msg_or_fallback(msg, code.as_i64().unwrap_or(0));
    match proto {
        Protocol::Anthropic => {
            let err = json!({"type":"error","error":{"type":err_type,"message":msg}});
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                "event: error\ndata: {}\n\n",
                err
            ))));
            // Anthropic 流尾合成收口（docker 审查 #2 同族）：仅 error 事件对
            // Anthropic 客户端而言流未终止，等待收口的实现会挂死到客户端超时。
            // 只补 message_stop 不发 message_delta——delta.stop_reason 无「错误」
            // 官方枚举值（end_turn/max_tokens/stop_sequence/tool_use/refusal/
            // pause_turn），合成值会被严格 SDK 拒验；event:error 已让 SDK 进入
            // 错误分支，message_stop 仅负责终止流
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(concat!(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ))));
        }
        Protocol::Responses => {
            // 取号失败/无健康账号等错误 → response.failed（Responses 无 [DONE] 帧）。
            // 复用 responses_object 骨架保证字段集完整——openai 官方 SDK Response
            // 模型对 created_at/model/parallel_tool_calls/tool_choice/tools 等有
            // 必读要求（缺字段整帧反序列化失败被吞为连接错误，根因与 #73 同族）。
            // model 缺省 ""：通用入口无模型上下文（字段在位即可通过 SDK 校验），
            // 有模型上下文的调用方（wb 路径）经 send_stream_error_wb 传入真值
            let ts = now_ts();
            let mut resp = super::wb_sse::responses_object(
                &format!("resp_{}", ts),
                model,
                "failed",
                vec![],
                None,
            );
            resp["error"] = json!({
                "code": code.as_str().map(str::to_string).unwrap_or_else(|| code.to_string()),
                "message": msg
            });
            let body = json!({"type": "response.failed", "response": resp});
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                "event: response.failed\ndata: {}\n\n",
                body
            ))));
        }
        _ => {
            // usage 门注释（审查 #2 同族）：本错误帧刻意不带 usage——错误帧的
            // usage 不是记账信号；计费链路只在流成功收口时聚合入账
            let body = json!({"error": { "message": msg, "type": err_type, "code": code }});
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!("data: {}\n\n", body))));
            let _ = tx.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
        }
    }
}

/// 流式错误统一下发：sse 层在流未开始时不透传错误（留待重试决策），
/// 由此处按客户端协议格式化错误事件并收尾
/// 统一流式错误帧下发核心（审查 #2 收敛：wb_route::send_stream_error_wb 与
/// qoder_route::send_stream_error(_named) 均委托此实现，三池形态一致）
pub(crate) fn send_stream_error_full(
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    proto: Protocol,
    model: &str,
    code: serde_json::Value,
    msg: &str,
) {
    send_stream_error_typed(tx, proto, model, "api_error", code, msg);
}

/// 流式错误帧下发（数字 code 便捷入口； Responses/Anthropic 收口加固统一在
/// send_stream_error_full——custom_route/Trae/qoder 入口共用）
pub(crate) fn send_stream_error(
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    proto: Protocol,
    code: i64,
    msg: &str,
) {
    send_stream_error_full(tx, proto, "", json!(code), msg);
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// uuid_like_id 进程内单调序号（issue #314 移植）：原实现仅取系统时钟，Windows
/// 时钟粒度下同一 tick 连续调用会产出完全相同的 trace/request id，进而使派生的
/// x-helios/x-medusa 准入头重复；叠加原子计数器——同 tick 内严格唯一，跨 tick
/// 碰撞概率实际可忽略
static UUID_LIKE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 生成类似 UUID 的十六进制字符串，用于 trace-id 等请求头
fn uuid_like_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let nanos = now.as_nanos() as u64;
    let seq = UUID_LIKE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let seed = nanos
        .wrapping_mul(0x517cc1b727220a95)
        .wrapping_add(seq.wrapping_mul(0x9e3779b97f4a7c15));
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&seed.to_le_bytes());
    buf[8..16].copy_from_slice(&(seed.wrapping_add(0x9e3779b97f4a7c15)).to_le_bytes());
    buf.iter().map(|b| format!("{:02x}", b)).collect()
}

fn safe_slice(s: &str, n: usize) -> &str {
    // P2 修复6：沿字符边界向前找 <=n 的最大可截断点。原实现非字符边界时
    // 回退返回整串（可能超长），且字节切片 &s[..n] 在多字节字符中间会 panic
    // （上游错误 JSON 常含中文）；现保证输出永不超过 n 字节且不 panic
    if n >= s.len() {
        return s;
    }
    let mut cut = 0;
    for (i, _) in s.char_indices().take_while(|(i, _)| *i <= n) {
        cut = i;
    }
    &s[..cut]
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== Trae U002 准入头（issue #314） ====================

    /// issue #314 回归：X-Helios / X-Medusa 准入头值派生——2026-12-26 上游对
    /// create_agent_task 增加请求准入校验，缺任一头即 403 4011 access_rejected
    /// [U002]（外部实证任意非空值可通过）；短 trace 形态不得切片越界 panic
    #[test]
    fn access_admission_headers_derived_from_trace() {
        let trace = "00-0123456789abcdef0123456789abcdef-0123456789abcdef0123456789abcdef-01";
        let req = "req_abc123";
        let h = helios_header_value(trace);
        let m = medusa_header_value(req);
        assert!(!h.is_empty() && h.contains(trace), "X-Helios 值含 trace id");
        assert!(!m.is_empty() && m.contains(req), "X-Medusa 值含 request id");
        assert!(h.starts_with("1:"), "X-Helios 形态 1:<trace>");
        assert!(m.starts_with('m'), "X-Medusa 形态 m<request>");

        // 装配面断言：agent_request_builder 必须真实设置两准入头，且与 trace/request id 一致
        //（仅构造 ureq::Request 不发送，无网络请求）
        let agent = ureq::AgentBuilder::new().build();
        let r = agent_request_builder(
            &agent,
            "https://example.invalid/api/agent/v3/create_agent_task",
            "https://example.invalid",
            trace,
            req,
            "jwt",
            "uid",
            "dev",
            "mach",
        );
        assert_eq!(r.header("x-helios"), Some(h.as_str()));
        assert_eq!(r.header("x-medusa"), Some(m.as_str()));
        assert_eq!(r.header("x-tt-trace-id"), Some(trace));
        assert_eq!(r.header("x-request-id"), Some(req));
        assert_eq!(r.header("x-custom-trace-id"), Some(&trace[..16]));
        // 短 trace 形态亦不得触发切片越界 panic（安全切片回退整串）
        let short = agent_request_builder(
            &agent,
            "https://example.invalid/api/agent/v3/create_agent_task",
            "https://example.invalid",
            "00-short",
            req,
            "jwt",
            "uid",
            "dev",
            "mach",
        );
        assert_eq!(short.header("x-helios"), Some("1:00-short"));
        assert_eq!(short.header("x-medusa"), Some("mreq_abc123"));
        assert_eq!(short.header("x-custom-trace-id"), Some("00-short"));
        assert!(short
            .header("x-flow-traceparent")
            .is_some_and(|v| v.starts_with("04-00-short-")));
    }

    /// issue #314 回归：uuid_like_id 原子序数混入——同 tick 连续调用不重复
    #[test]
    fn uuid_like_id_unique_within_same_tick() {
        let a = uuid_like_id();
        let b = uuid_like_id();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "相邻调用不得因时钟粒度产生重复 trace/request id");
    }

    // ==================== Trae 模型多模态门控（审查修复 C） ====================

    fn mo(id: &str, img: Option<bool>) -> crate::api_server::models_sync::ModelOption {
        crate::api_server::models_sync::ModelOption {
            id: id.to_string(),
            label: id.to_string(),
            rate: None,
            context_length: None,
            context_length_max: None,
            efforts: Vec::new(),
            supports_image: img,
            function: String::new(),
        }
    }

    /// trae_model_supports_images：Some(true)/Some(false)/None/目录无该模型
    /// 四态 + canonical 大小写空白宽容 + [1m] 后缀剥离兜底
    #[test]
    fn trae_model_supports_images_lookup() {
        let models = vec![
            mo("GLM-5.3", Some(true)),
            mo("doubao-code", Some(false)),
            mo("no-mark", None),
        ];
        // Some(true)：目录显式声明支持
        assert_eq!(trae_model_supports_images(&models, "glm-5.3"), Some(true));
        // 大小写/空白宽容（unified_catalog::canonical_id 口径）
        assert_eq!(trae_model_supports_images(&models, "  GLM-5.3 "), Some(true));
        // Some(false)：目录显式声明不支持
        assert_eq!(trae_model_supports_images(&models, "Doubao-Code"), Some(false));
        // 字段未同步（None）与目录无该模型（None）不可区分、均拒绝
        assert_eq!(trae_model_supports_images(&models, "no-mark"), None);
        assert_eq!(trae_model_supports_images(&models, "unknown-model"), None);
        // Claude Code [1m] 标记剥离兜底
        assert_eq!(trae_model_supports_images(&models, "glm-5.3[1m]"), Some(true));
        // 空目录：一律 None
        assert_eq!(trae_model_supports_images(&[], "glm-5.3"), None);
    }

    // ==================== 工具别名改写时机前移（issue #150 隐匿缺口，审查修复 M） ====================

    /// 历史轮 assistant tool_calls 原名必须在扁平化 prompt 中被改写为别名：
    /// 改写前移到 prepare 之前对原始 OpenAI 体执行（声明 + tool_choice 回指 +
    /// 历史轮 tool_calls[].function.name 一次改齐）——原名不得在 prepare 产物
    /// （mcp_tool_list 声明 + 会话历史文本）中泄漏；逆映射含别名→原名
    #[test]
    fn tool_alias_forward_rewrites_history_tool_calls_before_prepare() {
        let body = serde_json::json!({
            "model": "glm-5.3",
            "messages": [
                {"role": "user", "content": "help"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function",
                     "function": {"name": "list_project_files", "arguments": "{\"path\":\".\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "ok"}
            ],
            "tools": [{"type": "function", "function": {
                "name": "list_project_files", "description": "list files",
                "parameters": {"type": "object", "properties": {}}
            }}],
            "tool_choice": "auto"
        });
        let mut body_vec = serde_json::to_vec(&body).unwrap();
        let rules = vec![("list_project_files".to_string(), "tool_a".to_string())];
        let reverse = crate::api_server::wb_payload::apply_tool_alias_forward(&mut body_vec, &rules);
        assert!(reverse.is_some(), "别名改写必须命中");
        // prepare 全链（与 stream_chat 消费改写后 body 同口径）
        let converted = crate::api_server::payload::prepare_llm_chat_body(
            &body_vec, "glm-5.3", "uid", "dev", "mach",
            &[], false, &[], 0, false,
        );
        let s = String::from_utf8_lossy(&converted).to_string();
        assert!(s.contains("tool_a"), "声明与历史轮扁平化文本均应使用别名: {s}");
        assert!(
            !s.contains("list_project_files"),
            "客户端原名不得在扁平化 prompt/工具声明中泄漏（别名隐匿语义缺口）: {s}"
        );
        assert_eq!(
            reverse.unwrap().get("tool_a").map(String::as_str),
            Some("list_project_files"),
            "逆映射别名→原名供响应侧回改"
        );
    }

    // ==================== 模型锁 header 解析（issue #239） ====================

    #[test]
    fn header_model_lock_accepts_1_and_true_case_insensitive() {
        let mk = |v: &str| {
            let mut h = axum::http::HeaderMap::new();
            h.insert(
                "x-aiwork-model-lock",
                axum::http::HeaderValue::from_str(v).unwrap(),
            );
            h
        };
        // 1 / true / 大小写混合 / 带空白均锁定
        for v in ["1", "true", "TRUE", "True", " 1 ", " true "] {
            assert!(header_model_lock(&mk(v)), "value `{}` 应判锁定", v);
        }
        // 缺失 / 非 1|true 值 / 非 UTF-8 值不锁定
        assert!(!header_model_lock(&axum::http::HeaderMap::new()));
        for v in ["0", "false", "yes", "on", ""] {
            assert!(!header_model_lock(&mk(v)), "value `{}` 不应判锁定", v);
        }
    }

    // ==================== issue #239 批次审查：responses 降级候选 Intl 收录过滤 ====================

    /// 与 dispatch t38/t38a 同口径的 /v1/responses 路径回归锁定：国际档开启 +
    /// 双收录模型（glm-5.3 ∈ CN∩Intl，内置目录回退）时，resolve_wb_target 的
    /// 降级候选须限 CN∩Intl 交集——wb 关 + intl 开时该请求整发 buddy-ai 池，
    /// 仅 CN 收录的 hy4-preview 发往国际上游模型不存在。model_lock=true 时
    /// 跳过降级刚性透传（fb2e0042 逃生口）
    #[test]
    fn resolve_wb_target_bg_downgrade_intl_filter_and_model_lock() {
        let f = wl_fixture("t239wb");
        f.state
            .wb_bg_downgrade
            .store(true, std::sync::atomic::Ordering::Relaxed);
        f.state
            .buddy_ai_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        unified_catalog::save_whitelist(&f.dir, &[]).unwrap();
        let bg = serde_json::json!({"model": "glm-5.3", "max_tokens": 16,
               "messages": [{"role": "user", "content": "生成标题"}]});
        let r = resolve_wb_target(&f.state, "glm-5.3", &bg, false).expect("CN 目录命中");
        assert_eq!(
            r.0, "hy3",
            "国际档开启 + 双收录 → 降级候选限 CN∩Intl 交集（hy4-preview 仅 CN 收录被排除）"
        );
        // 模型锁逃生口：true → 跳过降级，指定模型刚性透传
        let r = resolve_wb_target(&f.state, "glm-5.3", &bg, true).expect("CN 目录命中");
        assert_eq!(r.0, "glm-5.3", "model_lock → 跳过后台任务降级");
    }

    // ==================== 空 message 兜底（issue #71） ====================

    #[test]
    fn msg_or_fallback_keeps_non_empty_message() {
        assert_eq!(
            msg_or_fallback("upstream code=6004 msg=限额", 502),
            "upstream code=6004 msg=限额"
        );
        assert_eq!(msg_or_fallback("  x  ", 500), "  x  ");
    }

    #[test]
    fn msg_or_fallback_backfills_blank_message_with_status_hint() {
        for blank in ["", " ", "\n\t"] {
            let m = msg_or_fallback(blank, 502);
            assert!(m.contains("502"), "{m}");
            assert!(m.contains("127.0.0.1"), "{m}");
        }
    }

    #[test]
    fn stream_msg_or_fallback_maps_http_and_business_codes() {
        // HTTP 语义 code（含边界 100/599）：沿用状态码文案，与 code 字段一致
        for code in [100_i64, 404, 502, 599] {
            let m = stream_msg_or_fallback("", code);
            assert!(m.contains("上游服务返回"), "code={code}: {m}");
            assert!(m.contains(&code.to_string()), "code={code}: {m}");
        }
        // 业务码/缺失（0）/越界（99、600）/负数/超大 i64：按错误码提示，不冒充状态码
        for code in [0_i64, 99, 600, 6004, -9901, i64::MAX] {
            let m = stream_msg_or_fallback("", code);
            assert!(m.contains("错误码"), "code={code}: {m}");
            assert!(m.contains(&code.to_string()), "code={code}: {m}");
        }
        // 非空 msg 一律原样透传（不 trim 保留原文）
        assert_eq!(stream_msg_or_fallback("  x  ", 6004), "  x  ");
    }

    // ==================== 轮换耗尽收尾文案：指纹拦截 vs 账号池耗尽 ====================

    #[test]
    fn exhaust_message_empty_hits_indicates_fingerprint_block() {
        // 空完成主导：明示指纹拦截语义（账号/模型无关），带清洗规则表提示与健康计数
        let (msg, tag) = exhaust_message("trae", 3, 3, 4, 0);
        assert!(msg.contains("channel fingerprint block suspected"), "{msg}");
        assert!(msg.contains("3 empty completion(s) across 3 rotated accounts"), "{msg}");
        assert!(msg.contains("healthy=4"), "{msg}");
        assert!(msg.contains("wb_template_map.json"), "{msg}");
        // issue #150：指路文案同步包含「关工具可绕过」
        assert!(msg.contains("disabling agent tools"), "{msg}");
        assert_eq!(tag, "CHANNEL_FINGERPRINT_BLOCK");
    }

    #[test]
    fn exhaust_message_no_empty_hits_keeps_original() {
        // 无空完成（401/429/5xx 等真实不健康）：维持原文案，避免误导
        let (msg, tag) = exhaust_message("trae", 0, 3, 0, 0);
        assert_eq!(msg, "no healthy account available");
        assert_eq!(tag, "NO_HEALTHY_ACCOUNT");
    }

    #[test]
    fn exhaust_message_single_empty_hit_keeps_original() {
        // issue #130 防误报：单号轮换 + 1 次空完成（样本不足）不宣判指纹拦截，
        // 上游瞬时抖动同样返回空完成，"switching won't help" 会误导排障方向
        let (msg, tag) = exhaust_message("trae", 1, 1, 3, 0);
        assert_eq!(msg, "no healthy account available");
        assert_eq!(tag, "NO_HEALTHY_ACCOUNT");
    }

    #[test]
    fn exhaust_message_minority_empty_hits_keeps_original() {
        // 混合失败：仅 1 次空完成 + 其余限流/5xx，空完成非主导 → 不宣判指纹拦截，
        // 避免 "switching won't help" 误导排障方向（限流等待冷却即可自愈）
        let (msg, tag) = exhaust_message("trae", 1, 10, 2, 0);
        assert_eq!(msg, "no healthy account available");
        assert_eq!(tag, "NO_HEALTHY_ACCOUNT");
    }

    #[test]
    fn exhaust_message_majority_empty_hits_indicates_fingerprint_block() {
        // 过半轮换账号返回空完成（6/10）→ 判定指纹拦截主导
        let (msg, tag) = exhaust_message("trae", 6, 10, 2, 0);
        assert!(msg.contains("channel fingerprint block suspected"), "{msg}");
        assert_eq!(tag, "CHANNEL_FINGERPRINT_BLOCK");
    }

    #[test]
    fn exhaust_message_transport_cut_only_does_not_blame_accounts() {
        let (msg, tag) = exhaust_message_with_transport_cut("trae", 0, 3, 5, 0, 3);
        assert!(msg.contains("transport cut suspected"), "{msg}");
        assert!(msg.contains("3 transport cut(s) across 3 rotated accounts"), "{msg}");
        assert!(!msg.contains("no healthy account available"), "{msg}");
        assert_eq!(tag, "TRANSPORT_CUT");
    }

    #[test]
    fn exhaust_message_transport_cut_mixed_appends_note() {
        // 空完成主导仍保留原归因，但必须补充 cut 计数，不能让网络掐断从诊断中消失
        let (msg, tag) = exhaust_message_with_transport_cut("trae", 3, 3, 4, 0, 1);
        assert!(msg.contains("channel fingerprint block suspected"), "{msg}");
        assert!(msg.contains("1 transport cut(s) across 3 rotated accounts"), "{msg}");
        assert_eq!(tag, "CHANNEL_FINGERPRINT_BLOCK");

        // 积分硬冷却分支同样补注，避免把 cut 混入账号归因
        let (msg_credit, tag_credit) = exhaust_message_with_transport_cut("trae", 0, 3, 0, 2, 1);
        assert!(msg_credit.contains("credit exhausted on 2 account(s)"), "{msg_credit}");
        assert!(msg_credit.contains("1 transport cut(s) across 3 rotated accounts"), "{msg_credit}");
        assert_eq!(tag_credit, "NO_HEALTHY_ACCOUNT_CREDIT");
    }

    #[test]
    fn exhaust_message_without_transport_cut_keeps_legacy_text() {
        let (msg, tag) = exhaust_message_with_transport_cut("trae", 0, 3, 0, 0, 0);
        assert_eq!(msg, "no healthy account available");
        assert_eq!(tag, "NO_HEALTHY_ACCOUNT");
    }

    #[test]
    fn exhaust_message_hard_credit_carries_0400_reset_hint() {
        // issue #156：无空完成但存在积分耗尽硬冷却账号 → 消息携带冷却原因与
        // 次日 04:00 恢复语义，客户端可见「积分耗尽 04:00 重置」而非裸 no healthy
        let (msg, tag) = exhaust_message("trae", 0, 3, 0, 2);
        assert!(msg.contains("no healthy account available"), "{msg}");
        assert!(msg.contains("credit exhausted on 2 account(s)"), "{msg}");
        assert!(msg.contains("next 04:00"), "{msg}");
        assert_eq!(tag, "NO_HEALTHY_ACCOUNT_CREDIT");
        // 混合失败诚实语境：轮换过其他账号（如 401 软熔断）时补充 further note，
        // 避免把其他失败也归因于积分耗尽
        let (msg_mix, _) = exhaust_message("trae", 0, 1, 0, 2);
        assert!(msg_mix.contains("credit exhausted on 2 account(s)"), "{msg_mix}");
        assert!(msg_mix.contains("1 further account(s) also failed this rotation"), "{msg_mix}");
        // 指纹拦截主导优先级高于积分耗尽提示（指纹拦截与账号无关，积分提示会误导）
        let (msg_fp, tag_fp) = exhaust_message("trae", 6, 10, 2, 2);
        assert!(msg_fp.contains("channel fingerprint block suspected"), "{msg_fp}");
        assert_eq!(tag_fp, "CHANNEL_FINGERPRINT_BLOCK");
    }

    #[test]
    fn exhaust_message_pool_name_parametrized() {
        // M5 回归锁：池名参数化——qoder 池复用后排障文案不再错误指向 trae 池
        let (msg, _) = exhaust_message("qoder", 3, 3, 4, 0);
        assert!(msg.contains("(qoder shadow risk control"), "{msg}");
        assert!(msg.contains("pool=qoder healthy=4"), "{msg}");
        assert!(!msg.contains("pool=trae"), "{msg}");
        let (msg_buddy, _) = exhaust_message("buddy-ai", 3, 3, 4, 0);
        assert!(msg_buddy.contains("pool=buddy-ai healthy=4"), "{msg_buddy}");
    }

    // ==================== /v1/models 条目可见性（issue #145） ====================

    /// 最小 UnifiedModel 构造（仅可见性判定用字段）
    fn um(id: &str, sources: Vec<unified_catalog::UnifiedSource>) -> unified_catalog::UnifiedModel {
        unified_catalog::UnifiedModel {
            id: id.into(),
            display: id.into(),
            vendor: String::new(),
            region: None,
            rate: None,
            efforts: vec![],
            max_mode: false,
            context_length: None,
            max_tokens: None,
            supports_image: None,
            sources,
            manual: false,
        }
    }

    fn src(pool: &'static str, disabled: bool) -> unified_catalog::UnifiedSource {
        unified_catalog::UnifiedSource {
            pool,
            rate: None,
            enabled: false,
            disabled,
        }
    }

    #[test]
    fn models_entry_visible_filters_ghost_and_all_disabled() {
        // 幽灵条目（issue #145 审查修复）：WB 关 + buddy-ai 关 + 多源模型仅剩的
        // Trae 源被 L1 禁用 → buddy 源不可路由、trae 源被禁，条目不得对外发布
        //（旧行为两子句均放行，发布后任何请求都 400 wb_upstream_disabled）
        let ghost = um("m1", vec![src("buddy", false), src("trae", true)]);
        assert!(!models_entry_visible(&ghost, false, false));
        // 同条目 WB 开启 → buddy 源可路由，正常发布
        assert!(models_entry_visible(&ghost, true, false));
        // 对照：trae 未禁时 WB 关仍保留条目（由 Trae 源服务，§3.4 既有口径）
        let multi = um("m2", vec![src("buddy", false), src("trae", false)]);
        assert!(models_entry_visible(&multi, false, false));
        // 唯一 Trae 源被 L1 全禁 → 不发布（无论 WB 开关，全禁条款 ②）
        let trae_only = um("m3", vec![src("trae", true)]);
        assert!(!models_entry_visible(&trae_only, false, false));
        assert!(!models_entry_visible(&trae_only, true, false));
        // 仅 WB 系源 + WB 关 → 准入口径过滤（既有行为不回退）
        let buddy_only = um("m4", vec![src("buddy", false)]);
        assert!(!models_entry_visible(&buddy_only, false, false));
        assert!(models_entry_visible(&buddy_only, true, false));
        // 纯 Trae 源未禁 + WB 关 → 保留（trae 不受 WB 准入约束）
        let trae_ok = um("m5", vec![src("trae", false)]);
        assert!(models_entry_visible(&trae_ok, false, false));
    }

    // ==================== P2 修复6：safe_slice 字符边界截断 ====================

    #[test]
    fn safe_slice_cuts_on_char_boundary() {
        // ASCII：n 在串内 → 精确截断
        assert_eq!(safe_slice("hello world", 5), "hello");
        // n 超长 → 原文
        assert_eq!(safe_slice("abc", 100), "abc");
        // n 等于串长 → 原文
        assert_eq!(safe_slice("abc", 3), "abc");
        // n=0 → 空串（原实现会 panic）
        assert_eq!(safe_slice("中文", 0), "");
    }

    #[test]
    fn safe_slice_never_returns_overlong_or_panics() {
        // 200 落在多字节字符中间：沿边界向前取最近可截断点，不 panic、不回退整串
        let s = format!("{}{}", "a".repeat(199), "中文中文中文");
        let out = safe_slice(&s, 200);
        assert!(out.len() <= 200, "输出不得超过 n 字节");
        assert_eq!(out.len(), 199, "应回退到最近字符边界（199 处）");
        // n=1/2 落在 3 字节「中」的中间 → 边界回退到 0
        assert_eq!(safe_slice("中文", 1), "");
        assert_eq!(safe_slice("中文", 2), "");
        assert_eq!(safe_slice("中文", 3), "中");
        // 任意 n 都不 panic 且不超长
        let body = "上游错误：{\"code\":1005,\"message\":\"套餐额度用尽\"}";
        for n in 0..=body.len() {
            let out = safe_slice(body, n);
            assert!(out.len() <= n);
            assert!(body.starts_with(out));
        }
    }

    // ==================== issue #26 全局模型白名单 ====================

    /// 白名单准入用的最小 state fixture：仅 data_dir 参与白名单读取（kv SQLite），
    /// 其余字段与 dispatch 测试 fixture 同构（空池/默认开关）；Drop 兜底清理临时目录
    struct WlFixture {
        dir: std::path::PathBuf,
        state: Arc<ApiSharedState>,
    }

    impl Drop for WlFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn wl_fixture(tag: &str) -> WlFixture {
        let dir = std::env::temp_dir().join(format!(
            "twa_routes_wl_test_{}_{}_{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(ApiSharedState {
            pool: super::super::pool::ApiPool::new(),
            wb_pool: super::super::pool::ApiPool::new(),
            wb_enabled: std::sync::atomic::AtomicBool::new(true),
            wb_sanitize: std::sync::atomic::AtomicBool::new(true),
            wb_default_thinking: std::sync::atomic::AtomicBool::new(false),
            wb_tool_exec: std::sync::atomic::AtomicBool::new(false),
            wb_bg_downgrade: std::sync::atomic::AtomicBool::new(false),
            wb_longctx_downgrade: std::sync::atomic::AtomicBool::new(false),
            wb_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            trae_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            trae_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            wb_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            qoder_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            qoder_flash_free_rate: std::sync::atomic::AtomicBool::new(true),
            trae_sticky: super::super::wb_sticky::StickyStore::default(),
            wb_sticky: super::super::wb_sticky::StickyStore::default(),
            model_cooldowns: std::sync::Mutex::new(std::collections::HashMap::new()),
            buddy_ai_model_cooldowns: std::sync::Mutex::new(std::collections::HashMap::new()),
            wb_account_model_cooldowns: std::sync::Mutex::new(std::collections::HashMap::new()),
            buddy_ai_account_model_cooldowns: std::sync::Mutex::new(std::collections::HashMap::new()),
            wb_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
            buddy_ai_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
            trae_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
            wb_retry_budget: std::sync::atomic::AtomicU32::new(0),
            buddy_ai_retry_budget: std::sync::atomic::AtomicU32::new(0),
            pseudo_keepalive_secs: std::sync::atomic::AtomicU64::new(5),
            pseudo_ttft_fallback_secs: std::sync::atomic::AtomicU64::new(10),
            default_model: "deepseek-v4-flash".into(),
            data_dir: dir.clone(),
            total_requests: std::sync::atomic::AtomicU64::new(0),
            inflight: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            active_uid: std::sync::Mutex::new(None),
            last_error: std::sync::Mutex::new(None),
            pool_sticky: std::sync::Mutex::new(std::collections::HashMap::new()),
            custom_upstream_sticky: std::sync::Mutex::new(std::collections::HashMap::new()),
            custom_lb_counters: std::sync::Mutex::new(std::collections::HashMap::new()),
            logger: super::super::ApiLogger::new(dir.join("logs")),
            debug_enabled: std::sync::atomic::AtomicBool::new(false),
            usage: std::sync::Mutex::new(super::super::usage::UsageFile::default()),
            usage_dirty: std::sync::Mutex::new(Vec::new()),
            wb_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
            wb_probe_ok: std::sync::atomic::AtomicI64::new(-1),
            buddy_ai_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
            buddy_ai_probe_ok: std::sync::atomic::AtomicI64::new(-1),
            trae_jwt_refresh: None,
            fallback_log_at: std::sync::Mutex::new(std::collections::HashMap::new()),
            wb_mark_needs_relogin: None,
            trae_enabled: std::sync::atomic::AtomicBool::new(true),
            qoder_pool: super::super::pool::ApiPool::new(),
            qoder_enabled: std::sync::atomic::AtomicBool::new(true),
            qoder_identity: None,
            qoder_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            qoder_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
            qoder_sticky: super::super::wb_sticky::StickyStore::with_ns(
                super::super::wb_sticky::QODER_NS,
            ),
            qoder_sanitize: std::sync::atomic::AtomicBool::new(true),
            codearts_pool: super::super::pool::ApiPool::new(),
            codearts_enabled: std::sync::atomic::AtomicBool::new(false),
            codearts_identity: None,
            codearts_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            codearts_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
            codearts_sticky: super::super::wb_sticky::StickyStore::default(),
            codearts_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            codearts_sanitize: std::sync::atomic::AtomicBool::new(true),
            buddy_ai_sticky: super::super::wb_sticky::StickyStore::with_ns(
                super::super::wb_sticky::BUDDY_AI_NS,
            ),
            buddy_ai_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            buddy_ai_pool: super::super::pool::ApiPool::new(),
            buddy_ai_enabled: std::sync::atomic::AtomicBool::new(false),
            buddy_ai_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
            buddy_ai_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
        });
        WlFixture { dir, state }
    }

    /// 拒绝壳格式（纯函数）：OpenAI 三协议共用 model_not_found 404 壳，
    /// Anthropic 用 not_found_error；消息携带模型名与 /v1/models 指引
    #[tokio::test]
    async fn whitelist_error_response_format_by_protocol() {
        for proto in [Protocol::OpenAi, Protocol::OpenAiText, Protocol::Responses] {
            let resp = whitelist_error_response("kimi-k3", proto);
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{}", proto.log_path());
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["code"], "model_not_found");
            assert_eq!(v["error"]["type"], "api_error");
            let msg = v["error"]["message"].as_str().unwrap();
            assert!(msg.contains("kimi-k3") && msg.contains("/v1/models"), "{}", msg);
        }
        // Anthropic：type=error 外壳 + not_found_error
        let resp = whitelist_error_response("kimi-k3", Protocol::Anthropic);
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "not_found_error");
        assert!(v["error"]["message"].as_str().unwrap().contains("kimi-k3"));
    }

    /// whitelist_check 端到端（真实 kv 读写）：空名单放行；canonical 归一命中；
    /// 非名单模型返回按协议格式化的 404
    #[tokio::test]
    async fn whitelist_check_state_end_to_end() {
        let f = wl_fixture("e2e");
        // 空名单 = 不限（默认行为零变化）
        assert!(whitelist_check(&f.state, "glm-5.3", Protocol::OpenAi).is_none());
        // 保存「GLM-5.3」→ 大小写/空白变体均命中（canonical 归一）
        unified_catalog::save_whitelist(&f.dir, &["GLM-5.3".to_string()]).unwrap();
        assert!(whitelist_check(&f.state, "GLM-5.3", Protocol::OpenAi).is_none());
        assert!(whitelist_check(&f.state, "  glm-5.3 ", Protocol::Anthropic).is_none());
        // 非名单模型 → 404 model_not_found（OpenAI 壳）
        let denied = whitelist_check(&f.state, "kimi-k3", Protocol::OpenAi).unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(denied.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], "model_not_found");
    }

    /// gw-status 扩容回归（状态页全池分区 + 应用显示收敛）：/status 携带
    /// qoder / codearts 池画像与 buddy_ai 聚合；app_visibility 按系统设置-
    /// 应用显示收敛——hidden_apps 剔除非固定应用、pinned_app 固定应用列入
    /// hidden 也强制显示（与侧边栏 state.rs 归一同口径）、buddy-ai / codearts
    /// 独立 opt-in（默认隐藏，勾选显示）
    #[tokio::test]
    async fn status_pool_sections_and_app_visibility() {
        let dir = std::env::temp_dir().join(format!("twa_status_pools_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = std::sync::Arc::new(super::super::test_shared_state(dir.clone()));
        // 应用显示：隐藏 qoder（非固定应用）、buddy-ai / codearts opt-in 关
        crate::store::db(&dir)
            .kv_set(
                "app_settings",
                &json!({ "pinned_app": "trae", "hidden_apps": ["qoder"], "buddy_ai_visible": false, "codearts_visible": false }),
            )
            .unwrap();
        state.qoder_enabled.store(true, std::sync::atomic::Ordering::Relaxed);
        state.codearts_enabled.store(true, std::sync::atomic::Ordering::Relaxed);
        state.buddy_ai_enabled.store(true, std::sync::atomic::Ordering::Relaxed);
        state.qoder_pool.sync_from_qoder(
            &[super::super::pool::QoderSyncAccount {
                uid: "q1".into(), name: "QoderOne".into(), access_token: "t".into(),
                machine_id: "m".into(), needs_relogin: false, group_id: String::new(),
                credits: None, credits_expire_at: None, credits_fetched_at: None,
            }],
            &["q1".to_string()],
        );
        state.codearts_pool.sync_from_codearts(
            &[super::super::pool::CodeartsSyncAccount {
                uid: "c1".into(), name: "CodeArtsOne".into(), enabled: true,
                credits: Some(88.5), credits_expire_at: None, credits_fetched_at: None,
            }],
            &["c1".to_string()],
        );
        state.buddy_ai_pool.sync_from_wb(
            &[super::super::pool::WbSyncAccount {
                uid: "b1".into(), name: "BaiOne".into(), token: "t".into(),
                domain: "d".into(), enterprise_id: String::new(), global_region: true,
                credits: Some(12.0), credits_expire_at: None, credits_fetched_at: None,
                needs_relogin: false, group_id: String::new(),
            }],
            &["b1".to_string()],
        );

        let resp = status(State(state.clone())).await.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // 池画像到位（Qoder 无积分概念不出 total_credits；CodeArts / buddy-ai 聚合口径与 wb 一致）
        assert_eq!(v["qoder"]["enabled"], true);
        assert_eq!(v["qoder"]["total_accounts"], 1);
        assert_eq!(v["qoder"]["available"], 1);
        assert!(v["qoder"].get("total_credits").is_none());
        assert_eq!(v["codearts"]["enabled"], true);
        assert_eq!(v["codearts"]["total_credits"], 88.5);
        assert_eq!(v["buddy_ai"]["available"], 1);
        assert_eq!(v["buddy_ai"]["total_credits"], 12.0);
        // 应用显示收敛：qoder 被 hidden 剔除；buddy-ai / codearts opt-in 关；trae/buddy 默认显示
        assert_eq!(v["app_visibility"]["trae"], true);
        assert_eq!(v["app_visibility"]["buddy"], true);
        assert_eq!(v["app_visibility"]["qoder"], false);
        assert_eq!(v["app_visibility"]["buddy_ai"], false);
        assert_eq!(v["app_visibility"]["codearts"], false);
        // pinned 固定应用覆盖 hidden：固定 qoder 后即使列入 hidden 也强制显示
        crate::store::db(&dir)
            .kv_set("app_settings", &json!({ "pinned_app": "qoder", "hidden_apps": ["qoder"] }))
            .unwrap();
        let resp = status(State(state.clone())).await.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["app_visibility"]["qoder"], true);
        // pinned 脏值归一：codearts / buddy-ai 不参与固定（前端 getPinnedApp 同口径
        // 回落 trae），codearts 可见性仍走独立 opt-in 不被 pinned 放大
        crate::store::db(&dir)
            .kv_set("app_settings", &json!({ "pinned_app": "codearts", "codearts_visible": false }))
            .unwrap();
        let resp = status(State(state.clone())).await.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["app_visibility"]["codearts"], false);
        assert_eq!(v["app_visibility"]["trae"], true);
    }

    /// 统一错误帧出口（审查 #2 收敛后锁定行为）：Responses 臂复用 responses_object
    /// 骨架带全官方 SDK 必读字段；Anthropic 臂 event:error 后仅以 message_stop 合成
    /// 收口（不带 message_delta——stop_reason 无「错误」官方枚举，严格 SDK 拒验）
    #[test]
    fn send_stream_error_full_responses_skeleton_and_anthropic_stop_only() {
        // Responses 臂：骨架字段集完整 + error 透传
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        send_stream_error(&tx, Protocol::Responses, 503, "上游不可用");
        drop(tx);
        let text =
            String::from_utf8_lossy(&rx.try_recv().expect("Responses 臂应有一帧").unwrap()).to_string();
        assert!(text.starts_with("event: response.failed\ndata: "), "{text}");
        let data = text
            .strip_prefix("event: response.failed\ndata: ")
            .and_then(|rest| rest.strip_suffix("\n\n"))
            .expect("帧体应为 SSE data 行");
        let body: serde_json::Value = serde_json::from_str(data).expect("应为合法 JSON");
        let resp = &body["response"];
        assert_eq!(resp["object"], "response");
        assert_eq!(resp["status"], "failed");
        assert!(resp["created_at"].is_number(), "created_at 为 SDK 必读字段");
        assert!(resp["model"].is_string(), "model 为 SDK 必读字段（缺省空串）");
        assert_eq!(resp["error"]["code"], "503");
        assert!(rx.try_recv().is_err(), "Responses 臂应恰好一帧");

        // Anthropic 臂：error + message_stop-only 合成收口
        let (tx2, mut rx2) =
            tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        send_stream_error(&tx2, Protocol::Anthropic, 503, "上游不可用");
        drop(tx2);
        let f1 = String::from_utf8_lossy(&rx2.try_recv().expect("Anthropic 臂应有 error 帧").unwrap())
            .to_string();
        assert!(f1.starts_with("event: error\ndata: "), "{f1}");
        let f2 = String::from_utf8_lossy(
            &rx2.try_recv().expect("Anthropic 臂应有合成收口帧").unwrap(),
        )
        .to_string();
        assert!(
            f2.contains("event: message_stop") && !f2.contains("message_delta"),
            "收口应仅含 message_stop（严格 SDK 兼容）：{f2}"
        );
        assert!(rx2.try_recv().is_err(), "Anthropic 臂应恰好两包");
    }

    /// T6a：上下文超限（4026）非流式 HTTP 400 响应格式校验（OpenAI / Anthropic）
    #[tokio::test]
    async fn context_length_exceeded_http_400_formats() {
        let orig = "upstream code=4026 msg=We're sorry, your context length has exceeded the maximum limit.";

        // 1. 非流式 OpenAI：HTTP 400 + code=context_length_exceeded + type=invalid_request_error
        let resp = context_length_http_response(Protocol::OpenAi, orig);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], "context_length_exceeded");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert!(v["error"]["message"].as_str().unwrap().contains("4026"));
        assert!(v["error"]["message"].as_str().unwrap().contains("context length"));

        // 2. 非流式 Anthropic：HTTP 400 + error.type=invalid_request_error
        let resp_a = context_length_http_response(Protocol::Anthropic, orig);
        assert_eq!(resp_a.status(), StatusCode::BAD_REQUEST);
        let bytes_a = axum::body::to_bytes(resp_a.into_body(), usize::MAX).await.unwrap();
        let va: serde_json::Value = serde_json::from_slice(&bytes_a).unwrap();
        assert_eq!(va["type"], "error");
        assert_eq!(va["error"]["type"], "invalid_request_error");
        assert!(va["error"]["message"].as_str().unwrap().contains("context length"));
    }

    /// T6a：上下文超限（4026）流式 SSE error 帧结构校验
    /// （OpenAI / Anthropic / Responses 三协议，不伪装成功也不落 503 no_healthy_account）
    #[test]
    fn context_length_exceeded_sse_error_formats() {
        let orig = "upstream code=4026 msg=We're sorry, your context length has exceeded the maximum limit.";

        // 1. 流式 OpenAI：SSE error 帧携带 context_length_exceeded + invalid_request_error，随后 [DONE]
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
        send_stream_error_typed(
            &tx,
            Protocol::OpenAi,
            "kimi-k3.2-flash",
            "invalid_request_error",
            json!("context_length_exceeded"),
            orig,
        );
        drop(tx);
        let frame1 = String::from_utf8_lossy(&rx.try_recv().unwrap().unwrap()).to_string();
        let payload = frame1
            .strip_prefix("data: ")
            .and_then(|s| s.strip_suffix("\n\n"))
            .expect("OpenAI SSE 应为 data: JSON 帧");
        let vj: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(vj["error"]["code"], "context_length_exceeded");
        assert_eq!(vj["error"]["type"], "invalid_request_error");
        assert!(vj["error"]["message"].as_str().unwrap().contains("context length"));
        let frame2 = String::from_utf8_lossy(&rx.try_recv().unwrap().unwrap()).to_string();
        assert_eq!(frame2, "data: [DONE]\n\n");

        // 2. 流式 Anthropic：event:error (invalid_request_error) + event:message_stop
        let (tx_a, mut rx_a) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
        send_stream_error_typed(
            &tx_a,
            Protocol::Anthropic,
            "kimi-k3.2-flash",
            "invalid_request_error",
            json!("context_length_exceeded"),
            orig,
        );
        drop(tx_a);
        let af1 = String::from_utf8_lossy(&rx_a.try_recv().unwrap().unwrap()).to_string();
        let ap = af1
            .strip_prefix("event: error\ndata: ")
            .and_then(|s| s.strip_suffix("\n\n"))
            .unwrap();
        let av: serde_json::Value = serde_json::from_str(ap).unwrap();
        assert_eq!(av["error"]["type"], "invalid_request_error");
        let af2 = String::from_utf8_lossy(&rx_a.try_recv().unwrap().unwrap()).to_string();
        assert!(af2.contains("event: message_stop"));

        // 3. 流式 Responses：event: response.failed + error.code=context_length_exceeded
        let (tx_r, mut rx_r) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
        send_stream_error_typed(
            &tx_r,
            Protocol::Responses,
            "kimi-k3.2-flash",
            "invalid_request_error",
            json!("context_length_exceeded"),
            orig,
        );
        drop(tx_r);
        let rf = String::from_utf8_lossy(&rx_r.try_recv().unwrap().unwrap()).to_string();
        let rp = rf
            .strip_prefix("event: response.failed\ndata: ")
            .and_then(|s| s.strip_suffix("\n\n"))
            .unwrap();
        let rv: serde_json::Value = serde_json::from_str(rp).unwrap();
        assert_eq!(rv["response"]["error"]["code"], "context_length_exceeded");
        assert_eq!(rv["response"]["model"], "kimi-k3.2-flash");
    }

    /// 审查 C1 + issue #90 修复③a：池前缀模型按裸名准入（与 /v1/models 别名
    /// 条目同一前缀语义）；被拒时拒绝信息保留用户请求的原始名（含前缀），
    /// 不得显示裸名（遮蔽回归防护）
    #[tokio::test]
    async fn whitelist_check_prefix_admission_keeps_original_name_in_denial() {
        let f = wl_fixture("prefix");
        unified_catalog::save_whitelist(&f.dir, &["glm-5.3".to_string()]).unwrap();
        // 前缀模型按裸名准入
        assert!(whitelist_check(&f.state, "trae/glm-5.3", Protocol::OpenAi).is_none());
        // 非名单前缀模型 → 404 且消息保留原始前缀名
        let denied = whitelist_check(&f.state, "trae/kimi-k3", Protocol::OpenAi).unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(denied.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("model trae/kimi-k3 is not in"),
            "拒绝信息应保留原始前缀名: {msg}"
        );
    }

    // ==================== issue #54：Claude Code 分类器模型兜底 ====================

    /// `[1m]` 窗口标记剥离：仅尾部完整标记生效，剥离后非空
    #[test]
    fn strip_bracket_1m_tail_only() {
        assert_eq!(strip_bracket_1m("claude-sonnet-5[1m]"), Some("claude-sonnet-5"));
        assert_eq!(strip_bracket_1m("glm-5.3[1M]"), Some("glm-5.3"));
        assert_eq!(strip_bracket_1m("claude-sonnet-5[1m]x"), None, "非尾部标记不剥");
        assert_eq!(strip_bracket_1m("[1m]"), None, "剥离后为空不剥");
        assert_eq!(strip_bracket_1m("claude-sonnet-5"), None);
    }

    /// 多字节字符 + 大小写字节长度变化：字节尾比较不 panic、不切错位置。
    /// `ẞ`(U+1E9E,3B)→`ß`(2B)、`İ`(2B)→`i̇`(3B) 均会漂移 to_lowercase 偏移，
    /// 旧实现（lower 偏移切原串）在 `claude-ẞ[1m]` 上越过字符边界直接 panic
    #[test]
    fn strip_bracket_1m_multibyte_case_folding_safe() {
        assert_eq!(strip_bracket_1m("claude-ẞ[1m]"), Some("claude-ẞ"));
        assert_eq!(strip_bracket_1m("glm-5.3İ[1M]"), Some("glm-5.3İ"));
        // 多字节结尾/中部标记不误判
        assert_eq!(strip_bracket_1m("中文模型"), None);
        assert_eq!(strip_bracket_1m("模型[1m]中"), None);
        // 4 字节以内短输入不 panic
        assert_eq!(strip_bracket_1m("[1"), None);
        assert_eq!(strip_bracket_1m(""), None);
    }

    /// 纯 Trae 用户（WB 关闭）：分类器官方模型名三池不可路由 → 回落网关默认模型
    #[tokio::test]
    async fn fallback_claude_classifier_to_default_when_unroutable() {
        let f = wl_fixture("claude_fb");
        f.state
            .wb_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // 分类器 side_query 的官方模型名（issue #54 报错模型）
        assert_eq!(
            anthropic_model_fallback(&f.state, "claude-sonnet-5[1m]").as_deref(),
            Some("deepseek-v4-flash")
        );
        // 无窗口标记的 claude 系未知名同样兜底
        assert_eq!(
            anthropic_model_fallback(&f.state, "Claude-Opus-5").as_deref(),
            Some("deepseek-v4-flash")
        );
    }

    /// WB 启用用户：claude-* 经内置系列映射命中 WB 目录 → 原样保留（行为不变）
    #[tokio::test]
    async fn fallback_keeps_claude_when_wb_routes_it() {
        let f = wl_fixture("claude_wb"); // fixture 默认 wb_enabled=true，builtin 目录含 glm-5.3
        assert!(anthropic_model_fallback(&f.state, "claude-sonnet-5[1m]").is_none());
    }

    /// G6 审查修复：纯 buddy-ai 用户（wb 关、intl 开）——Intl 目录模型可路由，
    /// 原样保留（原先 servable 只认 CN 目录被误判，Intl 专属 id 被迫回落默认模型）
    #[tokio::test]
    async fn servable_includes_buddy_ai_intl_catalog() {
        let f = wl_fixture("claude_intl");
        f.state
            .wb_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        f.state
            .buddy_ai_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Intl 专属 id（内置静态表兜底）：原名直查 Intl 目录命中
        assert!(anthropic_model_servable(&f.state, "deepseek-v4.1-flash"));
        // claude 系分类器名 Intl 目录无映射 → 仍回落默认模型（行为不变）
        assert_eq!(
            anthropic_model_fallback(&f.state, "claude-sonnet-5[1m]").as_deref(),
            Some("deepseek-v4-flash")
        );
    }

    /// 基名在目录（原名带 [1m] 不在）→ 剥标记用基名
    #[tokio::test]
    async fn fallback_strips_1m_when_base_routable() {
        let f = wl_fixture("claude_1m");
        assert_eq!(
            anthropic_model_fallback(&f.state, "glm-5.3[1M]").as_deref(),
            Some("glm-5.3")
        );
    }

    /// 非 claude 未知名维持透传语义（与 dispatch t07 零行为差异）；默认模型同名不循环改写
    #[tokio::test]
    async fn fallback_leaves_unknown_names_passthrough() {
        let f = wl_fixture("claude_pass");
        f.state
            .wb_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(anthropic_model_fallback(&f.state, "brand-new-model").is_none());
        // 未知名带 [1m] 但基名不可路由且非 claude 系 → 原样
        assert!(anthropic_model_fallback(&f.state, "brand-new-model[1m]").is_none());
        // 模型名恰为默认模型 → None（不产生无意义改写）
        assert!(anthropic_model_fallback(&f.state, "deepseek-v4-flash").is_none());
    }

    // ==================== issue #31 T3.2/T3.3：Trae effort wire ====================

    /// 三源合成：显式请求 > 路由提示 > 默认思考；空串显式 = Anthropic thinking
    /// disabled 编码，短路为 None（同时压制默认思考与路由提示）；实证表外模型
    /// 显式请求按统一→Trae 映射填充默认下发（合成默认不下发）；canonical 归一
    /// 命中实证表
    #[test]
    fn trae_effort_wire_three_sources_and_short_circuit() {
        let f = wl_fixture("effort");

        // 无显式、无提示、默认思考关 → None
        assert!(trae_effort_wire(&f.state, None, None, "glm-5.3").is_none());

        // 路由提示兜底（实证表内模型 → wire 命中）
        assert_eq!(
            trae_effort_wire(&f.state, Some("high".into()), None, "glm-5.3").as_deref(),
            Some("high")
        );

        // 显式优先于路由提示；统一档位映射：low → light
        assert_eq!(
            trae_effort_wire(&f.state, Some("high".into()), Some("low".into()), "glm-5.3")
                .as_deref(),
            Some("light")
        );

        // 统一档位映射：xhigh → extra_high
        assert_eq!(
            trae_effort_wire(&f.state, None, Some("xhigh".into()), "glm-5.3").as_deref(),
            Some("extra_high")
        );

        // 默认思考开 → high（仍经实证表转换）
        f.state
            .wb_default_thinking
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            trae_effort_wire(&f.state, None, None, "glm-5.3").as_deref(),
            Some("high")
        );

        // 显式关闭（空串编码）短路一切：默认思考开着、路由提示在也返回 None
        assert!(
            trae_effort_wire(&f.state, Some("high".into()), Some(String::new()), "glm-5.3")
                .is_none()
        );

        // 实证表外模型（Trae 无实证，如档位仅 Buddy 侧声明）：显式请求填充默认
        //（统一→Trae 映射直接下发）；合成默认（路由提示）不下发
        assert_eq!(
            trae_effort_wire(&f.state, None, Some("high".into()), "deepseek-v4-flash").as_deref(),
            Some("high")
        );
        assert_eq!(
            trae_effort_wire(&f.state, None, Some("medium".into()), "deepseek-v4-flash")
                .as_deref(),
            Some("light")
        );
        assert!(trae_effort_wire(&f.state, Some("high".into()), None, "deepseek-v4-flash").is_none());

        // canonical 归一：大小写变体同样命中实证表
        assert_eq!(
            trae_effort_wire(&f.state, None, Some("high".into()), "GLM-5.3").as_deref(),
            Some("high")
        );
    }

    /// Trae 出站注入（issue #31 T3.3/T4.2，合并后单次 parse）：effort wire=Some 写
    /// reasoning_effort_level（T0.2 抓包后仅改 TRAE_EFFORT_FIELD 常量）；Max Mode
    /// 入口标志 + 支持表双门控、未请求不注入（保持请求最小化）、注入值布尔 true；
    /// body model 字段回写剥离后基名（issue #38 真机根因）；原字段保留；三路均未
    /// 激活原样返回；非对象/非 JSON body 原样返回
    #[test]
    fn inject_trae_outbound_variants() {
        // 测试桩：注入函数现需 data_dir 落可观测性日志（issue #38-5），指向临时目录
        let dir = std::env::temp_dir();
        let inject = |body: Vec<u8>, wire: Option<String>, mm: bool, requested: &str, model: &str| {
            inject_trae_outbound(&dir, body, wire, mm, false, requested, model)
        };
        let body = br#"{"model":"glm-5.3","messages":[]}"#.to_vec();

        // 三路均未激活 → 原样（零 parse）
        assert_eq!(inject(body.clone(), None, false, "glm-5.3", "glm-5.3"), body);

        // effort 单路：注入字段，原字段保留
        let out = inject(body.clone(), Some("extra_high".into()), false, "glm-5.3", "glm-5.3");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["reasoning_effort_level"], "extra_high");
        assert_eq!(v["model"], "glm-5.3");
        assert!(v.get("is_max_mode").is_none());

        // Max Mode 单路：注入 is_max_mode:true
        let out = inject(body.clone(), None, true, "glm-5.3", "glm-5.3");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["is_max_mode"], true);
        assert!(v.get("reasoning_effort_level").is_none());

        // 支持表外模型不注入（不按名称冒进）
        assert_eq!(inject(body.clone(), None, true, "doubao-seed-code", "doubao-seed-code"), body);

        // canonical 归一：大小写变体同样命中支持表
        let out = inject(body.clone(), None, true, "GLM-5.3", "GLM-5.3");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["is_max_mode"], true);

        // 双路并发：单次 parse 同时注入两字段
        let out = inject(body.clone(), Some("high".into()), true, "glm-5.3", "glm-5.3");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["reasoning_effort_level"], "high");
        assert_eq!(v["is_max_mode"], true);
        assert_eq!(v["model"], "glm-5.3");

        // body model 回写（issue #38 真机根因）：`-max` 剥离后 body model 仍为
        // 带后缀原名 → 上游收到 xxx-max__dev 报 4001；回写为基名
        let sfx = br#"{"model":"DeepSeek-V4-Flash-Official-max","messages":[]}"#.to_vec();
        let out = inject(sfx.clone(), None, false, "DeepSeek-V4-Flash-Official-max", "DeepSeek-V4-Flash-Official");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "DeepSeek-V4-Flash-Official", "仅回写场景（无注入）也生效");
        let out = inject(sfx, None, true, "DeepSeek-V4-Flash-Official-max", "DeepSeek-V4-Flash-Official");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "DeepSeek-V4-Flash-Official");
        assert_eq!(v["is_max_mode"], true);

        // 非对象 body（数组）→ 原样
        let arr = br#"[1,2,3]"#.to_vec();
        assert_eq!(inject(arr.clone(), Some("high".into()), true, "glm-5.3", "glm-5.3"), arr);

        // 非 JSON body → 原样
        let raw = b"not-json".to_vec();
        assert_eq!(inject(raw.clone(), Some("high".into()), true, "glm-5.3", "glm-5.3"), raw);
    }

    /// 长上下文开关（ctx_max）→ Trae 出站：生效 / 未设置零变化 / 表外模型不炸
    #[test]
    fn inject_trae_outbound_ctx_max() {
        let dir = std::env::temp_dir();
        let body = br#"{"model":"glm-5.3","messages":[]}"#.to_vec();
        // 开关开启：无 -max 后缀也注入 is_max_mode
        let out = inject_trae_outbound(&dir, body.clone(), None, false, true, "glm-5.3", "glm-5.3");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["is_max_mode"], true);
        assert_eq!(v["model"], "glm-5.3");
        // 未开启：逐字节原样（不 parse 不重排）
        let spaced = b"{ \"model\" : \"glm-5.3\", \"messages\":[] }".to_vec();
        assert_eq!(
            inject_trae_outbound(&dir, spaced.clone(), None, false, false, "glm-5.3", "glm-5.3"),
            spaced
        );
        // 支持表外模型：开关无法执行 → 原样，不注入
        let other = br#"{"model":"doubao-seed-code","messages":[]}"#.to_vec();
        assert_eq!(
            inject_trae_outbound(&dir, other.clone(), None, false, true, "doubao-seed-code", "doubao-seed-code"),
            other
        );
        // 与 -max 入口叠加：仍单次注入
        let out = inject_trae_outbound(&dir, body, None, true, true, "glm-5.3-max", "glm-5.3");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["is_max_mode"], true);
        assert_eq!(v["model"], "glm-5.3");
    }

    // ==================== 请求体上限与 413 文案（issue #21/#138/#181） ====================

    #[test]
    fn body_limit_default_is_32mib_and_env_message_carries_self_help() {
        // issue #181：默认 32MiB（agent CLI 大包不再被 413），文案由阈值推导且
        // 附带环境变量自助指引（用户看到报错即可自救，不必开 issue）
        let msg = body_too_large_msg();
        assert!(msg.contains("exceeds 32MB limit"), "{msg}");
        assert!(msg.contains("AIWORK_MAX_BODY_BYTES"), "{msg}");
        assert!(msg.contains("64MB"), "{msg}");
        // 人性化函数：整 MiB / 非整 MiB 两分支
        assert_eq!(fmt_size_human(32 << 20), "32MB");
        assert_eq!(fmt_size_human((32 << 20) + 512), "32768KiB");
        assert_eq!(fmt_size_human(256 << 10), "256KiB");
    }

    // ==================== Trae U002 池级拒绝跨池移交判定（issue #327） ====================

    #[test]
    fn trae_u002_cross_pool_handoff_decision() {
        use super::super::dispatch::{PoolCandidate, TargetPool};
        let u002_body = r#"{"code":4011,"message":"access_rejected [U002]"}"#;
        let cand = |pool: TargetPool, model: &str| PoolCandidate {
            pool,
            model: model.to_string(),
            effort_hint: None,
        };

        // 1. 403 + access_rejected [U002] 且 fallback 含 Buddy / BuddyAi → 可移交
        let fb_buddy = vec![cand(TargetPool::Buddy, "claude-4.5")];
        let fb_buddy_ai = vec![cand(TargetPool::BuddyAi, "claude-4.5")];
        assert!(should_transfer_trae_pool_reject(403, u002_body, &fb_buddy));
        assert!(should_transfer_trae_pool_reject(403, "Access_Rejected [U002]", &fb_buddy_ai));
        // 链首为不可移交的 Trae/Custom，后续含 Buddy → 仍判为可移交（与 continue_stream_on_next_pool 跳过逻辑一致）
        let fb_mixed = vec![
            cand(TargetPool::Trae, "m1"),
            cand(TargetPool::Custom, "m2"),
            cand(TargetPool::Buddy, "claude-4.5"),
        ];
        assert!(should_transfer_trae_pool_reject(403, u002_body, &fb_mixed));

        // 2. 403 U002 但 fallback 为空 / 仅含不支持承接移交的 Trae 或 Custom → 不移交
        assert!(!should_transfer_trae_pool_reject(403, u002_body, &[]));
        assert!(!should_transfer_trae_pool_reject(
            403,
            u002_body,
            &[cand(TargetPool::Trae, "m1")]
        ));
        assert!(!should_transfer_trae_pool_reject(
            403,
            u002_body,
            &[cand(TargetPool::Custom, "m1"), cand(TargetPool::Trae, "m2")]
        ));

        // 3. 非 U002 的普通 403 / 400（即使 fallback 含 Buddy）→ 不触发池级移交
        assert!(!should_transfer_trae_pool_reject(403, "forbidden", &fb_buddy));
        assert!(!should_transfer_trae_pool_reject(
            400,
            r#"{"code":4001,"message":"We're sorry, the param is invalid."}"#,
            &fb_buddy
        ));
        // 非 403 状态码即使报文含 access_rejected 也不触发
        assert!(!should_transfer_trae_pool_reject(400, u002_body, &fb_buddy));
        assert!(!should_transfer_trae_pool_reject(500, u002_body, &fb_buddy));

        // 4. 非流式 JSON WB 候选挑选：跳过 Qoder / CodeArts / Trae / Custom，命中首个 Buddy/BuddyAi
        let fb_json = vec![
            cand(TargetPool::Trae, "m0"),
            cand(TargetPool::Qoder, "m1"),
            cand(TargetPool::CodeArts, "m2"),
            cand(TargetPool::BuddyAi, "claude-intl"),
            cand(TargetPool::Buddy, "claude-cn"),
        ];
        let (picked, rest) = pick_json_handoff_wb_candidate(&fb_json).expect("应命中首个 WB 族候选");
        assert_eq!(picked.pool, TargetPool::BuddyAi);
        assert_eq!(picked.model, "claude-intl");
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].pool, TargetPool::Buddy);

        // 无 WB 族候选 → None
        let fb_no_wb = vec![
            cand(TargetPool::Qoder, "m1"),
            cand(TargetPool::CodeArts, "m2"),
            cand(TargetPool::Custom, "m3"),
        ];
        assert!(pick_json_handoff_wb_candidate(&fb_no_wb).is_none());
    }
}
