//! 四段模型路由管线（T5.2/F-61）
//!
//! 「任意模型名 → 上游真实模型」四级路由，每级命中即止，全未命中回落原名：
//! ① 别名静态映射：`wb_model_route.json.aliases`（精确匹配，大小写不敏感）；
//! ② 用户自定义通配规则：`wb_model_route.json.rules[].pattern`——零正则依赖，
//!    pattern 支持 `*`（任意串）与 `?`（单字符）通配符；
//! ③ 内置系列通配：claude-*/gemini-* → glm-5.3、gpt-* → deepseek-v4-pro、
//!    o1*/o3*/o4* → hy4（可被 ② 覆盖；命中目标必须存在于 WB 目录才生效）；
//! ④ 后缀检测：`-thinking`（内置）及 `suffixes[]`（可配置）——剥离后缀注入
//!    思考参数（effort），剥离后的基名必须命中目录。
//!
//! 降级目标（⑤，T5.6③ 后台任务识别）：`cheapest_catalog_model_filtered` 取目录内倍率
//! 最低的模型（白名单感知），供「标题/摘要类短请求」降级使用。
//!
//! 映射目标一律校验目录命中（catalog），未命中视为该级未命中继续下探——
//! 防止配置错误把请求打到上游不存在的模型。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// 内置后缀：剥离后注入 reasoning_effort（§5.6 effort 降级链仍会按目录校验）
pub const BUILTIN_THINKING_SUFFIX: &str = "-thinking";
pub const BUILTIN_THINKING_EFFORT: &str = "high";

/// Max Mode 入口后缀（issue #31 T4.2）：私有约定入口，dispatch 对 Trae-only 模型
/// 剥离后置 max 入口标志、由 routes 层结合 efforts::TRAE_MAX_MODE_REF 门控注入
/// `is_max_mode:true`（不改写模型名；issue #38 实测布尔可用、数值 1 被上游拒绝）。
/// 不作 Buddy 管线路由后缀（max_mode 为 Trae wire 专属语义）；整名以 -max 结尾的
/// 真模型（如 qwen3.8-max）由 dispatch「整名在模型列表优先透传」守卫避免误剥
pub const BUILTIN_MAX_SUFFIX: &str = "-max";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteRule {
    pub pattern: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteSuffix {
    pub suffix: String,
    /// 剥离后缀后注入的 reasoning_effort（可空 = 仅改名不注入）
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WbRouteFile {
    /// ① 别名静态映射：客户端模型名 → 目录模型 id
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// ② 用户自定义通配规则（按声明顺序匹配）
    #[serde(default)]
    pub rules: Vec<RouteRule>,
    /// ④ 自定义后缀规则（在内置 -thinking 之后匹配）
    #[serde(default)]
    pub suffixes: Vec<RouteSuffix>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

/// 路由结果：resolved 模型 + 可选 effort 注入 + 命中级别
#[derive(Debug, Clone, PartialEq)]
pub struct RouteResult {
    pub model: String,
    pub effort_hint: Option<String>,
    /// direct / alias / rule / series / suffix
    pub stage: &'static str,
}

impl RouteResult {
    fn direct(model: String) -> Self {
        Self { model, effort_hint: None, stage: "direct" }
    }
}

/// 读取路由配置；缺失/损坏 → 空配置（四级中 ①②④ 用户部分退化为内置层）。
/// SQLite 化（P2）：data/wb_model_route.json → kv `wb_model_route`（热路径单行读取）；
/// 旧根路径兼容由启动迁移器完成。
pub fn load_config(data_dir: &Path) -> WbRouteFile {
    // 热路径缓存（批次 A）：resolve_target 每请求读取
    super::config_cache::get_or_load(data_dir, "wb_model_route", || {
        crate::store::db(data_dir).kv_get("wb_model_route")
    })
}

/// 内置系列通配（③）：知名闭源模型族 → 目录代表模型。
/// 仅在 ①② 未命中时参与；目标不在目录则跳过（见 resolve 校验）。
pub fn builtin_series() -> Vec<(&'static str, &'static str)> {
    vec![
        ("claude-*", "glm-5.3"),
        ("gemini-*", "glm-5.3"),
        ("gpt-*", "deepseek-v4-pro"),
        ("o1*", "hy4"),
        ("o3*", "hy4"),
        ("o4*", "hy4"),
    ]
}

/// 目录命中（大小写不敏感），命中返回目录规范 id
fn catalog_hit(catalog: &[super::wb_catalog::WbModel], model: &str) -> Option<String> {
    super::wb_catalog::find(catalog, model).map(|m| m.id.clone())
}

/// 通配匹配（零依赖）：`*` 任意串、`?` 单字符，大小写不敏感
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let s: Vec<char> = name.to_lowercase().chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = si;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 四段路由解析（每级命中即止；目标不在目录视为该级未命中）
pub fn resolve(cfg: &WbRouteFile, catalog: &[super::wb_catalog::WbModel], requested: &str) -> RouteResult {
    resolve_with_intl(cfg, catalog, None, requested)
}

/// 四段路由解析（含 Intl 目录直连判定）。
///
/// `intl` 非空（buddy-ai 国际档开启）时在 ①② 之后、③ 之前插入 **⓪ 直连命中**：
/// 请求名本身已在 CN 或 Intl 目录中 → 原样透传，不参与 ③ 系列通配与 ④ 后缀改写。
/// 用户的 ①别名 / ②自定义规则优先级仍高于本层（可显式覆盖）。
///
/// 修复背景（2026-11-27）：`gpt-*` 内置系列通配目标 `deepseek-v4-pro` 在 CN
/// 目录存在，故 Intl 真实模型 `gpt-6.2-sol` 被改写成 `deepseek-v4-pro` 发往
/// buddy-ai 池，上游 400/11102 service info not found；`gemini-3.8-flash` 则被
/// 静默换成 `glm-5.3`（响应 model 与请求不一致，用户无从察觉）。
/// `intl` 为 None 时保持原四段语义，CN-only 部署零行为变化。
pub fn resolve_with_intl(
    cfg: &WbRouteFile,
    catalog: &[super::wb_catalog::WbModel],
    intl: Option<&[super::wb_catalog::WbModel]>,
    requested: &str,
) -> RouteResult {
    let req = requested.trim().to_string();
    if req.is_empty() {
        return RouteResult::direct(req);
    }

    // ① 别名静态映射
    let alias_hit = cfg
        .aliases
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&req))
        .and_then(|(_, v)| catalog_hit(catalog, v));
    if let Some(target) = alias_hit {
        return RouteResult { model: target, effort_hint: None, stage: "alias" };
    }

    // ② 用户自定义通配规则
    for rule in &cfg.rules {
        if wildcard_match(&rule.pattern, &req) {
            if let Some(target) = catalog_hit(catalog, &rule.target) {
                return RouteResult { model: target, effort_hint: None, stage: "rule" };
            }
        }
    }

    // ⓪ 直连命中（别名/用户规则之后、内置系列通配之前）：请求名本身已在 CN 或
    // Intl 目录中 → 原样透传。用户的 ①别名 ②规则 优先级仍高于本层，可显式覆盖。
    // 修复（2026-11-27）：`gpt-*`/`gemini-*` 等 Intl 真实模型原会被 ③ 系列通配
    // 改写成 CN 目标（gpt-6.2-sol→deepseek-v4-pro 上游 11102；gemini-3.8-flash
    // →glm-5.3 静默换模型）
    if let Some(id) = catalog_hit(catalog, &req)
        .or_else(|| intl.and_then(|c| catalog_hit(c, &req)))
    {
        return RouteResult { model: id, effort_hint: None, stage: "direct" };
    }

    // ③ 内置系列通配
    for (pattern, target) in builtin_series() {
        if wildcard_match(pattern, &req) {
            if let Some(t) = catalog_hit(catalog, target) {
                return RouteResult { model: t, effort_hint: None, stage: "series" };
            }
        }
    }

    // ④ 后缀检测：先内置 -thinking，再自定义 suffixes
    if let Some(base) = strip_suffix_ci(&req, BUILTIN_THINKING_SUFFIX) {
        if let Some(target) = catalog_hit(catalog, &base) {
            return RouteResult {
                model: target,
                effort_hint: Some(BUILTIN_THINKING_EFFORT.to_string()),
                stage: "suffix",
            };
        }
    }
    for s in &cfg.suffixes {
        if s.suffix.is_empty() {
            continue;
        }
        if let Some(base) = strip_suffix_ci(&req, &s.suffix) {
            if let Some(target) = catalog_hit(catalog, &base) {
                return RouteResult { model: target, effort_hint: s.effort.clone(), stage: "suffix" };
            }
        }
    }

    // 全未命中 → 原名回落（是否可服务由调用方目录判定）
    RouteResult::direct(req)
}

/// `builtin_series` 静默改写写入 `app.log` 的节流窗口（秒）：
/// 对齐 `dispatch::FALLBACK_LOG_THROTTLE_SECS`，防止 Claude Code / Codex 等
/// 100% 命中 `series` 的热路径在 Tokio worker 线程上逐请求同步写盘。
const SERIES_REWRITE_LOG_THROTTLE_SECS: u64 = 60;
const SERIES_REWRITE_LOG_MAX_KEYS: usize = 256;

/// 构造 `builtin_series` 静默改写的可观测日志摘要（T7 P2）：
/// 仅当命中 ③ 内置系列通配（`stage == "series"`）且改写结果与请求原名不同时返回 Some，
/// 便于异步 `[SCHED]` 日志与节流 `app.log` 共用同一可读文案；纯计算零 IO。
pub fn format_series_rewrite(requested: &str, result: &RouteResult) -> Option<String> {
    let req = requested.trim();
    if result.stage == "series" && !req.is_empty() && !result.model.eq_ignore_ascii_case(req) {
        Some(format!("rewrite: {} -> {} (series)", req, result.model))
    } else {
        None
    }
}

/// 节流判定：按 `(data_dir, msg)` 在 60s 窗口内仅允许首条写入 `app.log`；
/// 锁内只做内存 Map 判定/插入，绝不持锁做磁盘 IO。
fn should_emit_series_app_log(data_dir: &Path, msg: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let map = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let key = format!("{}\u{1}{}", data_dir.display(), msg);
    let now = Instant::now();
    let window = Duration::from_secs(SERIES_REWRITE_LOG_THROTTLE_SECS);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = guard.get(&key) {
        if now.duration_since(*prev) < window {
            return false;
        }
    }
    if guard.len() >= SERIES_REWRITE_LOG_MAX_KEYS {
        guard.retain(|_, t| now.duration_since(*t) < window);
        if guard.len() >= SERIES_REWRITE_LOG_MAX_KEYS {
            return false;
        }
    }
    guard.insert(key, now);
    true
}

/// 记录已确认生效的 `builtin_series` 静默改写（P1-2 / P2-3）：
/// - 逐请求可观测日志仅走异步队列 `logger.log_sched_event(msg)`（零阻塞 Tokio 线程）；
/// - `app.log` 留痕按 `(data_dir, requested -> rewritten)` 60s 节流一次，避免热路径同步 IO。
/// 调用方须先确认最终路由落入 Buddy CN 且未被降级/拒绝覆盖。
pub fn record_series_rewrite(
    data_dir: &Path,
    logger: &super::api_logger::ApiLogger,
    msg: &str,
) {
    logger.log_sched_event(msg);
    if should_emit_series_app_log(data_dir, msg) {
        crate::fs_utils::app_log(data_dir, &format!("[SCHED] wb_model_route {}", msg));
    }
}

/// 大小写不敏感剥离后缀；剥离后为空返回 None。
/// 按字符计数回推切分点（字节切片在多字节后缀 + 大小写转换改变字节长度时会
/// 越过字符边界导致 panic——审查修复：改为纯字符级切分，任何输入不 panic）
fn strip_suffix_ci(name: &str, suffix: &str) -> Option<String> {
    if suffix.is_empty() {
        return None;
    }
    let name_chars: Vec<char> = name.chars().collect();
    let suffix_chars: Vec<char> = suffix.chars().collect();
    if name_chars.len() <= suffix_chars.len() {
        return None;
    }
    let split = name_chars.len() - suffix_chars.len();
    let base: String = name_chars[..split].iter().collect();
    let tail: String = name_chars[split..].iter().collect();
    if !tail.to_lowercase().eq(&suffix.to_lowercase()) {
        return None;
    }
    if base.trim().is_empty() {
        return None;
    }
    Some(base.trim_end_matches(['-', '_']).to_string())
}

/// 跨池后缀剥离（issue #31 T3.1）：内置 `-thinking` 与自定义 `suffixes[]` 的
/// 纯字符串剥离（**不查 Buddy 目录**），返回 (基名, effort 提示)，按 resolve ④
/// 段同序匹配（内置优先）。供 dispatch 对 Trae-only 模型剥离后缀（基名是否可
/// 服务由 dispatch 查 Trae 模型列表判定）；Buddy 目录校验仍由 resolve ④ 段自理。
pub fn strip_route_suffix(name: &str, cfg: &WbRouteFile) -> Option<(String, Option<String>)> {
    if let Some(base) = strip_suffix_ci(name, BUILTIN_THINKING_SUFFIX) {
        return Some((base, Some(BUILTIN_THINKING_EFFORT.to_string())));
    }
    for s in &cfg.suffixes {
        if s.suffix.is_empty() {
            continue;
        }
        if let Some(base) = strip_suffix_ci(name, &s.suffix) {
            return Some((base, s.effort.clone()));
        }
    }
    None
}

/// 跨池 Max Mode 后缀剥离（issue #31 T4.2）：纯字符串剥离内置 `-max`（不查目录），
/// 返回基名（无 effort 提示——max_mode 与档位正交）。仅 dispatch Trae 分支调用，
/// 剥离成功不代表可服务：基名是否可由 Trae 提供由 dispatch 查 Trae 模型列表判定，
/// 整名命中列表的真模型（qwen3.8-max 等）由调用方守卫优先透传、不走本剥离
pub fn strip_max_suffix(name: &str) -> Option<String> {
    strip_suffix_ci(name, BUILTIN_MAX_SUFFIX)
}

/// 目录内倍率最低的模型（后台任务降级目标，T5.6③/F-65）；
/// 全目录倍率相同/为空时取首个。
/// issue #26：生产路由一律走白名单感知的 `cheapest_catalog_model_filtered`
/// issue #184 修复：rate = NaN 哨兵（动态目录元数据缺失）不参与比价——
/// NaN 与任何值 partial_cmp 均 None，min_by 视为相等，遍历序靠前的 NaN 条目
/// 会钉住"最小值"挡住其后真实更低倍率（如 glm-5.3-flash 0.06 挡住
/// deepseek-v4-flash 0.03），导致降级目标随机化。NaN 条目剔除后全空返回
/// None，调用方跳过降级保持原模型（比猜测更保守正确）。
pub fn cheapest_catalog_model_filtered(
    catalog: &[super::wb_catalog::WbModel],
    allowed: &dyn Fn(&str) -> bool,
) -> Option<String> {
    catalog
        .iter()
        .filter(|m| allowed(&m.id) && !m.rate.is_nan())
        .min_by(|a, b| a.rate.partial_cmp(&b.rate).unwrap_or(std::cmp::Ordering::Equal))
        .map(|m| m.id.clone())
}

/// 后台任务识别（标题/摘要类短请求，T5.6③/F-65）：
/// max_tokens ≤ 128、消息 ≤ 2 条、全部消息文本总长 ≤ 512 字符、无 tools。
/// 保守启发式：仅影响显式开启 wb_bg_downgrade 后的路由，误判代价 = 换低成本模型。
/// issue #239 收紧：①无 messages / 多轮对话（>2 条）不判后台——真对话误降级
/// 是本 issue 实证痛点；②带 tools 的 agent 请求不判后台——工具调用轮次
/// 常配小 max_tokens（如 64）但语义是代理执行，降级会破坏任务质量
pub fn is_background_task(body: &serde_json::Value) -> bool {
    if body.get("tools").is_some() {
        return false;
    }
    let Some(messages) = body.get("messages").and_then(|m| m.as_array()) else {
        return false;
    };
    if messages.len() > 2 {
        return false;
    }
    let max_tokens = body
        .get("max_tokens")
        .and_then(|v| v.as_u64())
        .or_else(|| body.get("max_completion_tokens").and_then(|v| v.as_u64()))
        .or_else(|| body.get("max_output_tokens").and_then(|v| v.as_u64()));
    let Some(mt) = max_tokens else { return false };
    if mt > 128 {
        return false;
    }
    let total_chars: usize = body
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .map(|msg| match msg.get("content") {
                    Some(serde_json::Value::String(s)) => s.chars().count(),
                    Some(serde_json::Value::Array(blocks)) => blocks
                        .iter()
                        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                        .map(|t| t.chars().count())
                        .sum(),
                    _ => 0,
                })
                .sum()
        })
        .unwrap_or(0);
    total_chars <= 512
}

// ==================== F-76④ 长上下文降档 ====================

/// 长上下文阈值（token 粗估）：观测请求均值 ~44.5k，取 2 倍以上并取整为 100k
pub const LONGCTX_TOKEN_THRESHOLD: u64 = 100_000;

/// 输入 token 粗估（F-76④）：消息文本总字符数 / 4（中英混合经验折算）。
/// 仅用于超阈值提示与降档路由判定，不做精确计费
pub fn estimate_input_tokens(body: &serde_json::Value) -> u64 {
    let total_chars: u64 = body
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .map(|msg| match msg.get("content") {
                    Some(serde_json::Value::String(s)) => s.chars().count() as u64,
                    Some(serde_json::Value::Array(blocks)) => blocks
                        .iter()
                        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                        .map(|t| t.chars().count() as u64)
                        .sum(),
                    _ => 0,
                })
                .sum()
        })
        .unwrap_or(0);
    total_chars / 4
}

// ==================== issue #26 白名单感知降级 ====================

/// 白名单感知的 flash 档降档：flash 子集先过 `allowed`，空则回退白名单内全局最低倍率
/// （issue #184 修复：NaN 哨兵同 `cheapest_catalog_model_filtered` 剔除，不参与比价）
pub fn flash_catalog_model_filtered(
    catalog: &[super::wb_catalog::WbModel],
    allowed: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let flash: Vec<&super::wb_catalog::WbModel> = catalog
        .iter()
        .filter(|m| m.id.to_lowercase().contains("flash") && allowed(&m.id) && !m.rate.is_nan())
        .collect();
    if flash.is_empty() {
        cheapest_catalog_model_filtered(catalog, allowed)
    } else {
        flash
            .iter()
            .min_by(|a, b| a.rate.partial_cmp(&b.rate).unwrap_or(std::cmp::Ordering::Equal))
            .map(|m| m.id.clone())
    }
}

/// 注入 effort 提示（T5.2 路由结果 → 请求体）：body 已带 reasoning_effort 时不覆盖
pub fn inject_effort_hint(body: &[u8], hint: &Option<String>) -> Vec<u8> {
    let Some(h) = hint.as_deref().filter(|s| !s.trim().is_empty()) else {
        return body.to_vec();
    };
    let mut obj: serde_json::Value = match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(v) if v.is_object() => v,
        _ => return body.to_vec(),
    };
    if obj.get("reasoning_effort").and_then(|v| v.as_str()).is_some() {
        return body.to_vec();
    }
    obj["reasoning_effort"] = serde_json::json!(h.trim());
    serde_json::to_vec(&obj).unwrap_or_else(|_| body.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_server::wb_catalog;
    use serde_json::json;

    fn catalog() -> Vec<wb_catalog::WbModel> {
        wb_catalog::builtin()
    }

    fn empty_cfg() -> WbRouteFile {
        WbRouteFile::default()
    }

    #[test]
    fn wildcard_matches_star_and_question() {
        assert!(wildcard_match("claude-*", "claude-sonnet-4"));
        assert!(wildcard_match("claude-*", "Claude-Sonnet-4"));
        assert!(wildcard_match("o1*", "o1-mini"));
        assert!(wildcard_match("model-?", "model-a"));
        assert!(!wildcard_match("model-?", "model-ab"));
        assert!(!wildcard_match("claude-*", "glm-5.3"));
        assert!(wildcard_match("*", "anything"));
    }

    #[test]
    fn direct_catalog_model_passes_through() {
        let r = resolve(&empty_cfg(), &catalog(), "glm-5.3");
        assert_eq!(r.stage, "direct");
        assert_eq!(r.model, "glm-5.3");
        assert!(r.effort_hint.is_none());
    }

    #[test]
    fn alias_maps_to_catalog_target() {
        let mut cfg = empty_cfg();
        cfg.aliases.insert("gpt-4o".into(), "GLM-5.3".into());
        let r = resolve(&cfg, &catalog(), "gpt-4o");
        assert_eq!(r.stage, "alias");
        assert_eq!(r.model, "glm-5.3");
        // 别名目标不在目录 → 视为未命中继续下探（内置系列 gpt-* → deepseek-v4-pro）
        let mut cfg2 = empty_cfg();
        cfg2.aliases.insert("gpt-4o".into(), "not-a-model".into());
        let r2 = resolve(&cfg2, &catalog(), "gpt-4o");
        assert_eq!(r2.stage, "series");
        assert_eq!(r2.model, "deepseek-v4-pro");
    }

    #[test]
    fn user_rules_override_builtin_series() {
        let mut cfg = empty_cfg();
        cfg.rules.push(RouteRule { pattern: "claude-*".into(), target: "kimi-k3-1".into() });
        let r = resolve(&cfg, &catalog(), "claude-sonnet-4");
        assert_eq!(r.stage, "rule");
        assert_eq!(r.model, "kimi-k3-1");
    }

    #[test]
    fn builtin_series_routes_families() {
        let r = resolve(&empty_cfg(), &catalog(), "claude-sonnet-4");
        assert_eq!(r.stage, "series");
        assert_eq!(r.model, "glm-5.3");
        let r = resolve(&empty_cfg(), &catalog(), "GPT-4o-mini");
        assert_eq!(r.model, "deepseek-v4-pro");
        let r = resolve(&empty_cfg(), &catalog(), "o3-mini");
        assert_eq!(r.model, "hy4");
    }

    // ---------- resolve_with_intl：Intl 目录直连（⓪） ----------

    /// Intl 真实模型原样透传：不得被内置系列通配改写成 CN 目录模型。
    /// 修复前 `gpt-*` → `deepseek-v4-pro`（Intl 池无此模型，上游 11102）、
    /// `gemini-*` → `glm-5.3`（静默换模型，响应 model 与请求不一致）
    #[test]
    fn intl_real_model_passes_through_when_intl_catalog_present() {
        let intl = wb_catalog::builtin_buddy_ai();
        let r = resolve_with_intl(&empty_cfg(), &catalog(), Some(&intl), "gpt-6-astra");
        assert_eq!(r.stage, "direct");
        assert_eq!(r.model, "gpt-6-astra");
        assert!(r.effort_hint.is_none());

        let r = resolve_with_intl(&empty_cfg(), &catalog(), Some(&intl), "gemini-3.5-flash");
        assert_eq!(r.stage, "direct");
        assert_eq!(r.model, "gemini-3.5-flash");
    }

    /// `intl` 为 None（国际档关闭 / CN-only 部署）→ 保持原四段语义，零行为变化
    #[test]
    fn intl_none_keeps_builtin_series_rewrite() {
        let r = resolve_with_intl(&empty_cfg(), &catalog(), None, "gpt-6-astra");
        assert_eq!(r.stage, "series");
        assert_eq!(r.model, "deepseek-v4-pro");
    }

    /// ① 别名 / ② 用户规则的优先级仍高于 ⓪ 直连（可显式覆盖 Intl 真实模型）
    #[test]
    fn alias_and_rule_still_override_intl_direct() {
        let intl = wb_catalog::builtin_buddy_ai();

        let mut cfg = empty_cfg();
        cfg.aliases.insert("gpt-6-astra".into(), "GLM-5.3".into());
        let r = resolve_with_intl(&cfg, &catalog(), Some(&intl), "gpt-6-astra");
        assert_eq!(r.stage, "alias");
        assert_eq!(r.model, "glm-5.3");

        let mut cfg2 = empty_cfg();
        cfg2.rules.push(RouteRule { pattern: "gemini-*".into(), target: "kimi-k3-1".into() });
        let r2 = resolve_with_intl(&cfg2, &catalog(), Some(&intl), "gemini-3.5-flash");
        assert_eq!(r2.stage, "rule");
        assert_eq!(r2.model, "kimi-k3-1");
    }

    /// ⓪ 只拦"目录里真有的名字"，目录外名字仍走 ③ 系列通配 / ④ 后缀
    #[test]
    fn intl_direct_does_not_swallow_series_or_suffix() {
        let intl = wb_catalog::builtin_buddy_ai();
        // 目录外 → 系列通配（客户端硬编码的老名字仍要靠它兜底）
        let r = resolve_with_intl(&empty_cfg(), &catalog(), Some(&intl), "gpt-4o");
        assert_eq!(r.stage, "series");
        assert_eq!(r.model, "deepseek-v4-pro");
        // 目录外 + 后缀 → 后缀剥离命中 CN 目录
        let r = resolve_with_intl(&empty_cfg(), &catalog(), Some(&intl), "glm-5.3-thinking");
        assert_eq!(r.stage, "suffix");
        assert_eq!(r.model, "glm-5.3");
        assert_eq!(r.effort_hint.as_deref(), Some("high"));
    }

    #[test]
    fn thinking_suffix_strips_and_injects_effort() {
        let r = resolve(&empty_cfg(), &catalog(), "glm-5.3-thinking");
        assert_eq!(r.stage, "suffix");
        assert_eq!(r.model, "glm-5.3");
        assert_eq!(r.effort_hint.as_deref(), Some("high"));
        // 基名不在目录 → 不命中（原样回落）
        let r = resolve(&empty_cfg(), &catalog(), "not-a-model-thinking");
        assert_eq!(r.stage, "direct");
        assert_eq!(r.model, "not-a-model-thinking");
    }

    #[test]
    fn multibyte_custom_suffix_is_safe() {
        // 审查修复回归：多字节后缀（含大小写转换会改变字节长度的 İ）不得 panic
        let mut cfg = empty_cfg();
        cfg.suffixes.push(RouteSuffix { suffix: "中".into(), effort: None });
        assert_eq!(strip_suffix_ci("glm-5.3中", "中").as_deref(), Some("glm-5.3"));
        let mut cfg2 = empty_cfg();
        cfg2.suffixes.push(RouteSuffix { suffix: "İ".into(), effort: None });
        let _ = strip_suffix_ci("modelİ", "İ"); // 任何输入不 panic 即达标
        assert_eq!(strip_suffix_ci("modelİ", "İ").as_deref(), Some("model"));
        // 大小写不敏感仍生效
        assert_eq!(strip_suffix_ci("HY4-THINKING", "-thinking").as_deref(), Some("HY4"));
    }

    #[test]
    fn custom_suffix_rules_apply_after_builtin() {
        let mut cfg = empty_cfg();
        cfg.suffixes.push(RouteSuffix { suffix: "-xhigh".into(), effort: Some("medium".into()) });
        let r = resolve(&cfg, &catalog(), "hy4-xhigh");
        assert_eq!(r.stage, "suffix");
        assert_eq!(r.model, "hy4");
        assert_eq!(r.effort_hint.as_deref(), Some("medium"));
    }

    #[test]
    fn unknown_model_falls_back_to_requested_name() {
        let r = resolve(&empty_cfg(), &catalog(), "totally-unknown");
        assert_eq!(r.stage, "direct");
        assert_eq!(r.model, "totally-unknown");
        assert!(r.effort_hint.is_none());
    }

    #[test]
    fn cheapest_model_is_lowest_rate() {
        let c = cheapest_catalog_model_filtered(&catalog(), &|_| true).unwrap();
        // hy4-preview 与 hy3 均限时免费（0.00），min_by 取目录首个命中 hy4-preview
        assert_eq!(c, "hy4-preview");
    }

    #[test]
    fn background_task_detection() {
        // 标题/摘要类短请求：小 max_tokens + 短文本
        let bg = json!({"max_tokens": 64, "messages":[{"role":"user","content":"总结一下"}]});
        assert!(is_background_task(&bg));
        // 大 max_tokens → 非后台
        let big = json!({"max_tokens": 4096, "messages":[{"role":"user","content":"短"}]});
        assert!(!is_background_task(&big));
        // 小 max_tokens 但长文本 → 非后台
        let long = json!({"max_tokens": 64, "messages":[{"role":"user","content":"x".repeat(600)}]});
        assert!(!is_background_task(&long));
        // 缺 max_tokens → 非后台
        let none = json!({"messages":[{"role":"user","content":"hi"}]});
        assert!(!is_background_task(&none));
        // max_completion_tokens（OpenAI 新字段）同样识别
        let mct = json!({"max_completion_tokens": 64, "messages":[{"role":"user","content":"总结"}]});
        assert!(is_background_task(&mct));
        // content blocks 形态
        let blocks = json!({"max_tokens": 100, "messages":[{"role":"user","content":[{"type":"text","text":"短"}]}]});
        assert!(is_background_task(&blocks));
        // issue #239 收紧：带 tools 的 agent 请求不判后台（工具轮次常配小 max_tokens）
        let tools = json!({"max_tokens": 64, "tools":[{"type":"function","function":{"name":"f"}}],
                           "messages":[{"role":"user","content":"总结"}]});
        assert!(!is_background_task(&tools));
        // issue #239 收紧：多轮对话（>2 条消息）不判后台
        let multi = json!({"max_tokens": 64, "messages":[
            {"role":"user","content":"a"},{"role":"assistant","content":"b"},{"role":"user","content":"c"}]});
        assert!(!is_background_task(&multi));
        // issue #239 收紧：无 messages（畸形体）不判后台
        let no_msgs = json!({"max_tokens": 64});
        assert!(!is_background_task(&no_msgs));
        // 两条消息（含 system 的标题生成形态）仍判后台
        let two = json!({"max_tokens": 64, "messages":[
            {"role":"system","content":"生成标题"},{"role":"user","content":"短文本"}]});
        assert!(is_background_task(&two));
    }

    #[test]
    fn effort_hint_injection_respects_existing() {
        let body = serde_json::to_vec(&json!({"model":"m","messages":[]})).unwrap();
        let out = inject_effort_hint(&body, &Some("high".into()));
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["reasoning_effort"], json!("high"));
        // 已有 effort 不覆盖
        let body2 = serde_json::to_vec(&json!({"reasoning_effort":"low","messages":[]})).unwrap();
        let out2 = inject_effort_hint(&body2, &Some("high".into()));
        let v2: serde_json::Value = serde_json::from_slice(&out2).unwrap();
        assert_eq!(v2["reasoning_effort"], json!("low"));
        // None 提示原样返回
        assert_eq!(inject_effort_hint(&body, &None), body);
    }

    /// 配置读取（SQLite 化 P2）：kv 缺失 → 空配置；写入后可读回
    #[test]
    fn load_config_kv_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "twa_route_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        // kv 缺失 → 空配置
        let empty = load_config(&dir);
        assert!(empty.aliases.is_empty() && empty.rules.is_empty());
        // 写入 kv → 读回
        crate::store::db(&dir)
            .kv_set("wb_model_route", &json!({"aliases": {"gpt-4o": "glm-5.3"}}))
            .unwrap();
        super::super::config_cache::invalidate(&dir, "wb_model_route");
        let cfg = load_config(&dir);
        assert_eq!(cfg.aliases.get("gpt-4o").map(String::as_str), Some("glm-5.3"));
        // 覆盖写入生效
        crate::store::db(&dir)
            .kv_set("wb_model_route", &json!({"aliases": {"claude-x": "hy4"}}))
            .unwrap();
        super::super::config_cache::invalidate(&dir, "wb_model_route");
        let cfg = load_config(&dir);
        assert!(cfg.aliases.contains_key("claude-x"));
        assert!(!cfg.aliases.contains_key("gpt-4o"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ==================== F-76④ 长上下文降档 ====================

    #[test]
    fn estimate_input_tokens_chars_over_four() {
        // 4 字符 ≈ 1 token：字符串 content 与 blocks content 均计入
        let body = json!({
            "messages": [
                {"role": "user", "content": "x".repeat(400)},
                {"role": "assistant", "content": [{"type": "text", "text": "y".repeat(200)}]},
            ]
        });
        assert_eq!(estimate_input_tokens(&body), 150);
        assert_eq!(estimate_input_tokens(&json!({})), 0);
        assert_eq!(estimate_input_tokens(&json!({"messages": "bad"})), 0);
    }

    #[test]
    fn flash_catalog_model_prefers_cheapest_flash() {
        fn m(id: &str, rate: f64) -> super::super::wb_catalog::WbModel {
            serde_json::from_value(json!({"id": id, "rate": rate})).unwrap()
        }
        // flash 档中最低倍率者胜
        let cat = vec![m("glm-5.3", 1.0), m("glm-5.3-flash", 0.5), m("glm-4-flash", 0.2)];
        assert_eq!(flash_catalog_model_filtered(&cat, &|_| true).as_deref(), Some("glm-4-flash"));
        // 无 flash 档 → 回退全局最低倍率
        let cat2 = vec![m("glm-5.3", 1.0), m("glm-5.2", 0.8)];
        assert_eq!(flash_catalog_model_filtered(&cat2, &|_| true).as_deref(), Some("glm-5.2"));
        // 空目录 → None
        assert_eq!(flash_catalog_model_filtered(&[], &|_| true), None);
    }

    // ==================== issue #26 白名单感知降级 ====================

    /// 白名单过滤的降级候选：过滤生效、交集为空返回 None（调用方跳过降级）
    #[test]
    fn whitelist_filtered_downgrade_targets() {
        fn m(id: &str, rate: f64) -> super::super::wb_catalog::WbModel {
            serde_json::from_value(json!({"id": id, "rate": rate})).unwrap()
        }
        let cat = vec![m("glm-5.3", 1.0), m("glm-5.3-flash", 0.5), m("glm-4-flash", 0.2)];
        // 过滤掉全局最低（glm-4-flash）→ cheapest 取剩余最低
        let allow = |id: &str| id != "glm-4-flash";
        assert_eq!(
            cheapest_catalog_model_filtered(&cat, &allow).as_deref(),
            Some("glm-5.3-flash")
        );
        // flash 子集过滤后仍命中
        assert_eq!(
            flash_catalog_model_filtered(&cat, &allow).as_deref(),
            Some("glm-5.3-flash")
        );
        // 全部被过滤 → None（跳过降级）
        let none: &dyn Fn(&str) -> bool = &|_| false;
        assert_eq!(cheapest_catalog_model_filtered(&cat, none), None);
        assert_eq!(flash_catalog_model_filtered(&cat, none), None);
        // flash 全被过滤 → 回退白名单内全局最低
        let no_flash = |id: &str| id != "glm-4-flash" && id != "glm-5.3-flash";
        assert_eq!(
            flash_catalog_model_filtered(&cat, &no_flash).as_deref(),
            Some("glm-5.3")
        );
        // 谓词 canonical 匹配（大小写不敏感场景由 whitelist_allows 承担，此处直传）
    }

    // ==================== issue #184 NaN 哨兵不参与降级比价 ====================

    /// issue #184：动态目录 rate=null → f64::NAN 哨兵（wb_catalog::deserialize_rate）。
    /// NaN 与任何值 partial_cmp 均 None → min_by 视为相等 → 遍历序先到者钉住最小值，
    /// 挡住其后真实更低倍率条目（复现：glm-5.3-flash 0.06 在前、deepseek-v4-flash
    /// 0.03 在后但 rate 缺失为 NaN → 修复前错误选中 glm-5.3-flash）。
    /// 修复后 NaN 条目剔除不参与比价；候选全 NaN → None（调用方跳过降级）。
    #[test]
    fn nan_rate_sentinel_excluded_from_downgrade_candidates() {
        fn m(id: &str, rate: f64) -> super::super::wb_catalog::WbModel {
            serde_json::from_value(json!({"id": id, "rate": rate})).unwrap()
        }
        // NaN 条目（遍历序在前）不得挡住其后更低倍率条目
        let cat = vec![
            m("glm-5.3-flash", 0.06),
            m("deepseek-v4-flash", f64::NAN), // 序列化回路等价于 rate=null
        ];
        assert_eq!(
            cheapest_catalog_model_filtered(&cat, &|_| true).as_deref(),
            Some("glm-5.3-flash"),
            "NaN 条目剔除后取剩余最低，而非遍历序钉住的 NaN 条目"
        );
        assert_eq!(
            flash_catalog_model_filtered(&cat, &|_| true).as_deref(),
            Some("glm-5.3-flash"),
            "flash 降档同规则：NaN 不参与比价"
        );
        // 更低倍率条目自身带 NaN → 仍取其余正常条目中的最低
        let cat2 = vec![m("a", 1.0), m("b", f64::NAN), m("c", 0.5)];
        assert_eq!(cheapest_catalog_model_filtered(&cat2, &|_| true).as_deref(), Some("c"));
        // 候选全为 NaN → None（调用方 unwrap_or 保持原模型 = 跳过降级）
        let cat_all_nan = vec![m("x", f64::NAN), m("y", f64::NAN)];
        assert_eq!(cheapest_catalog_model_filtered(&cat_all_nan, &|_| true), None);
        // null 反序列化等价 NaN 哨兵（deserialize_rate 通路回归）
        let with_null: Vec<super::super::wb_catalog::WbModel> =
            serde_json::from_value(json!([
                {"id": "glm-5.3-flash", "rate": 0.06},
                {"id": "deepseek-v4-flash", "rate": null},
            ]))
            .unwrap();
        assert_eq!(
            cheapest_catalog_model_filtered(&with_null, &|_| true).as_deref(),
            Some("glm-5.3-flash")
        );
    }

    /// T7 P2 / 审查 P2-3：命中 `builtin_series` 静默改写时：
    /// 1. `format_series_rewrite` 仅对 `stage == "series"` 返回可读摘要（direct / Intl 直连返回 None）；
    /// 2. `record_series_rewrite` 逐请求异步写入 `ApiLogger::log_sched_event`，而 `app.log` 按
    ///    `(data_dir, requested -> rewritten)` 60s 节流一次，避免热路径逐请求同步磁盘 IO。
    #[test]
    fn series_rewrite_logs_only_on_builtin_series_hit() {
        let dir = std::env::temp_dir().join(format!(
            "aiwork_wb_route_series_log_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let logger = super::super::api_logger::ApiLogger::new(dir.join("logs"));
        let cat = catalog();
        let intl_cat: Vec<super::super::wb_catalog::WbModel> =
            serde_json::from_value(json!([{"id": "gemini-3.8-flash", "rate": 0.1}])).unwrap();
        let cfg = empty_cfg();

        // 1. 命中 builtin_series：gemini-3.8-flash -> glm-5.3
        let r = resolve(&cfg, &cat, "gemini-3.8-flash");
        assert_eq!(r.stage, "series");
        assert_eq!(r.model, "glm-5.3");
        let summary = format_series_rewrite("gemini-3.8-flash", &r)
            .expect("series 改写应返回摘要");
        assert_eq!(summary, "rewrite: gemini-3.8-flash -> glm-5.3 (series)");

        // 2. 直连命中（direct）与 Intl 直连命中均不产生 series 改写摘要
        let r_direct = resolve(&cfg, &cat, "glm-5.3");
        assert_eq!(r_direct.stage, "direct");
        assert!(format_series_rewrite("glm-5.3", &r_direct).is_none());

        let r_intl = resolve_with_intl(&cfg, &cat, Some(&intl_cat), "gemini-3.8-flash");
        assert_eq!(r_intl.stage, "direct");
        assert_eq!(r_intl.model, "gemini-3.8-flash");
        assert!(format_series_rewrite("gemini-3.8-flash", &r_intl).is_none());

        // 3. 连续 3 次记录同一改写：异步 sched 日志记 3 条，app.log 仅节流写 1 条
        for _ in 0..3 {
            record_series_rewrite(&dir, &logger, &summary);
        }
        // 另一对改写（gpt-6.2-sol -> deepseek-v4-pro）不受前一对节流影响，app.log 写 1 条
        let r_gpt = resolve(&cfg, &cat, "gpt-6.2-sol");
        let summary_gpt = format_series_rewrite("gpt-6.2-sol", &r_gpt).unwrap();
        record_series_rewrite(&dir, &logger, &summary_gpt);

        let sched_logs: String = logger
            .list_dates(7)
            .into_iter()
            .filter_map(|d| logger.read_log(&d))
            .collect::<Vec<_>>()
            .join("\n");
        let sched_hits = sched_logs
            .matches("[SCHED] rewrite: gemini-3.8-flash -> glm-5.3 (series)")
            .count();
        assert_eq!(
            sched_hits, 3,
            "逐请求异步 [SCHED] 日志应完整保留每次命中: {sched_logs}"
        );
        assert!(
            sched_logs.contains("[SCHED] rewrite: gpt-6.2-sol -> deepseek-v4-pro (series)"),
            "第二对改写同样应进异步 [SCHED] 日志: {sched_logs}"
        );

        let app_log_text = std::fs::read_to_string(dir.join("logs").join("app.log"))
            .unwrap_or_default();
        let app_hits = app_log_text
            .matches("[SCHED] wb_model_route rewrite: gemini-3.8-flash -> glm-5.3 (series)")
            .count();
        assert_eq!(
            app_hits, 1,
            "app.log 应按 (requested, rewritten) 60s 节流仅落 1 条: {app_log_text}"
        );
        let app_gpt_hits = app_log_text
            .matches("[SCHED] wb_model_route rewrite: gpt-6.2-sol -> deepseek-v4-pro (series)")
            .count();
        assert_eq!(
            app_gpt_hits, 1,
            "不同改写对在 app.log 各自独立节流: {app_log_text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
