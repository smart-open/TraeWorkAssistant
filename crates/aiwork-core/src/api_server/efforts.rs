//! 统一思考档位（issue #31）
//!
//! 对外统一 OpenAI 风格档位（低→高）：`low < medium < high < xhigh`，
//! 下层池差异在边界适配：
//! - Trae wire 档位（2026-09 客户端实证，issue #31）：`light < high < extra_high`
//! - Buddy wire 档位：即统一档位（上游 OpenAI 兼容），恒等映射
//!
//! 两条口径：
//! - 声明（/v1/models、聚合目录）：各池支持的档位映射回统一空间后取**并集**；
//!   无实证数据的模型声明为空数组（诚实缺省，不按名称猜测）
//! - 请求（出口转换）：调度命中池后把统一档位转为该池 wire 值；不受支持时按
//!   「≤ 请求值的最大支持档位，否则最低档」降级；无实证数据（表外模型）合成
//!   默认不下发，显式客户端请求按统一→Trae 映射填充默认下发（trae_request_wire_fill，
//!   仅显式源走此路径，门控在 routes 层）

/// 统一档位序（与 wb_catalog::resolve_effort 既有降级链一致，含宽容入参）
pub const UNIFIED_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// Trae wire 档位序（低→高，实证）
pub const TRAE_ORDER: [&str; 3] = ["light", "high", "extra_high"];

/// 统一档位序位（未知值 → None，调用方按需兜底）
pub fn unified_rank(e: &str) -> Option<usize> {
    UNIFIED_ORDER.iter().position(|o| *o == e)
}

/// Trae wire 档位序位（未知值 → None）
pub fn trae_rank(e: &str) -> Option<usize> {
    TRAE_ORDER.iter().position(|o| *o == e)
}

/// 统一 → Trae wire（越界钳制两端；未知值按最低档，保守）。
/// 入口先 trim + 小写归一：外部 explicit 可能传 "High"/"HIGH" 等大小写变体，
/// 归一后命中 high 而非静默落最低档 light（内部 route_hint 本为小写，幂等）
pub fn unified_to_trae(unified: &str) -> &'static str {
    match unified.trim().to_lowercase().as_str() {
        "xhigh" | "max" => "extra_high",
        "high" => "high",
        _ => "light",
    }
}

/// Trae wire → 统一；未知 wire 值 → None（声明并集时丢弃，不猜测）
pub fn trae_to_unified(wire: &str) -> Option<&'static str> {
    match wire {
        "light" => Some("low"),
        "high" => Some("high"),
        "extra_high" => Some("xhigh"),
        _ => None,
    }
}

// ==================== L3 实证表（Trae，替代名称推断） ====================

/// Trae 思考档位权威配置表（issue #31；2027-01-02 从本机 Trae CN 客户端 `state.vscdb`
/// `model_list_map.solo_agent[].reasoning_effort_config` 提取，对应网关出站
/// `function=solo_agent` 分组；`canonical_id` 仅 trim+lowercase 不剥版本后缀，故
/// `deepseek-v4.1-flash-1214` 单列；保留历史兼容条目 `glm-5.2`，`kuka-t` /
/// `doubao-seed-2.2-turbo` 提前入表无害）：
/// - 3 档模型：`["light", "high", "extra_high"]`（统一空间 `["low", "high", "xhigh"]`）
/// - 2 档模型：`["light", "high"]`（统一空间 `["low", "high"]`）
/// 明确不支持思考的模型（`support_thinking=false`）见 [`TRAE_NO_THINKING_REF`]，不在本表；
/// 表外未知模型 = 无实证 → 声明空数组、合成默认不下发（勿按名称推断，issue #31 教训）。
pub const TRAE_EFFORTS_REF: [(&str, &[&str]); 23] = [
    // 3 档（light / high / extra_high）
    ("deepseek-v4-pro-official", &["light", "high", "extra_high"]),
    ("deepseek-v4.1-flash", &["light", "high", "extra_high"]),
    ("deepseek-v4.1-flash-1214", &["light", "high", "extra_high"]),
    ("glm-5.2", &["light", "high", "extra_high"]),
    ("glm-5.3", &["light", "high", "extra_high"]),
    ("glm-5.3-flash", &["light", "high", "extra_high"]),
    ("glm-5.3-flashx", &["light", "high", "extra_high"]),
    ("glm-5.4", &["light", "high", "extra_high"]),
    ("kimi-k3", &["light", "high", "extra_high"]),
    ("kimi-k3.1-pro", &["light", "high", "extra_high"]),
    ("kimi-k3.1-pro-highspeed", &["light", "high", "extra_high"]),
    ("kimi-k3.2-flash", &["light", "high", "extra_high"]),
    ("minimax-m3.1-flash", &["light", "high", "extra_high"]),
    ("minimax-m4", &["light", "high", "extra_high"]),
    ("minimax-m4-highspeed", &["light", "high", "extra_high"]),
    ("qwen3.8-flash", &["light", "high", "extra_high"]),
    ("qwen3.8-max", &["light", "high", "extra_high"]),
    ("qwen4-max", &["light", "high", "extra_high"]),
    ("kuka-t", &["light", "high", "extra_high"]),
    ("doubao-seed-2.2-turbo", &["light", "high", "extra_high"]),
    // 2 档（light / high）
    ("doubao-seed-2.1-turbo", &["light", "high"]),
    ("doubao-seed-code", &["light", "high"]),
    ("step-5-preview", &["light", "high"]),
];

/// Trae 明确不支持思考的模型表（2027-01-02 从本机 Trae CN 客户端 `state.vscdb`
/// `model_list_map.solo_agent` 提取：`support_thinking=false`，无档位选项）。
/// 这些模型不在 [`TRAE_EFFORTS_REF`] 中（`trae_supported_wire` / `trae_declared_unified`
/// 仍返回空数组），且出站不注入任何 `reasoning_effort_level`（含显式请求）。
pub const TRAE_NO_THINKING_REF: [&str; 3] = [
    "mimo-v2.6-flash",
    "mimo-v2.6-pro",
    "minimax-m3",
];

/// Trae 模型是否明确不支持思考（接受原始模型名，内部按 `canonical_id` 归一后查
/// [`TRAE_NO_THINKING_REF`]；与 `trae_supported_wire`/`trae_declared_unified` 不同，
/// 本函数不要求调用方预先归一）
pub fn trae_thinking_disabled(model: &str) -> bool {
    let id = super::unified_catalog::canonical_id(model);
    TRAE_NO_THINKING_REF.contains(&id.as_str())
}

/// Trae 模型支持的 wire 档位（canonical 查表；无实证 → 空数组）
pub fn trae_supported_wire(canonical: &str) -> Vec<String> {
    TRAE_EFFORTS_REF
        .iter()
        .find(|(id, _)| *id == canonical)
        .map(|(_, list)| list.iter().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

/// Trae 池声明（统一空间）：实证 wire 档位映射回统一档位，升序去重
pub fn trae_declared_unified(canonical: &str) -> Vec<String> {
    let mut out: Vec<String> = trae_supported_wire(canonical)
        .iter()
        .filter_map(|w| trae_to_unified(w).map(str::to_string))
        .collect();
    out.sort_by_key(|e| unified_rank(e).unwrap_or(usize::MAX));
    out.dedup();
    out
}

// ==================== L3 文档参考表（Trae Max Mode，issue #31 T4.1） ====================

/// Trae Max Mode 支持表（2026-09 T0.3 客户端实证 + docs.trae.cn/ide_max-mode）：
/// Max Mode 为请求级布尔字段 `is_max_mode:true` 注入（issue #38 实测：布尔 true
/// 可用，数值 1 被上游 4001 拒绝；客户端 `isMaxMode?1:0` 疑为 UI 门控表达式），
/// 非模型名变体；支持集取官方文档 Max Mode 1M 上下文档（原
/// unified_catalog::MAX_MODE_1M 占位迁入，单一事实源）。
/// 表外模型不注入（未知字段不冒进，与 effort 实证表同规）
///
/// glm-5.3-flash（issue #176，2026-11-03 实证补入）：官方客户端提供 Max 开关
/// （用户截图，开启后 1M）+ 官网同步声明 `context_window_tokens.max = 1M`
/// + 注入形态与 glm-5.3 同款（issue #38 矩阵 200），三证据闭环入表。
pub const TRAE_MAX_MODE_REF: [&str; 12] = [
    "doubao-seed-evolving",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "deepseek-v4-pro",
    "deepseek-v4-pro-official",
    "deepseek-v4-flash",
    "deepseek-v4-flash-official",
    "kimi-k3",
    "minimax-m3",
    "qwen3.8-max",
    "qwen-3.7-plus",
];

/// Trae 模型是否支持 Max Mode（canonical 查表；表外 → false 不注入）
pub fn trae_max_mode_supported(canonical: &str) -> bool {
    TRAE_MAX_MODE_REF.contains(&canonical)
}

// ==================== 降级与并集 ====================

/// 通用降级（自 wb_catalog::resolve_effort 抽出泛化）：适用于 supported 非空且
/// 不含 requested 的场景，返回「≤ 请求值的最大支持档位，否则最低档」。
/// `rank` 给出该空间的档位序（未知值按 usize::MAX，与既有语义一致）。
pub fn downgrade_by<F>(requested: &str, supported: &[String], rank: F) -> String
where
    F: Fn(&str) -> Option<usize>,
{
    let rk = |e: &str| rank(e).unwrap_or(usize::MAX);
    let req_rank = rk(requested);
    supported
        .iter()
        .filter(|e| rk(e) <= req_rank)
        .max_by_key(|e| rk(e))
        .or_else(|| supported.iter().min_by_key(|e| rk(e)))
        .cloned()
        .unwrap_or_else(|| requested.to_string())
}

/// 多源声明并集（统一空间）：去空 + 去重 + 按统一档位序升序（未知值排末尾）
pub fn declared_union(lists: &[Vec<String>]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for l in lists {
        for e in l {
            if !e.is_empty() && seen.insert(e.clone()) {
                out.push(e.clone());
            }
        }
    }
    out.sort_by_key(|e| unified_rank(e).unwrap_or(usize::MAX));
    out
}

// ==================== 请求出口转换（Trae 池） ====================

/// 统一档位请求 → Trae wire 档位（调度命中 Trae 池后调用）。
/// - 未请求（None/空）→ None（不下发，走上游默认，与 Buddy 语义一致）
/// - 无实证数据（supported 空）→ None（不下发，保持既有行为）
/// - 映射后精确命中 → 该 wire 值；否则按降级链取兼容值
pub fn trae_request_wire(requested: Option<&str>, supported_wire: &[String]) -> Option<String> {
    let req = requested.map(str::trim).filter(|s| !s.is_empty())?;
    if supported_wire.is_empty() {
        return None;
    }
    let wire = unified_to_trae(req);
    if supported_wire.iter().any(|e| e == wire) {
        return Some(wire.to_string());
    }
    Some(downgrade_by(wire, supported_wire, trae_rank))
}

/// 无实证模型（表外）显式请求的填充默认（buddy 独有档位场景）：不查实证表、
/// 不做降级（无表可降），统一→Trae 映射后直接下发（未知值按 unified_to_trae
/// 保守落最低档 light）。仅显式客户端请求调用；合成默认（路由提示/默认深度
/// 思考）不得走此路径——保持上游默认，避免全量表外模型请求行为变化。
/// 显式关闭空串（Anthropic thinking disabled 编码）→ None 不下发
pub fn trae_request_wire_fill(requested: Option<&str>) -> Option<String> {
    let req = requested.map(str::trim).filter(|s| !s.is_empty())?;
    Some(unified_to_trae(req).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t01_rank_orders() {
        assert_eq!(unified_rank("low"), Some(1));
        assert_eq!(unified_rank("xhigh"), Some(4));
        assert_eq!(unified_rank("bogus"), None);
        assert_eq!(trae_rank("light"), Some(0));
        assert_eq!(trae_rank("extra_high"), Some(2));
        assert_eq!(trae_rank("medium"), None);
    }

    #[test]
    fn t02_unified_trae_mapping() {
        assert_eq!(unified_to_trae("low"), "light");
        assert_eq!(unified_to_trae("medium"), "light"); // 降级兼容
        assert_eq!(unified_to_trae("high"), "high");
        assert_eq!(unified_to_trae("xhigh"), "extra_high");
        assert_eq!(unified_to_trae("minimal"), "light");
        assert_eq!(unified_to_trae("max"), "extra_high");
        // 大小写/空白归一（外部 explicit 变体不静默落 light）
        assert_eq!(unified_to_trae("HIGH"), "high");
        assert_eq!(unified_to_trae(" MAX "), "extra_high");
        assert_eq!(unified_to_trae("Bogus"), "light");
        assert_eq!(trae_to_unified("light"), Some("low"));
        assert_eq!(trae_to_unified("high"), Some("high"));
        assert_eq!(trae_to_unified("extra_high"), Some("xhigh"));
        assert_eq!(trae_to_unified("bogus"), None);
    }

    /// 权威配置表全量校验：20 个 3 档模型、3 个 2 档模型、3 个明确不支持思考模型，
    /// 以及表外未知模型（仍返回空且 `trae_thinking_disabled` 为 false）
    #[test]
    fn t03_trae_declared() {
        let tier3 = [
            "deepseek-v4-pro-official",
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash-1214",
            "glm-5.2",
            "glm-5.3",
            "glm-5.3-flash",
            "glm-5.3-flashx",
            "glm-5.4",
            "kimi-k3",
            "kimi-k3.1-pro",
            "kimi-k3.1-pro-highspeed",
            "kimi-k3.2-flash",
            "minimax-m3.1-flash",
            "minimax-m4",
            "minimax-m4-highspeed",
            "qwen3.8-flash",
            "qwen3.8-max",
            "qwen4-max",
            "kuka-t",
            "doubao-seed-2.2-turbo",
        ];
        let tier2 = [
            "doubao-seed-2.1-turbo",
            "doubao-seed-code",
            "step-5-preview",
        ];
        let no_thinking = [
            "mimo-v2.6-flash",
            "mimo-v2.6-pro",
            "minimax-m3",
        ];
        assert_eq!(TRAE_EFFORTS_REF.len(), tier3.len() + tier2.len());
        assert_eq!(TRAE_NO_THINKING_REF.len(), no_thinking.len());

        for id in tier3 {
            assert_eq!(
                trae_declared_unified(id),
                vec!["low".to_string(), "high".to_string(), "xhigh".to_string()],
                "{id}"
            );
            assert_eq!(
                trae_supported_wire(id),
                vec![
                    "light".to_string(),
                    "high".to_string(),
                    "extra_high".to_string(),
                ],
                "{id}"
            );
            assert!(!trae_thinking_disabled(id), "{id}");
        }

        for id in tier2 {
            assert_eq!(
                trae_declared_unified(id),
                vec!["low".to_string(), "high".to_string()],
                "{id}"
            );
            assert_eq!(
                trae_supported_wire(id),
                vec!["light".to_string(), "high".to_string()],
                "{id}"
            );
            assert!(!trae_thinking_disabled(id), "{id}");
        }

        for id in no_thinking {
            assert!(trae_thinking_disabled(id), "{id}");
            assert!(trae_declared_unified(id).is_empty(), "{id}");
            assert!(trae_supported_wire(id).is_empty(), "{id}");
        }
        // canonical 归一：大小写/前后空白同样命中
        assert!(trae_thinking_disabled(" MiMo-V2.6-Pro "));
        assert!(trae_thinking_disabled("MiniMax-M3"));

        // 表外未知模型：档位为空且不被判为 thinking_disabled
        assert!(trae_declared_unified("unknown-model").is_empty());
        assert!(trae_supported_wire("unknown-model").is_empty());
        assert!(!trae_thinking_disabled("unknown-model"));
        assert!(!trae_thinking_disabled(""));
    }

    /// 降级链：≤ 请求值的最大支持档位，否则最低档（自 wb resolve_effort 泛化）
    #[test]
    fn t04_downgrade_chain() {
        let sup: Vec<String> = ["low", "medium", "high"].iter().map(|s| s.to_string()).collect();
        assert_eq!(downgrade_by("xhigh", &sup, unified_rank), "high");
        assert_eq!(downgrade_by("medium", &sup, unified_rank), "medium");
        // 请求值低于全部支持档位 → 最低档
        assert_eq!(downgrade_by("minimal", &sup, unified_rank), "low");
        let hi: Vec<String> = ["high"].iter().map(|s| s.to_string()).collect();
        assert_eq!(downgrade_by("low", &hi, unified_rank), "high"); // 兜底最低档
        let wire: Vec<String> = ["light", "high", "extra_high"].iter().map(|s| s.to_string()).collect();
        assert_eq!(downgrade_by("extra_high", &wire, trae_rank), "extra_high");
        assert_eq!(downgrade_by("high", &wire, trae_rank), "high");
    }

    /// 出口转换：未请求 / 无实证 → None；3 档精确命中 + medium 降级 light；
    /// 2 档（light/high）下 xhigh/max 经 downgrade_by 降级到 high，medium/low → light
    #[test]
    fn t05_trae_request_wire() {
        let sup3: Vec<String> = ["light", "high", "extra_high"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(trae_request_wire(None, &sup3), None);
        assert_eq!(trae_request_wire(Some("  "), &sup3), None);
        assert_eq!(trae_request_wire(Some("high"), &sup3), Some("high".into()));
        assert_eq!(trae_request_wire(Some("xhigh"), &sup3), Some("extra_high".into()));
        assert_eq!(trae_request_wire(Some("medium"), &sup3), Some("light".into()));
        assert_eq!(trae_request_wire(Some("low"), &sup3), Some("light".into()));
        // 2 档模型：xhigh/max 降到 high，medium/low 落 light
        let sup2: Vec<String> = ["light", "high"].iter().map(|s| s.to_string()).collect();
        assert_eq!(trae_request_wire(Some("xhigh"), &sup2), Some("high".into()));
        assert_eq!(trae_request_wire(Some("max"), &sup2), Some("high".into()));
        assert_eq!(trae_request_wire(Some("high"), &sup2), Some("high".into()));
        assert_eq!(trae_request_wire(Some("medium"), &sup2), Some("light".into()));
        assert_eq!(trae_request_wire(Some("low"), &sup2), Some("light".into()));
        // 无实证模型不走降级链（合成默认不下发；显式源走 t08 填充默认）
        assert_eq!(trae_request_wire(Some("high"), &[]), None);
    }

    /// 表外填充默认（buddy 独有档位场景）：显式请求按统一→Trae 映射直接下发
    /// （无表可降）；未请求/空白/显式关闭空串 → None
    #[test]
    fn t08_trae_fill_default() {
        assert_eq!(trae_request_wire_fill(None), None);
        assert_eq!(trae_request_wire_fill(Some("  ")), None);
        assert_eq!(trae_request_wire_fill(Some("high")), Some("high".into()));
        assert_eq!(trae_request_wire_fill(Some("xhigh")), Some("extra_high".into()));
        assert_eq!(trae_request_wire_fill(Some("medium")), Some("light".into()));
        assert_eq!(trae_request_wire_fill(Some(" MAX ")), Some("extra_high".into()));
        // 显式关闭空串 → None
        assert_eq!(trae_request_wire_fill(Some("")), None);
    }

    /// 并集：去空去重 + 统一序升序；空输入 → 空
    #[test]
    fn t06_declared_union() {
        let a = vec!["high".to_string(), "low".to_string()];
        let b = vec!["medium".to_string(), "low".to_string(), "".to_string()];
        assert_eq!(
            declared_union(&[a, b]),
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        assert!(declared_union(&[vec![], vec![]]).is_empty());
    }

    /// Max Mode 支持表：表内命中；表外/空串不命中
    #[test]
    fn t07_max_mode_supported() {
        assert!(trae_max_mode_supported("glm-5.3"));
        assert!(trae_max_mode_supported("glm-5.3-flash"));
        assert!(trae_max_mode_supported("qwen3.8-max"));
        assert!(trae_max_mode_supported("doubao-seed-evolving"));
        assert!(!trae_max_mode_supported("doubao-seed-code"));
        assert!(!trae_max_mode_supported("glm-5.3-flashx"));
        assert!(!trae_max_mode_supported(""));
    }
}
