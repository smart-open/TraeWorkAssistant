//! 统一模型目录（unified-api-gateway-design §3）
//!
//! 派生聚合视图：不落盘第三份目录，实时合并两个源——
//! - 源1 `data/api_models.json`（Trae 官网同步 + 内置补位，models_sync）
//! - 源2 `data/wb_model_catalog.json`（Buddy 目录，wb_catalog；对外标识 buddy）
//!
//! Trae 侧元数据四层来源（§3.2，逐级兜底）：
//! - L1 人工维护：`data/trae_model_meta.json` 覆盖层（键 canonical_id），官网同步永不覆盖
//! - L2 官网同步：api_models.json 条目扩展字段（ModelOption serde default，宽容解析；
//!   context 双口径独立记录——context_length=dev 实际请求槽、context_length_max=max 声明槽）
//! - L3 文档参考值：内置表（主条目诚实兜底 128K、倍率初始参考、
//!   思考档位实证表 efforts::TRAE_EFFORTS_REF、Max Mode 支持表
//!   efforts::TRAE_MAX_MODE_REF——1M 仅 is_max_mode 请求级字段可达，
//!   T0.3 实证后无静态 -max 条目形态，不做 1M 静态声明）
//! - L4 名称推断：仅图片支持（Code/Flash 不支持、Seed/数字+V 支持）；思考档位
//!   已停用名称推断（issue #31：推断值与真实档位不符），无实证 → 空数组
//!
//! 归并键 `canonical_id()` 三处统一：目录归并 / dispatch_policy.per_model /
//! trae_model_meta 覆盖层（§3.3 #1），防止规则漂移。
//!
//! 档位口径（issue #31，统一空间见 efforts 模块）：Trae 侧 L1/L2/L3 值一律
//! 归一到统一档位（wire light/high/extra_high → low/high/xhigh）；双源条目
//! 顶层 efforts = 各池映射后取并集，context_length 按调度命中侧选定
//! （issue #38-4：WB 池未启用时残留快照不得拖低声明）。

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::dispatch::TargetPool;
use super::models_sync::{self, ModelOption};
use super::wb_catalog::{self, WbModel};

/// 归并键：trim + 小写（与 wb_catalog::find 语义一致，§3.3 #1）
pub fn canonical_id(id: &str) -> String {
    id.trim().to_lowercase()
}

// ==================== L3 文档参考值（随版本更新维护，§3.2） ====================

/// L3：主条目诚实兜底 128K（与旧 /v1/models 默认一致）——L2 dev 口径缺失时的
/// 保守声明，不冒充实际窗口。1M 上下文档仅 Max Mode 通道（efforts::TRAE_MAX_MODE_REF
/// 门控 is_max_mode:true 请求级注入，T0.3 实证无静态 -max 模型条目形态）可达，故主条目
/// 不做 1M 静态声明；原 MAX_MODE_1M/CTX_1M 占位随 T4.1 迁入 efforts::TRAE_MAX_MODE_REF
/// （单一事实源）
const CTX_128K: u64 = 131_072;

/// 倍率初始参考（客户端下拉实测，随官网同步覆盖，§3.2）。
/// 审查补充（2026-09-13）：本机 api_models.json 官网同步从未带出 rate（L2 恒 None），
/// 下列 5 个模型三层兜底全空 → 帮助列表倍率恒"—"。按官方上线公告/社区实测帖补齐：
/// - qwen3.8-max 1.50x：forum.trae.cn/t/topic/175814（官方上线公告 2026-08-13）
/// - qwen3.8-flash 0.08x：forum.trae.cn/t/topic/178258（官方上线公告 2026-08-27）
/// - kimi-k2.6 0.69 / minimax-m3 0.26 / qwen-3.7-plus 0.25：
///   forum.trae.cn/t/topic/175456（社区实测帖 2026-08-11）
/// 注意：该帖与其余 RATE_REF 值存在口径差异（如 glm-5.2 0.40 vs 0.78），为不覆盖
/// 原有"客户端下拉实测"口径，仅补缺失条目、不改既有值。
const RATE_REF: [(&str, f64); 18] = [
    ("doubao-seed-evolving", 0.08),
    ("doubao-seed-2.1-pro", 0.08),
    ("doubao-seed-2.1-turbo", 0.20),
    ("doubao-seed-code", 0.06),
    ("glm-5.3-flash", 0.06),
    ("glm-5.3", 0.78),
    ("glm-5.2", 0.78),
    ("deepseek-v4-flash", 0.16),
    ("deepseek-v4-flash-official", 0.16),
    ("deepseek-v4-pro", 0.72),
    ("deepseek-v4-pro-official", 0.72),
    ("kimi-k3", 1.83),
    ("kimi-k2.7-code", 0.83),
    ("kimi-k2.6", 0.69),
    ("minimax-m3", 0.26),
    ("qwen-3.7-plus", 0.25),
    ("qwen3.8-flash", 0.08),
    ("qwen3.8-max", 1.50),
];

fn doc_rate(canonical: &str) -> Option<f64> {
    RATE_REF
        .iter()
        .find(|(id, _)| *id == canonical)
        .map(|(_, r)| *r)
}

// ==================== L4 名称推断（可被 L1–L3 覆盖，§3.2） ====================

/// 档位值归一到统一空间（issue #31）：Trae wire 值（light/high/extra_high）映射
/// 统一档位；已是统一档位的原样保留；未知值丢弃（声明口径不含猜测值）。
/// 去空 + 去重 + 按统一档位序升序。
fn normalize_unified_efforts(list: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for e in list {
        let e = e.trim().to_lowercase();
        if e.is_empty() {
            continue;
        }
        let unified = super::efforts::trae_to_unified(&e)
            .map(str::to_string)
            .or_else(|| super::efforts::unified_rank(&e).map(|_| e.clone()));
        if let Some(u) = unified {
            if seen.insert(u.clone()) {
                out.push(u);
            }
        }
    }
    out.sort_by_key(|e| super::efforts::unified_rank(e).unwrap_or(usize::MAX));
    out
}

/// 图片支持推断：Code / Flash 系列明确不支持（优先判定，如 Seed-Code）；
/// Seed 系列（豆包多模态）与名称含「数字+V」（如 GLM-5V-Turbo）支持；未知 → None（显示 —）
fn infer_supports_image(canonical: &str) -> Option<bool> {
    if canonical.contains("code") || canonical.contains("flash") {
        return Some(false);
    }
    if canonical.contains("seed") {
        return Some(true);
    }
    let has_vision_v = canonical
        .as_bytes()
        .windows(2)
        .any(|w| w[0].is_ascii_digit() && w[1] == b'v');
    if has_vision_v {
        return Some(true);
    }
    None
}

/// 供应商系列推断（按 canonical 前缀；未知 → 空串，前端显示 —）
fn vendor_of(canonical: &str) -> &'static str {
    for (prefix, vendor) in [
        ("glm-", "智谱"),
        ("deepseek", "DeepSeek"),
        ("kimi", "Moonshot"),
        ("doubao", "字节·豆包"),
        ("hy3", "腾讯·混元"),
        ("hy4", "腾讯·混元"),
        ("qwen", "阿里·通义"),
        ("minimax", "MiniMax"),
        ("claude", "Anthropic"),
        ("gemini", "Google"),
        ("grok", "xAI"),
        ("gpt", "OpenAI"),
        ("o1", "OpenAI"),
        ("o3", "OpenAI"),
        // 2026-10-10 产品确认（main 10627d0 移植）：Space-Bunny（太空兔）为
        // MiniMax 模型、MiMo 为小米自研大模型系列
        ("space-bunny", "MiniMax"),
        ("spacebunny", "MiniMax"),
        ("mimo", "小米"),
        // 2026-11-24：CodeArts 目录实测模型 openpangu-2.0-flash/pro、openpangu-2.1-pro，
        // 供应商为华为盘古（OpenPangu 系列）
        ("openpangu", "华为盘古"),
    ] {
        if canonical.starts_with(prefix) {
            return vendor;
        }
    }
    ""
}

// ==================== L1 人工维护覆盖层（trae_model_meta.json，§6.1） ====================

/// L1 覆盖层条目（编辑弹框落盘；None = 该字段未人工指定，交由下层兜底）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TraeModelMeta {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub rate: Option<f64>,
    #[serde(default)]
    pub efforts: Option<Vec<String>>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub supports_image: Option<bool>,
    /// 渠道内单模型开关（issue #145）：None = 默认启用；Some(false) = 禁用该模型
    ///（目录保留条目并标记 disabled，dispatch 不再路由到 Trae 源）
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// 读取 L1 覆盖层（键 canonical_id；缺失/损坏回退空表）。
/// SQLite 化（P2）：data/trae_model_meta.json → kv `trae_model_meta`。
/// dispatch 热路径读取，经 config_cache 缓存（写路径 meta_set/meta_clear 显式失效）
pub fn load_meta(data_dir: &Path) -> HashMap<String, TraeModelMeta> {
    super::config_cache::get_or_load(data_dir, "trae_model_meta", || {
        crate::store::db(data_dir).kv_get("trae_model_meta")
    })
}

/// L1 写入（upsert；编辑弹框整条覆盖，官网同步不触碰本文件）
pub fn meta_set(data_dir: &Path, model: &str, meta: TraeModelMeta) -> Result<(), String> {
    let id = canonical_id(model);
    if id.is_empty() {
        return Err("模型 ID 不能为空".into());
    }
    let mut map = load_meta(data_dir);
    map.insert(id, meta);
    let res = crate::store::db(data_dir).kv_set("trae_model_meta", &map);
    super::config_cache::invalidate(data_dir, "trae_model_meta");
    res
}

/// L1 清除（恢复自动来源链 L2→L3→L4）；返回是否确有删除
pub fn meta_clear(data_dir: &Path, model: &str) -> Result<bool, String> {
    let id = canonical_id(model);
    let mut map = load_meta(data_dir);
    let removed = map.remove(&id).is_some();
    if removed {
        crate::store::db(data_dir).kv_set("trae_model_meta", &map)?;
        super::config_cache::invalidate(data_dir, "trae_model_meta");
    }
    Ok(removed)
}

// ==================== 全局模型白名单（issue #26） ====================

/// 读取全局模型白名单（kv `model_whitelist`，Vec<canonical_id>；缺失/空 = 不限）。
/// 准入校验在每请求热路径上，经 config_cache 缓存；写路径显式失效
pub fn load_whitelist(data_dir: &Path) -> Vec<String> {
    super::config_cache::get_or_load(data_dir, "model_whitelist", || {
        crate::store::db(data_dir).kv_get("model_whitelist")
    })
}

/// 白名单准入判定：空名单 = 不限；请求模型名 canonical 化后精确匹配
pub fn whitelist_allows(list: &[String], model: &str) -> bool {
    list.is_empty() || list.iter().any(|w| *w == canonical_id(model))
}

/// 保存白名单（canonical 归一 + 去空 + 去重保序）；返回归一后的生效列表。
/// 目录未收录的条目允许保存（模型下架/目录同步前的历史勾选仍可表达）
pub fn save_whitelist(data_dir: &Path, models: &[String]) -> Result<Vec<String>, String> {
    let mut seen = std::collections::HashSet::new();
    let out: Vec<String> = models
        .iter()
        .map(|m| canonical_id(m))
        .filter(|c| !c.is_empty() && seen.insert(c.clone()))
        .collect();
    crate::store::db(data_dir).kv_set("model_whitelist", &out)?;
    super::config_cache::invalidate(data_dir, "model_whitelist");
    Ok(out)
}

/// 聚合目录 ∩ 白名单（GET /v1/models 对外目录用）；
/// 管理端 api_unified_models 不过滤（需全量 + 白名单状态展示）。
/// 旧签名：不合并 Qoder 源（既有调用方/测试零变化）
#[allow(dead_code)] // 旧签名包装：生产调用方已迁 _ex，测试仍消费
pub fn unified_models_whitelisted(
    data_dir: &Path,
    wb_enabled: bool,
    trae_ok: bool,
    buddy_ok: bool,
) -> Vec<UnifiedModel> {
    unified_models_whitelisted_ex(data_dir, wb_enabled, trae_ok, buddy_ok, None, None, false, None)
}

/// 同 [`unified_models_whitelisted`]，`qoder = Some((开关, 池健康))` 时合并
/// Qoder 目录（p3-3：HTTP /v1/models 端点传入，管理端/测试传 None）；
/// `buddy_ai = Some((开关, 池健康))` 时合并 buddy-ai 国际静态目录（阶段 2 审查修复：
/// Intl 专属模型入对外目录，白名单可管理；传 None = 既有调用方/测试零变化）；
/// `qoder_flash_free`：Qwen3.8-Flash 免费活动覆盖开关（issue #111，与取号/
/// 排序同口径，旧签名包装传 false 测试零变化）
pub fn unified_models_whitelisted_ex(
    data_dir: &Path,
    wb_enabled: bool,
    trae_ok: bool,
    buddy_ok: bool,
    qoder: Option<(bool, bool)>,
    buddy_ai: Option<(bool, bool)>,
    qoder_flash_free: bool,
    codearts: Option<(bool, bool)>,
) -> Vec<UnifiedModel> {
    let wl = load_whitelist(data_dir);
    unified_models_ex(
        data_dir,
        wb_enabled,
        trae_ok,
        buddy_ok,
        qoder,
        buddy_ai,
        qoder_flash_free,
        codearts,
    )
        .into_iter()
        .filter(|m| whitelist_allows(&wl, &m.id))
        .collect()
}

// ==================== 统一目录聚合（§3.1/§3.3） ====================

/// 单池来源（`enabled` 为运行时派生标记：wb_enabled / 账号池健康，不落盘 §3.3 #5；
/// `disabled` 为 L1 显式静态禁用（issue #145 渠道内单模型开关，meta.enabled=false），
/// 与运行时 enabled 徽章不同构：disabled 源不参与调度且 /v1/models 不对外发布，
/// 管理端仍全量可见以便重新启用）
#[derive(Debug, Clone, Serialize)]
pub struct UnifiedSource {
    pub pool: &'static str,
    pub rate: Option<f64>,
    pub enabled: bool,
    pub disabled: bool,
    /// 该来源池自身声明的思考档位（统一档位空间，去重排序）；无声明 = 空数组
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// 自定义模型上游组的目录聚合中间态（P1：同 canonical 多条合并为单行）——
/// rate 取组内最小、vendor/img/ctx/mt 取首个 enabled 条目、enabled = 组内任一 enabled
struct CustomGroupAgg {
    name: String,
    rate: Option<f64>,
    enabled: bool,
    vendor: String,
    img: bool,
    ctx: Option<u64>,
    mt: Option<u64>,
}

/// 统一目录条目（api_unified_models 命令 / GET /v1/models 共用）
#[derive(Debug, Clone, Serialize)]
pub struct UnifiedModel {
    pub id: String,
    /// 展示名：L1 人工 label 绝对优先；否则双源按调度策略命中侧（trae 侧含 L2 label）
    pub display: String,
    /// 供应商：自定义模型用户填写值优先；否则按模型名系列推断（未知为空串，前端显示 —）
    pub vendor: String,
    /// 地区归属（Qoder 双区特有 cn|global，qoder_upstream::list 注入；非 Qoder 源恒 None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// 实际生效倍率 = 当前调度策略命中的来源侧（§3.1），非"最优值"
    pub rate: Option<f64>,
    /// 思考档位（双语义合并展示，§3.1 注：仅 Buddy 池作为请求参数下发）
    pub efforts: Vec<String>,
    /// Max Mode 支持（Trae 池 1M 上下文，efforts::TRAE_MAX_MODE_REF 查表）：
    /// 含 Trae 源的条目按表标记；Buddy/自定义单源条目恒 false（Max Mode 仅 Trae 管线注入）
    pub max_mode: bool,
    pub context_length: Option<u64>,
    pub max_tokens: Option<u64>,
    pub supports_image: Option<bool>,
    pub sources: Vec<UnifiedSource>,
    /// L1 人工维护标记（编辑标记展示用，§6.1）
    pub manual: bool,
}

/// Trae 单源条目（四层兜底解析结果）
struct TraeEntry {
    id: String,
    display: String,
    rate: Option<f64>,
    efforts: Vec<String>,
    context_length: Option<u64>,
    max_tokens: Option<u64>,
    supports_image: Option<bool>,
}

/// 四层链解析 Trae 条目：L1 覆盖层 → L2 条目扩展字段 → L3 文档表（无 L4 档位猜测）
fn trae_entry_of(m: &ModelOption, l1: Option<&TraeModelMeta>) -> TraeEntry {
    let canonical = canonical_id(&m.id);
    // rate: L1 → L2 → L3
    let rate = l1
        .and_then(|l| l.rate)
        .or(m.rate)
        .or_else(|| doc_rate(&canonical));
    // efforts: L1 → L2 → L3 实证表（TRAE_EFFORTS_REF）。
    // L4 名称推断已停用（issue #31：light/high/extra_high 与名称推断的
    // low/medium/high 不符），无实证 → 空数组；全链归一到统一档位空间。
    // 回退判断基于「归一后非空」而非原始值：L2 官网同步返回非空但全为未知
    // 档位字面量（脏数据）时不得遮蔽 L3 实证表（归一为空 = 视为未声明）
    let efforts = l1
        .and_then(|l| l.efforts.clone())
        .filter(|e| !e.is_empty())
        .map(normalize_unified_efforts)
        .filter(|e| !e.is_empty())
        .or_else(|| {
            let normalized = normalize_unified_efforts(m.efforts.clone());
            (!normalized.is_empty()).then_some(normalized)
        })
        .unwrap_or_else(|| super::efforts::trae_declared_unified(&canonical));
    // context: L1 → L2（models_sync 双口径的 dev 实际请求槽）→ L3 诚实兜底 128K。
    // issue #31：主条目不做 1M 静态声明——实际请求走 __dev 通道，1M 仅 Max Mode
    // 请求级字段（is_max_mode:true，efforts::TRAE_MAX_MODE_REF 门控）可达
    let context_length = Some(
        l1.and_then(|l| l.context_length)
            .or(m.context_length)
            .unwrap_or(CTX_128K),
    );
    // max_tokens: L1 → L2（ModelOption 无此字段）→ 无兜底（显示 —）
    let max_tokens = l1.and_then(|l| l.max_tokens);
    // image: L1 → L2 → L4
    let supports_image = l1
        .and_then(|l| l.supports_image)
        .or(m.supports_image)
        .or_else(|| infer_supports_image(&canonical));
    let display = l1
        .and_then(|l| l.label.clone())
        .unwrap_or_else(|| m.label.clone());
    TraeEntry {
        id: m.id.clone(),
        display,
        rate,
        efforts,
        context_length,
        max_tokens,
        supports_image,
    }
}

/// wb 目录倍率：原始值透传，0 = 免费声明（与调度层「wb 原始值 0 = 免费」同语义；
/// 此前 0 丢为 None 会导致 Buddy 免费模型被当未声明后置/退源）
fn wb_rate(m: &WbModel) -> Option<f64> {
    Some(m.rate)
}

/// 聚合统一目录（纯派生，实时计算）。
///
/// `wb_enabled`：Buddy 源总开关；`trae_ok` / `buddy_ok`：两池是否存在可选账号
/// （§3.3 #5 运行时派生，调用方按需取值——HTTP 端点用实时池，命令在服务未运行时放宽）。
/// 旧签名包装：不合并 Qoder 源（既有调用方/测试零变化）
#[allow(dead_code)] // 旧签名包装：生产调用方已迁 _ex，测试仍消费
pub fn unified_models(
    data_dir: &Path,
    wb_enabled: bool,
    trae_ok: bool,
    buddy_ok: bool,
) -> Vec<UnifiedModel> {
    unified_models_ex(data_dir, wb_enabled, trae_ok, buddy_ok, None, None, false, None)
}

/// 同 [`unified_models`]，`qoder = Some((开关, 池健康))` 时合并 Qoder 目录：
/// 条目始终入表（镜像 WB 内置目录语义），`enabled` 徽章 = 开关 && 池健康。
/// `buddy_ai = Some((开关, 池健康))` 时合并 buddy-ai 国际静态目录（阶段 2 审查修复：
/// Intl 专属模型入对外目录；传 None = 既有调用方/测试零变化）。
/// `qoder_flash_free`：Qwen3.8-Flash 免费活动覆盖（issue #111，旧签名包装传 false）
pub fn unified_models_ex(
    data_dir: &Path,
    wb_enabled: bool,
    trae_ok: bool,
    buddy_ok: bool,
    qoder: Option<(bool, bool)>,
    buddy_ai: Option<(bool, bool)>,
    qoder_flash_free: bool,
    codearts: Option<(bool, bool)>,
) -> Vec<UnifiedModel> {
    let l1 = load_meta(data_dir);
    // 注（issue #38-4 排查决策）：Trae 侧快照（kv api_models）无条件参与聚合，
    // trae_ok=false 仅置 enabled 徽章、不过滤条目——Trae 池健康是瞬时状态，
    // 过滤会导致 /v1/models 随账号冷却抖动；池不可用的信号由 sources[].enabled
    // 传递（与 buddy-only 过滤依赖稳定的 wb_enabled 设置开关不同构）
    let trae_list = models_sync::load_models(data_dir);
    let wb_list = wb_catalog::load(data_dir);

    let enabled_of = |pool: TargetPool| match pool {
        TargetPool::Trae => trae_ok,
        TargetPool::Buddy => wb_enabled && buddy_ok,
        // buddy-ai：开关 && 池健康（调用方未提供旗标时该源不参与聚合）
        TargetPool::BuddyAi => buddy_ai.map_or(false, |(e, ok)| e && ok),
        // 自定义模型可用性 = 条目 enabled（find_enabled 只回 enabled 条目）
        TargetPool::Custom => true,
        // Qoder：开关 && 池健康（调用方未提供旗标时该源不参与聚合）
        TargetPool::Qoder => qoder.map_or(false, |(e, ok)| e && ok),
        // CodeArts：开关 && 池健康（同 Qoder 口径，未提供旗标时不参与聚合）
        TargetPool::CodeArts => codearts.map_or(false, |(e, ok)| e && ok),
    };

    let mut order: Vec<String> = Vec::new();
    let mut acc: HashMap<String, UnifiedModel> = HashMap::new();
    // 双源条目的 Buddy 侧候选值：顶层 display / supports_image 不再合并时无条件取 WB，
    // 而是由末段按调度策略命中侧选定（与 rate 同源，§3.1/§3.3 #2）
    let mut buddy_disp: HashMap<String, String> = HashMap::new();
    let mut buddy_img: HashMap<String, bool> = HashMap::new();
    // Buddy 侧上下文候选值：由末段按调度策略命中侧选定（issue #38-4，
    // WB 池未启用时残留快照数值不得拖低双源条目的上下文声明）
    let mut buddy_ctx: HashMap<String, u64> = HashMap::new();
    // Qoder 侧候选值（审查修复，镜像 buddy_ctx 模式）：context/max_tokens/
    // supports_images 由末段按命中侧（hit == qoder）选定——原实现合并时无条件
    // 覆盖 context/max_tokens、丢弃 supportsImages，Qoder 池禁用时残留声明
    // 仍拖低多源条目
    let mut qoder_ctx: HashMap<String, u64> = HashMap::new();
    let mut qoder_mt: HashMap<String, u64> = HashMap::new();
    let mut qoder_img: HashMap<String, bool> = HashMap::new();
    // CodeArts 侧候选值（同 qoder 模式）：context_length/supports_image 由末段
    // 按命中侧（hit == codearts）选定——合并时无条件覆盖会把禁用态目录的残留
    // 声明拖进多源条目
    let mut codearts_ctx: HashMap<String, u64> = HashMap::new();
    let mut codearts_img: HashMap<String, bool> = HashMap::new();
    // 自定义模型供应商（canonical → 用户填写值；聚合末段优先于系列推断）
    let mut custom_vendor: HashMap<String, String> = HashMap::new();
    // Custom 侧候选值（审查修复，镜像 buddy_ctx/qoder_ctx 模式）：context/
    // max_tokens/supports_image 由末段按命中侧（hit == custom）选定——v3 起
    // custom 不再「命中即直达」（候选序尾部兜底），合并时无条件覆盖会让多源
    // 条目在命中 Trae/Buddy 时仍展示 custom 侧声明
    let mut custom_ctx: HashMap<String, u64> = HashMap::new();
    let mut custom_mt: HashMap<String, u64> = HashMap::new();
    let mut custom_img: HashMap<String, bool> = HashMap::new();

    // 源1：Trae（先入者；同 canonical 的 wb 条目随后合并）
    for m in &trae_list {
        let canonical = canonical_id(&m.id);
        if canonical.is_empty() || acc.contains_key(&canonical) {
            continue;
        }
        order.push(canonical.clone());
        let t_meta = l1.get(&canonical);
        let t = trae_entry_of(m, t_meta);
        acc.insert(
            canonical.clone(),
            UnifiedModel {
                id: t.id.clone(),
                display: t.display.clone(),
                vendor: String::new(),
                region: None,
                rate: t.rate,
                efforts: t.efforts.clone(),
                max_mode: super::efforts::trae_max_mode_supported(&canonical),
                context_length: t.context_length,
                max_tokens: t.max_tokens,
                supports_image: t.supports_image,
                sources: vec![UnifiedSource {
                    pool: "trae",
                    rate: t.rate,
                    enabled: enabled_of(TargetPool::Trae),
                    // issue #145：L1 meta.enabled=false → 源级静态禁用
                    disabled: t_meta.and_then(|l| l.enabled).map_or(false, |e| !e),
                    efforts: t.efforts.clone(),
                }],
                manual: l1.contains_key(&canonical),
            },
        );
    }

    // 源2：Buddy（wb_catalog，对外标识 buddy）——双源合并取有值优先（WB 为主源）
    for m in &wb_list {
        let canonical = canonical_id(&m.id);
        if canonical.is_empty() {
            continue;
        }
        let wrate = wb_rate(m);
        let wctx = if m.context_length > 0 { Some(m.context_length) } else { None };
        let wmt = if m.max_tokens > 0 { Some(m.max_tokens) } else { None };
        let wefforts = normalize_unified_efforts(m.supported_efforts.clone());
        match acc.get_mut(&canonical) {
            Some(u) => {
                u.sources.push(UnifiedSource {
                    pool: "buddy",
                    rate: wrate,
                    enabled: enabled_of(TargetPool::Buddy),
                    disabled: false,
                    efforts: wefforts.clone(),
                });
                // display / supports_image 保留 Trae 侧现值，候选记入 buddy_disp/img，
                // 由末段按策略命中侧选定（L1 label 绝对优先，§3.2）
                if !m.display.is_empty() {
                    buddy_disp.insert(canonical.clone(), m.display.clone());
                }
                buddy_img.insert(canonical.clone(), m.supports_image);
                if let Some(r) = wrate {
                    u.rate = Some(r);
                }
                // issue #31：双源档位声明 = 各池映射统一空间后取并集
                //（原实现 WB 无条件覆盖 Trae 侧，丢掉 Trae 档位声明）
                if !wefforts.is_empty() {
                    u.efforts = super::efforts::declared_union(&[
                        std::mem::take(&mut u.efforts),
                        wefforts,
                    ]);
                }
                // issue #38-4：上下文候选记入 buddy_ctx，由末段按命中侧选定。
                // 原实现无条件取 min——WB 池未启用时磁盘/ kv 残留快照仍拖低声明
                //（glm-5.2 等被压到 128K）；禁用池不会被调度命中，其数值不应约束声明
                if let Some(c) = wctx {
                    buddy_ctx.insert(canonical.clone(), c);
                }
                if let Some(t) = wmt {
                    u.max_tokens = Some(t);
                }
            }
            None => {
                order.push(canonical.clone());
                acc.insert(
                    canonical.clone(),
                    UnifiedModel {
                        id: m.id.clone(),
                        display: if m.display.is_empty() {
                            m.id.clone()
                        } else {
                            m.display.clone()
                        },
                        vendor: String::new(),
                        region: None,
                        rate: wrate,
                        efforts: wefforts.clone(),
                        max_mode: false,
                        context_length: wctx,
                        max_tokens: wmt,
                        supports_image: Some(m.supports_image),
                        sources: vec![UnifiedSource {
                            pool: "buddy",
                            rate: wrate,
                            enabled: enabled_of(TargetPool::Buddy),
                            disabled: false,
                            efforts: wefforts,
                        }],
                        manual: false,
                    },
                );
            }
        }
    }

    // 源3：自定义模型（custom_models.json，对外标识 custom）——P1 同名多条 = 上游组：
    // 同 canonical 多条必须聚合为单行单源标记（否则 /v1/models 出现重复模型名）。
    // 倍率取组内最小（展示口径与 Smart 调度「倍率小者优先」一致）；vendor /
    // supports_image / context / max_tokens 取首条 enabled 条目；组内任一条
    // enabled 即整体可命中（find_enabled_all 已按 enabled 过滤，天然一致）
    let mut custom_groups: Vec<(String, CustomGroupAgg)> = Vec::new();
    let mut custom_idx: HashMap<String, usize> = HashMap::new();
    for m in super::custom_models::load(data_dir).iter() {
        let canonical = canonical_id(&m.name);
        if canonical.is_empty() {
            continue;
        }
        let cctx = if m.context_length > 0 { Some(m.context_length) } else { None };
        let cmt = if m.max_tokens > 0 { Some(m.max_tokens) } else { None };
        match custom_idx.get(&canonical) {
            Some(&i) => {
                let g = &mut custom_groups[i].1;
                if m.enabled {
                    if !g.enabled {
                        // 首条为 disabled：整组展示值改由首个 enabled 条目接手
                        // （rate 此前为 None 占位，直接赋值即脱离 disabled 污染）
                        g.enabled = true;
                        g.vendor = m.vendor.clone();
                        g.img = m.supports_image;
                        g.ctx = cctx;
                        g.mt = cmt;
                    }
                    g.rate = Some(g.rate.map_or(m.rate, |r| r.min(m.rate)));
                }
            }
            None => {
                custom_idx.insert(canonical.clone(), custom_groups.len());
                custom_groups.push((
                    canonical,
                    CustomGroupAgg {
                        name: m.name.clone(),
                        // 倍率只统计 enabled 条目（disabled 条目 0=免费 会污染组内
                        // 最小倍率，展示「免费」而实际服务条目有价）——disabled
                        // 首条以 None 占位，首个 enabled 条目接手时直接赋值
                        rate: if m.enabled { Some(m.rate) } else { None },
                        enabled: m.enabled,
                        vendor: m.vendor.clone(),
                        img: m.supports_image,
                        ctx: cctx,
                        mt: cmt,
                    },
                ));
            }
        }
    }
    for (canonical, g) in &custom_groups {
        // 审查修复（P3）：全 disabled 组的 vendor 不进候选表（「disabled 不参与
        // 声明」原则对多源条目的 vendor 覆盖同样成立，末段回落系列推断）
        if g.enabled && !g.vendor.is_empty() {
            custom_vendor.insert(canonical.clone(), g.vendor.clone());
        }
        // Custom 侧候选值仅 enabled 组参与（hit == custom 时末段回选）
        if g.enabled {
            if let Some(c) = g.ctx {
                custom_ctx.insert(canonical.clone(), c);
            }
            if let Some(t) = g.mt {
                custom_mt.insert(canonical.clone(), t);
            }
            custom_img.insert(canonical.clone(), g.img);
        }
        // 展示倍率：0 = 免费（有效语义，透传聚合层）；聚合尾部 rate=命中侧倍率，
        // disabled 的 custom 源不会被命中，不影响 Trae/Buddy 侧
        let crate_rate: Option<f64> = g.rate;
        match acc.get_mut(canonical) {
            Some(u) => {
                u.sources.push(UnifiedSource {
                    pool: "custom",
                    rate: crate_rate,
                    enabled: g.enabled,
                    disabled: false,
                    efforts: Vec::new(),
                });
                // 审查修复（P2）：合并臂不再无条件覆盖 ctx/mt/supports_image——
                // v3 起 custom 未必命中（候选序尾部兜底），声明改由末段按 hit
                // 侧回选（custom_ctx/custom_mt/custom_img）；rate 保留组内最小值
                // 作为末段回退链的兜底位
                if g.enabled {
                    if let Some(r) = crate_rate {
                        u.rate = Some(r);
                    }
                }
            }
            None => {
                order.push(canonical.clone());
                acc.insert(
                    canonical.clone(),
                    UnifiedModel {
                        id: g.name.clone(),
                        display: g.name.clone(),
                        // 审查修复（P2）：全 disabled 组不发布 vendor/上下文/最大输出
                        // 声明（与合并臂 g.enabled 门控同口径）——仅徽章置灰，
                        // 「disabled 不参与声明」原则对纯 custom 条目同样成立
                        vendor: if g.enabled { g.vendor.clone() } else { String::new() },
                        region: None,
                        rate: if g.enabled { crate_rate } else { None },
                        efforts: Vec::new(),
                        max_mode: false,
                        context_length: if g.enabled { g.ctx } else { None },
                        max_tokens: if g.enabled { g.mt } else { None },
                        supports_image: g.enabled.then_some(g.img),
                        sources: vec![UnifiedSource {
                            pool: "custom",
                            rate: crate_rate,
                            enabled: g.enabled,
                            disabled: false,
                            efforts: Vec::new(),
                        }],
                        manual: false,
                    },
                );
            }
        }
    }

    // 源2.5：buddy-ai（国际版目录）：调用方提供旗标时并入（旧签名包装传 None =
    // 测试面与既有调用方零变化）。CN 目录已有条目仅追加来源标记（R-9 同账号体系
    // 同名模型双区可服务）；Intl 专属 id 建新条目。倍率静态占位（1.0 待人工核对
    // 回填）不进展示——rate 记 None（未声明，显示 —），防假定价；条目始终入表
    //（镜像 Qoder 语义），`enabled` 徽章 = 开关 && 池健康。
    // 目录源修复（审查 P1）：消费动态目录 buddy_ai_load（kv buddy_ai_model_catalog，
    // 与 dispatch 取号/资源调度页同源）——原用 builtin 静态表，「同步官网模型」新增的
    // Intl 模型不出现在 /v1/models 与管理端目录，上游下架的模型仍展示为可路由
    if buddy_ai.is_some() {
        // 倍率来源判定（审查修复配套）：动态目录（kv buddy_ai_model_catalog）存在才
        // 透传真实倍率——kv 缺失时 buddy_ai_load 回落 builtin 占位 1.0，维持 None
        // 防假定价（与「静态占位不进展示」原口径一致）
        let dynamic_catalog = crate::store::db(data_dir)
            .kv_get_raw(super::wb_catalog::BUDDY_AI_CATALOG_KEY)
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);
        let rate_of = |m: &super::wb_catalog::WbModel| {
            if dynamic_catalog && m.rate.is_finite() {
                Some(m.rate)
            } else {
                None
            }
        };
        for m in super::wb_catalog::buddy_ai_load(data_dir) {
            let canonical = canonical_id(&m.id);
            if canonical.is_empty() {
                continue;
            }
            let bai_enabled = enabled_of(TargetPool::BuddyAi);
            let bai_efforts = normalize_unified_efforts(m.supported_efforts.clone());
            match acc.get_mut(&canonical) {
                Some(u) => {
                    if u.sources.iter().any(|s| s.pool == "buddy-ai") {
                        continue;
                    }
                    u.sources.push(UnifiedSource {
                        pool: "buddy-ai",
                        rate: None,
                        enabled: bai_enabled,
                        disabled: false,
                        efforts: bai_efforts.clone(),
                    });
                    if !bai_efforts.is_empty() {
                        u.efforts = super::efforts::declared_union(&[
                            std::mem::take(&mut u.efforts),
                            bai_efforts,
                        ]);
                    }
                }
                None => {
                    order.push(canonical.clone());
                    acc.insert(
                        canonical.clone(),
                        UnifiedModel {
                            id: m.id.clone(),
                            display: if m.display.is_empty() {
                                m.id.clone()
                            } else {
                                m.display.clone()
                            },
                            vendor: String::new(),
                            region: None,
                            // 动态目录自带真实倍率（credits "x1.39" 解析；NaN=元数据缺失
                            // 哨兵与 builtin 回落均保持 None 防假定价）
                            rate: rate_of(&m),
                            efforts: bai_efforts.clone(),
                            max_mode: false,
                            context_length: (m.context_length > 0).then_some(m.context_length),
                            max_tokens: (m.max_tokens > 0).then_some(m.max_tokens),
                            supports_image: Some(m.supports_image),
                            sources: vec![UnifiedSource {
                                pool: "buddy-ai",
                                rate: rate_of(&m),
                                enabled: bai_enabled,
                                disabled: false,
                                efforts: bai_efforts,
                            }],
                            manual: false,
                        },
                    );
                }
            }
        }
    }

    // 源4：Qoder（p3-3，qoder_upstream 进程目录；对外标识 qoder）——
    // 仅在调用方未提供旗标（None，旧签名包装/测试面零变化）时跳过；提供 Some((enabled, ok))
    // 时聚合层有意全量保留（镜像 buddy_ai / codearts），以供管理端 api_unified_models
    // 展示目录、编辑白名单及池配置；各源可用徽章由 enabled_of(TargetPool::Qoder) 反映，
    // 对外 /v1/models 可见性由 routes::models_entry_visible / source_publishable 按池开关统一门控。
    // 双源/三源同 canonical 条目仅追加来源标记（倍率取 credits 文本解析值）
    if qoder.is_some() {
        // 免费活动覆盖（issue #111）：与取号/排序同口径，开关开启时
        // Qwen3.8-Flash 目录倍率展示为 0×
        for m in crate::tasks::qoder_upstream::list_overridden(qoder_flash_free) {
            let Some(id) = m.get("id").and_then(Value::as_str) else {
                continue;
            };
            let canonical = canonical_id(id);
            if canonical.is_empty() {
                continue;
            }
            let qrate = m
                .get("credits")
                .and_then(Value::as_str)
                .and_then(crate::tasks::qoder_upstream::credits_rate_of);
            let qctx = m
                .get("maxInputTokens")
                .and_then(Value::as_u64)
                .filter(|v| *v > 0);
            let qmt = m
                .get("maxOutputTokens")
                .and_then(Value::as_u64)
                .filter(|v| *v > 0);
            let qimg = m.get("supportsImages").and_then(Value::as_bool);
            let display = m
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string();
            let qefforts: Vec<String> = normalize_unified_efforts(
                m.get("efforts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            );
            // 地区归属（cn|global）：qoder_upstream::list 为每条目注入 region 键；
            // Global 仅远程采纳后并入并按 id 去重，多源条目同样带 Qoder 侧 region
            let qregion = m.get("region").and_then(Value::as_str).map(str::to_string);
            match acc.get_mut(&canonical) {
                Some(u) => {
                    u.region = qregion;
                    u.sources.push(UnifiedSource {
                        pool: "qoder",
                        rate: qrate,
                        enabled: enabled_of(TargetPool::Qoder),
                        disabled: false,
                        efforts: qefforts.clone(),
                    });
                    if let Some(r) = qrate {
                        u.rate = Some(r);
                    }
                    // 审查修复（镜像 buddy_ctx 模式）：候选记入 map，由末段按
                    // 命中侧选定——禁用/未命中的 Qoder 声明不得覆盖多源条目；
                    // supportsImages 同款（原实现合并时直接丢弃）
                    if let Some(c) = qctx {
                        qoder_ctx.insert(canonical.clone(), c);
                    }
                    if let Some(t) = qmt {
                        qoder_mt.insert(canonical.clone(), t);
                    }
                    if let Some(img) = qimg {
                        qoder_img.insert(canonical.clone(), img);
                    }
                    if !qefforts.is_empty() {
                        u.efforts = super::efforts::declared_union(&[
                            std::mem::take(&mut u.efforts),
                            qefforts,
                        ]);
                    }
                }
                None => {
                    order.push(canonical.clone());
                    // vendor：条目厂商标注优先（qoder_upstream::MODEL_VENDORS，
                    // 如 Step 5 Preview → 阶跃星辰），未命中回落 Qoder
                    let qvendor = m
                        .get("vendor")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Qoder");
                    acc.insert(
                        canonical.clone(),
                        UnifiedModel {
                            id: id.to_string(),
                            display,
                            vendor: qvendor.to_string(),
                            region: qregion,
                            rate: qrate,
                            efforts: qefforts.clone(),
                            max_mode: false,
                            context_length: qctx,
                            max_tokens: qmt,
                            supports_image: qimg,
                            sources: vec![UnifiedSource {
                                pool: "qoder",
                                rate: qrate,
                                enabled: enabled_of(TargetPool::Qoder),
                                disabled: false,
                                efforts: qefforts,
                            }],
                            manual: false,
                        },
                    );
                }
            }
        }
    }

    // 源6：CodeArts（阶段2，codearts_catalog 进程目录；对外标识 codearts）——
    // 调用方未提供旗标时不合并（旧签名包装/测试零变化）；与 Trae/Buddy/Qoder
    // 同 canonical 条目仅追加来源标记，倍率取目录 rate（无声明 = None）
    if codearts.is_some() {
        for m in crate::tasks::codearts_catalog::list_models() {
            let Some(id) = m.get("id").and_then(Value::as_str) else {
                continue;
            };
            let canonical = canonical_id(id);
            if canonical.is_empty() {
                continue;
            }
            let crate_rate = m.get("rate").and_then(Value::as_f64);
            let crate_ctx = m.get("context_length").and_then(Value::as_u64).filter(|v| *v > 0);
            let crate_img = m.get("supports_image").and_then(Value::as_bool);
            let display = m
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string();
            let crate_efforts: Vec<String> = normalize_unified_efforts(
                m.get("efforts")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default(),
            );
            match acc.get_mut(&canonical) {
                Some(u) => {
                    u.sources.push(UnifiedSource {
                        pool: "codearts",
                        rate: crate_rate,
                        enabled: enabled_of(TargetPool::CodeArts),
                        disabled: false,
                        efforts: crate_efforts.clone(),
                    });
                    if let Some(r) = crate_rate {
                        u.rate = Some(r);
                    }
                    // 候选记入 map，由末段按命中侧选定（镜像 qoder 模式）：
                    // CodeArts 池禁用或未命中时，目录残留声明不得覆盖多源条目
                    if let Some(c) = crate_ctx {
                        codearts_ctx.insert(canonical.clone(), c);
                    }
                    if let Some(img) = crate_img {
                        codearts_img.insert(canonical.clone(), img);
                    }
                    if !crate_efforts.is_empty() {
                        u.efforts = super::efforts::declared_union(&[
                            std::mem::take(&mut u.efforts),
                            crate_efforts,
                        ]);
                    }
                }
                None => {
                    order.push(canonical.clone());
                    acc.insert(
                        canonical,
                        UnifiedModel {
                            id: id.to_string(),
                            display,
                            vendor: "CodeArts".to_string(),
                            region: None,
                            rate: crate_rate,
                            efforts: crate_efforts.clone(),
                            max_mode: false,
                            context_length: crate_ctx,
                            max_tokens: None,
                            supports_image: crate_img,
                            sources: vec![UnifiedSource {
                                pool: "codearts",
                                rate: crate_rate,
                                enabled: enabled_of(TargetPool::CodeArts),
                                disabled: false,
                                efforts: crate_efforts,
                            }],
                            manual: false,
                        },
                    );
                }
            }
        }
    }

    let mut out: Vec<UnifiedModel> = order
        .into_iter()
        .filter_map(|c| acc.remove(&c))
        .collect();

    // 顶层字段按当前调度策略命中来源侧选定（§3.1/§3.3 #2）：显式链/per_model
    // 与 dispatch 同序，auto 按目录层可用的并列序展开（无池快照，不声称复算 smart）；
    // 命中侧未声明时退可用源，最后退首源。
    let policy = super::dispatch::load_policy(data_dir);
    for u in &mut out {
        let canonical = canonical_id(&u.id);
        let pools = super::dispatch::catalog_chain_order(&policy, &canonical);
        // 命中池：生效链首个 enabled 源 → 任一 enabled 源（A2：按
        // POOL_FIXED_ORDER，与 dispatch 候选序尾部补全同源——此前按 sources 插入序，
        // buddy-ai 被插在 trae 之前导致回退顺序与默认候选序不一致）→ 首源
        let hit = pools
            .iter()
            .find_map(|p| {
                u.sources
                    .iter()
                    .find(|s| s.pool == p.as_str() && s.enabled)
                    .map(|s| s.pool)
            })
            .or_else(|| {
                super::dispatch::POOL_FIXED_ORDER.iter().find_map(|p| {
                    u.sources
                        .iter()
                        .find(|s| s.pool == p.as_str() && s.enabled)
                        .map(|s| s.pool)
                })
            })
            .or_else(|| u.sources.first().map(|s| s.pool));
        // rate = 命中侧倍率；未声明退可用源（A2：同 POOL_FIXED_ORDER 口径）→ 首源 → 保持原值
        u.rate = hit
            .and_then(|hp| u.sources.iter().find(|s| s.pool == hp).and_then(|s| s.rate))
            .or_else(|| {
                super::dispatch::POOL_FIXED_ORDER.iter().find_map(|p| {
                    u.sources
                        .iter()
                        .find(|s| s.pool == p.as_str() && s.enabled)
                        .and_then(|s| s.rate)
                })
            })
            .or_else(|| u.sources.first().and_then(|s| s.rate))
            .or(u.rate);
        // context_length 跟随命中侧（issue #38-4）：命中 buddy → WB 目录值；
        // 命中 trae/custom 或未命中 → Trae 四层链值（L1/L2/L3 诚实口径）。
        // WB 池未启用时命中侧不可能是 buddy，残留快照数值不再拖低双源条目
        if hit == Some("buddy") {
            if let Some(c) = buddy_ctx.get(&canonical) {
                u.context_length = Some(*c);
            }
        }
        // context_length/max_tokens/supports_image 命中 qoder → Qoder 目录声明
        // （审查修复：Qoder 池禁用或未命中时残留声明不再拖低多源条目；
        // supportsImages 此前合并即丢，此处随命中侧补齐）
        if hit == Some("qoder") {
            if let Some(c) = qoder_ctx.get(&canonical) {
                u.context_length = Some(*c);
            }
            if let Some(t) = qoder_mt.get(&canonical) {
                u.max_tokens = Some(*t);
            }
            if let Some(img) = qoder_img.get(&canonical) {
                u.supports_image = Some(*img);
            }
        }
        // context_length/max_tokens/supports_image 命中 custom → Custom 组声明
        // （审查修复，镜像 qoder 分支）：合并臂已不再无条件覆盖，未命中 custom
        // 时多源条目保留 Trae/Buddy/Qoder 侧声明，口径与实际调度命中侧一致
        if hit == Some("custom") {
            if let Some(c) = custom_ctx.get(&canonical) {
                u.context_length = Some(*c);
            }
            if let Some(t) = custom_mt.get(&canonical) {
                u.max_tokens = Some(*t);
            }
            if let Some(img) = custom_img.get(&canonical) {
                u.supports_image = Some(*img);
            }
        }
        // context_length/supports_image 命中 codearts → CodeArts 目录声明
        // （同 qoder 模式：禁用或未命中时残留声明不拖低多源条目）
        if hit == Some("codearts") {
            if let Some(c) = codearts_ctx.get(&canonical) {
                u.context_length = Some(*c);
            }
            if let Some(img) = codearts_img.get(&canonical) {
                u.supports_image = Some(*img);
            }
        }
        // display：L1 人工 label 绝对最高优先（§3.2，覆盖双源展示名）；
        // 未人工维护时命中 buddy → 取 WB 展示名，命中 trae → 保持 Trae 侧（已含 L2 label）
        if let Some(label) = l1.get(&canonical).and_then(|m| m.label.clone()) {
            u.display = label;
        } else if hit == Some("buddy") {
            if let Some(d) = buddy_disp.get(&canonical) {
                u.display = d.clone();
            }
        }
        // supports_image：命中 buddy → WB 声明值；命中 trae → Trae 侧值（L1/L2/L4），
        // 未声明（None）时退 WB 声明兜底（有值优先，§3.3 #2）
        if hit == Some("buddy") {
            if let Some(img) = buddy_img.get(&canonical) {
                u.supports_image = Some(*img);
            }
        } else if u.supports_image.is_none() {
            if let Some(img) = buddy_img.get(&canonical) {
                u.supports_image = Some(*img);
            }
        }
        // 图片声明终极兜底：仍为 None 时退任一 enabled 源声明（审查修复配套——
        // 合并臂不再无条件覆盖后，t13「enabled custom 条目参与图片声明」语义由
        // 此承接：命中侧未声明而 custom 组声明了多模态时仍如实展示，disabled
        // 条目不参与（不在 custom_img 候选表））
        if u.supports_image.is_none() {
            if let Some(img) = custom_img.get(&canonical) {
                u.supports_image = Some(*img);
            }
        }
        // L1 人工维护标记统一按覆盖层判定
        u.manual = l1.contains_key(&canonical);
        // L1 人工 meta 作用于 CodeArts 源（CodeArts 资源调度页编辑弹框，§6.1 同款）：
        // rate/efforts/context/max_tokens/image 人工值覆盖目录同步值（源6合并时目录值
        // 已在，此处人工有值才覆盖，None = 未设置交由目录兜底）；meta.enabled=false
        // → CodeArts 源级静态禁用（issue #145 同语义：目录保留条目，dispatch 不路由）。
        // 仅纯 codearts 单源条目整体覆盖；多源条目的 codearts 侧只影响其源标记
        //（disabled），顶层字段按命中侧口径已在上方处理，不在此重复覆盖。
        if u.sources.len() == 1 && u.sources[0].pool == "codearts" {
            if let Some(l) = l1.get(&canonical) {
                if l.rate.is_some() {
                    u.rate = l.rate;
                }
                if let Some(e) = l.efforts.as_ref().filter(|e| !e.is_empty()) {
                    let norm = normalize_unified_efforts(e.clone());
                    if !norm.is_empty() {
                        u.efforts = norm;
                    }
                }
                if l.context_length.is_some() {
                    u.context_length = l.context_length;
                }
                if l.max_tokens.is_some() {
                    u.max_tokens = l.max_tokens;
                }
                if l.supports_image.is_some() {
                    u.supports_image = l.supports_image;
                }
            }
            if let Some(src) = u.sources.first_mut() {
                src.disabled = l1
                    .get(&canonical)
                    .and_then(|l| l.enabled)
                    .map_or(false, |e| !e);
                src.rate = u.rate;
                src.efforts = u.efforts.clone();
            }
        }
        // 供应商：自定义模型用户填写值优先，否则按模型名系列推断（未知空串 → 前端显示 —）
        u.vendor = custom_vendor
            .get(&canonical)
            .cloned()
            .unwrap_or_else(|| vendor_of(&canonical).to_string());
    }

    // 目录序：双源在前、单源在后，组内字母序（§3.3 #4）
    out.sort_by(|a, b| {
        let ka = if a.sources.len() >= 2 { 0 } else { 1 };
        let kb = if b.sources.len() >= 2 { 0 } else { 1 };
        ka.cmp(&kb).then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
    });
    out
}

// ==================== 测试 ====================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试数据目录脚手架：写 api_models / wb_model_catalog / trae_model_meta
    struct Fixture {
        dir: std::path::PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fixture(
        trae: &[(&str, Option<f64>)],
        wb: &[&str],
        meta: Option<serde_json::Value>,
    ) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "twa_ucat_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        // SQLite 化（P2）：测试种子改走 kv（api_models / wb_model_catalog / trae_model_meta）
        let st = crate::store::db(&dir);
        let list: Vec<serde_json::Value> = trae
            .iter()
            .map(|(id, rate)| {
                let mut o = json!({"id": id, "label": id});
                if let Some(r) = rate {
                    o["rate"] = json!(r);
                }
                o
            })
            .collect();
        st.kv_set("api_models", &list).unwrap();
        if !wb.is_empty() {
            let list: Vec<serde_json::Value> = wb
                .iter()
                .map(|id| {
                    json!({"id": id, "display": id.to_uppercase(), "context_length": 200000,
                           "max_tokens": 64000, "supports_image": true,
                           "supported_efforts": ["low","medium","high"], "rate": 0.79})
                })
                .collect();
            st.kv_set(
                "wb_model_catalog",
                // 模拟「人工维护」目录：必须携带当前 builtin_rev 才退出内置表重建
                //（wb_catalog::load 对旧版本自动落盘的目录按新快照重建，见该文件 BUILTIN_REV 注释）
                &json!({"models": list, "builtin_rev": crate::api_server::wb_catalog::BUILTIN_REV}),
            )
            .unwrap();
        }
        if let Some(m) = meta {
            st.kv_set_raw("trae_model_meta", &m.to_string()).unwrap();
        }
        Fixture { dir }
    }

    fn find<'a>(list: &'a [UnifiedModel], id: &str) -> &'a UnifiedModel {
        list.iter()
            .find(|m| canonical_id(&m.id) == canonical_id(id))
            .unwrap_or_else(|| panic!("model {id} not in unified catalog"))
    }

    #[test]
    fn t01_canonical_id_trims_and_lowercases() {
        assert_eq!(canonical_id("  GLM-5.3 "), "glm-5.3");
        assert_eq!(canonical_id("DeepSeek-V4-Flash"), "deepseek-v4-flash");
        assert_eq!(canonical_id("Doubao-Seed-Evolving"), "doubao-seed-evolving");
    }

    /// 双源合并：sources 双侧、WB 结构化元数据为主源、目录序双源在前
    #[test]
    fn t02_dual_source_merge_prefers_wb_values() {
        let f = fixture(
            &[("DeepSeek-V4-Flash", None)],
            &["deepseek-v4-flash"],
            None,
        );
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(list.len(), 1);
        let m = &list[0];
        // 对外 id 保留 Trae 形态（存量客户端透传语义不变 §9.6）
        assert_eq!(m.id, "DeepSeek-V4-Flash");
        // WB 为主源：display 取 WB、倍率取 WB
        assert_eq!(m.display, "DEEPSEEK-V4-FLASH");
        assert_eq!(m.rate, Some(0.79));
        assert_eq!(m.sources.len(), 2);
        assert!(m.sources.iter().all(|s| s.enabled));
        // context 按命中侧选定（issue #38-4）：默认策略 buddy 优先 → WB 目录值
        assert_eq!(m.context_length, Some(200_000));
        assert_eq!(m.supports_image, Some(true));
    }

    /// 单源各自保留：Trae-only 走 L3 兜底；Buddy-only 直接透传目录
    #[test]
    fn t03_single_source_fallbacks() {
        let f = fixture(
            &[("Kimi-K2.7-Code", None), ("Doubao-Seed-Evolving", None)],
            &["hy4"],
            None,
        );
        let list = unified_models(&f.dir, true, true, true);
        // kimi-k2.7-code：L3 倍率 0.83 / 档位无实证 → 空（issue #31 停用名称推断）/
        // L4 图片不支持（Code）/ L3 上下文 128K
        let k = find(&list, "Kimi-K2.7-Code");
        assert_eq!(k.rate, Some(0.83));
        assert!(k.efforts.is_empty(), "无实证模型档位为空，不按名称猜测");
        assert_eq!(k.supports_image, Some(false));
        assert_eq!(k.context_length, Some(CTX_128K));
        // Doubao-Seed-Evolving：L3 诚实兜底 128K（1M 声明仅 Max Mode 可达，issue #31）/
        // L3 倍率 0.08 / L4 Seed 系列支持图片
        let s = find(&list, "Doubao-Seed-Evolving");
        assert_eq!(s.context_length, Some(CTX_128K));
        assert_eq!(s.rate, Some(0.08));
        assert_eq!(s.supports_image, Some(true));
        // hy4：Buddy-only，直取目录值
        let h = find(&list, "hy4");
        assert_eq!(h.sources.len(), 1);
        assert_eq!(h.sources[0].pool, "buddy");
        assert_eq!(h.rate, Some(0.79));
    }

    /// L1 人工维护覆盖一切（含 WB 主源值），manual 标记生效
    #[test]
    fn t04_l1_meta_overrides_all_layers() {
        let f = fixture(
            &[("glm-5.3", Some(0.78))],
            &["glm-5.3"],
            Some(json!({"glm-5.3": {"label": "自命名", "rate": 0.5,
                                    "efforts": ["high"], "context_length": 999,
                                    "max_tokens": 111, "supports_image": false}})),
        );
        let list = unified_models(&f.dir, true, true, true);
        let m = find(&list, "glm-5.3");
        assert!(m.manual);
        // Trae 源侧取 L1 值
        let ts = m.sources.iter().find(|s| s.pool == "trae").unwrap();
        assert_eq!(ts.rate, Some(0.5));
        // L1 人工 label 绝对最高优先：即使默认策略命中 buddy（WB 展示名），顶层 display 也取人工值
        assert_eq!(m.rate, Some(0.79));
        assert_eq!(m.display, "自命名");
        assert_eq!(
            m.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        // Trae-only 模型 L1 全链生效
        let f2 = fixture(&[("my-model", None)], &[], Some(json!({"my-model": {"label": "人工", "rate": 0.33}})));
        let list2 = unified_models(&f2.dir, true, true, true);
        let m2 = find(&list2, "my-model");
        assert!(m2.manual);
        assert_eq!(m2.display, "人工");
        assert_eq!(m2.rate, Some(0.33));
        assert_eq!(m2.context_length, Some(CTX_128K), "L3 兜底未指定字段");
    }

    /// meta_set / meta_clear 落盘与恢复
    #[test]
    fn t05_meta_set_clear_roundtrip() {
        // wb 侧放无关模型，保证 glm-5.3 为 Trae-only（顶层 rate 才取 Trae 源/L1 值）
        let f = fixture(&[("glm-5.3", None)], &["hy4"], None);
        meta_set(
            &f.dir,
            " GLM-5.3 ",
            TraeModelMeta {
                rate: Some(0.42),
                ..Default::default()
            },
        )
        .unwrap();
        // 键归一：canonical 键存储
        let map = load_meta(&f.dir);
        assert!(map.contains_key("glm-5.3"));
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "glm-5.3").rate, Some(0.42));
        assert!(meta_clear(&f.dir, "glm-5.3").unwrap());
        assert!(!meta_clear(&f.dir, "glm-5.3").unwrap(), "重复清除返回 false");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "glm-5.3").rate, Some(0.78), "清除后回 L3 参考值");
    }

    /// 运行时派生 enabled：wb_enabled=false → Buddy 源剔除标记；池不健康同理
    #[test]
    fn t06_enabled_flags_runtime_derived() {
        // glm-5.3 双源 + hy4 仅 Buddy
        let f = fixture(&[("glm-5.3", None)], &["hy4", "glm-5.3"], None);
        let list = unified_models(&f.dir, false, true, true);
        let h = find(&list, "hy4");
        assert!(!h.sources[0].enabled, "wb_enabled=false → buddy 源不可用");
        let g = find(&list, "glm-5.3");
        assert!(g.sources.iter().find(|s| s.pool == "trae").unwrap().enabled);
        assert!(!g.sources.iter().find(|s| s.pool == "buddy").unwrap().enabled);
        // Trae 池无可选账号 → trae 源不可用
        let list = unified_models(&f.dir, true, false, true);
        let g = find(&list, "glm-5.3");
        assert!(!g.sources.iter().find(|s| s.pool == "trae").unwrap().enabled);
    }

    /// 阶段 2 审查修复：buddy-ai 静态目录并入统一目录（提供旗标时）。
    /// Intl 专属 id 新条目；CN 目录已有条目仅追加来源标记；开关关闭徽章置灰
    /// 条目仍在（镜像 Qoder 语义）；未提供旗标（旧包装）不合并零变化
    #[test]
    fn t_buddy_ai_source_merged() {
        let f = fixture(&[("glm-5.3", None)], &["glm-5.3"], None);
        let list = unified_models_ex(&f.dir, true, true, true, None, Some((true, true)), false, None);
        // Intl 专属 id：deepseek-v4.1-flash 新条目，来源 buddy-ai 且 enabled
        let d = find(&list, "deepseek-v4.1-flash");
        let ds = d.sources.iter().find(|s| s.pool == "buddy-ai").expect("Intl 专属条目应带 buddy-ai 源");
        assert!(ds.enabled);
        assert_eq!(d.rate, None, "静态占位倍率不进展示（未声明显示 —）");
        // CN 已有条目：buddy + buddy-ai 双来源标记
        let g = find(&list, "glm-5.3");
        assert!(g.sources.iter().any(|s| s.pool == "buddy"));
        assert!(g.sources.iter().any(|s| s.pool == "buddy-ai"));
        // 开关关闭 → 徽章置灰，条目仍在
        let list2 = unified_models_ex(&f.dir, true, true, true, None, Some((false, true)), false, None);
        let d2 = find(&list2, "deepseek-v4.1-flash");
        assert!(!d2.sources.iter().find(|s| s.pool == "buddy-ai").unwrap().enabled);
        // 未提供旗标（旧签名包装语义）→ 不合并
        let list3 = unified_models(&f.dir, true, true, true);
        assert!(
            list3.iter().all(|m| canonical_id(&m.id) != "deepseek-v4.1-flash"),
            "未提供旗标不得合并 buddy-ai 目录"
        );
    }

    /// 双源 context_length 跟随命中侧/启用池（issue #38-4）：WB 池未启用时
    /// 残留 buddy 快照数值不得拖低双源条目的上下文声明（原实现无条件取 min，
    /// glm-5.2 等被压到 128K）
    #[test]
    fn t06b_dual_context_follows_enabled_pool() {
        let f = fixture(&[("DeepSeek-V4-Flash", None)], &["deepseek-v4-flash"], None);
        // WB 池启用 + 默认 buddy 优先 → 命中 buddy → WB 目录值
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(
            find(&list, "DeepSeek-V4-Flash").context_length,
            Some(200_000)
        );
        // WB 池未启用 → 命中 trae → Trae 四层链值（L3 兜底 128K），快照不拖低
        let list = unified_models(&f.dir, false, true, true);
        assert_eq!(
            find(&list, "DeepSeek-V4-Flash").context_length,
            Some(CTX_128K)
        );
        // WB 启用但 per_model 覆盖为 trae 优先 → 命中 trae → Trae 值
        crate::store::db(&f.dir)
            .kv_set(
                "dispatch_policy",
                &json!({"priority": ["buddy", "trae"],
                    "per_model": {"deepseek-v4-flash": ["trae", "buddy"]}, "fallback": true}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(
            find(&list, "DeepSeek-V4-Flash").context_length,
            Some(CTX_128K)
        );
    }

    /// 目录序：双源在前、单源在后、组内字母序
    #[test]
    fn t07_order_dual_first_then_alphabetical() {
        let f = fixture(
            &[("zzz-trae-only", None), ("glm-5.3", None)],
            &["aaa-buddy-only", "glm-5.3"],
            None,
        );
        let list = unified_models(&f.dir, true, true, true);
        let ids: Vec<String> = list.iter().map(|m| canonical_id(&m.id)).collect();
        assert_eq!(ids, vec!["glm-5.3", "aaa-buddy-only", "zzz-trae-only"]);
    }

    /// 顶层 rate 跟随策略命中侧：per_model 覆盖 trae 优先 → Trae 源倍率
    #[test]
    fn t08_top_rate_follows_dispatch_policy() {
        let f = fixture(&[("glm-5.3", None)], &["glm-5.3"], None);
        // 默认策略 buddy 优先 → WB 倍率
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "glm-5.3").rate, Some(0.79));
        // per_model 覆盖为 trae 优先 → Trae 源倍率（L3 参考值 0.78）
        crate::store::db(&f.dir)
            .kv_set("dispatch_policy", &json!({"priority": ["buddy", "trae"],
                   "per_model": {"glm-5.3": ["trae", "buddy"]}, "fallback": true}))
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "glm-5.3").rate, Some(0.78));
        // 命中侧 WB rate=0 = 免费声明（与调度层同语义）→ 顶层透传免费，不再退 Trae 源
        //（恢复默认 buddy 优先：第二段 per_model 仍生效会使命中侧停留在 trae）
        crate::store::db(&f.dir)
            .kv_set("dispatch_policy",
                    &json!({"priority": ["buddy", "trae"], "per_model": {}, "fallback": true}))
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        crate::store::db(&f.dir)
            .kv_set(
                "wb_model_catalog",
                &json!({"models": [{"id": "glm-5.3", "display": "GLM-5.3", "context_length": 0,
                               "max_tokens": 0, "supports_image": true,
                               "supported_efforts": [], "rate": 0.0}],
                        "builtin_rev": crate::api_server::wb_catalog::BUILTIN_REV}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "wb_model_catalog");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "glm-5.3").rate, Some(0.0), "WB rate=0 = 免费声明（命中 buddy 侧透传）");
    }

    /// 同 canonical 重复 Trae 条目去重（首条胜出）
    #[test]
    fn t09_duplicate_canonical_deduped() {
        // wb 侧放无关模型（空目录语义不可表达，会回退内置表）
        let f = fixture(&[("glm-5.3", None), ("GLM-5.3", None)], &["hy4"], None);
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(list.len(), 2, "glm-5.3 去重后仅剩 glm-5.3 + hy4");
        let g: Vec<&UnifiedModel> = list
            .iter()
            .filter(|m| canonical_id(&m.id) == "glm-5.3")
            .collect();
        assert_eq!(g.len(), 1, "同 canonical 仅保留一条");
        assert_eq!(g[0].id, "glm-5.3", "首条胜出（小写原样形态）");
    }

    /// L4 视觉模型名推断：数字+V 模式（如 GLM-5V-Turbo）
    #[test]
    fn t10_l4_vision_name_inference() {
        let f = fixture(&[("GLM-5V-Turbo", None)], &[], None);
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "GLM-5V-Turbo").supports_image, Some(true));
        assert!(
            find(&list, "GLM-5V-Turbo").efforts.is_empty(),
            "turbo 不再按名称推断档位（issue #31）"
        );
    }

    /// 人工维护值在官网同步后保留（§10 关键断言）：同步重写 api_models.json
    /// 不触碰 trae_model_meta.json（文件隔离），聚合仍取 L1 优先于 L2
    #[test]
    fn t11_manual_meta_survives_official_sync() {
        let f = fixture(&[("glm-5.3", None)], &["hy4"], None);
        meta_set(
            &f.dir,
            " GLM-5.3 ",
            TraeModelMeta {
                label: Some("人工名".into()),
                rate: Some(0.42),
                context_length: Some(999_999),
                ..Default::default()
            },
        )
        .unwrap();
        // 模拟官网同步：parse_official 整表重写 api_models（新倍率 0.99 + 新增条目）
        crate::store::db(&f.dir)
            .kv_set(
                "api_models",
                &json!([
                    {"id": "glm-5.3", "label": "GLM-5.3", "rate": 0.99},
                    {"id": "new-official-model", "label": "New"}
                ]),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "api_models");
        let list = unified_models(&f.dir, true, true, true);
        let g = find(&list, "glm-5.3");
        assert_eq!(g.rate, Some(0.42), "L1 人工值保留，不被同步值覆盖");
        assert_eq!(g.display, "人工名");
        assert_eq!(g.context_length, Some(999_999));
        assert!(g.manual);
        assert_eq!(find(&list, "new-official-model").id, "new-official-model", "同步新增条目可见");
        // meta 文件未被同步重写触碰（文件隔离）
        assert!(load_meta(&f.dir).contains_key("glm-5.3"));
    }

    /// v4：统一目录命中侧跟随 nodes 链（显式链优先于 custom 同名源与旧 priority）
    #[test]
    fn tv4_catalog_source_follows_nodes_chain() {
        let f = fixture(&[("Kimi-K2.7-Code", None)], &["kimi-k2.7-code"], None);
        // 显式 nodes 链 → 顶层展示取链首命中的启用源。
        crate::store::db(&f.dir)
            .kv_set(
                "dispatch_policy",
                &json!({"nodes": ["trae"], "priority": ["buddy"], "fallback": true}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "kimi-k2.7-code").display, "Kimi-K2.7-Code");

        // custom 同名源不得绕过显式链抢占展示命中侧（dispatch 已无 custom ⓪ 短路）。
        crate::store::docs::custom_models_save(
            &crate::store::db(&f.dir),
            &crate::api_server::custom_models::CustomModelsFile {
                models: vec![crate::api_server::custom_models::CustomModel {
                    id: "cm-nodes0001".into(),
                    name: "kimi-k2.7-code".into(),
                    base_url: "https://x".into(),
                    enabled: true,
                    rate: 0.0,
                    ..Default::default()
                }],
                updated_at: 0,
            },
        )
        .unwrap();
        super::super::config_cache::invalidate(&f.dir, "custom_models");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "kimi-k2.7-code").rate, Some(0.83));

        // per_model 严格覆盖 nodes：模型级链优先。
        crate::store::db(&f.dir)
            .kv_set(
                "dispatch_policy",
                &json!({"nodes": ["trae"], "priority": ["buddy"], "fallback": true,
                        "per_model": {"kimi-k2.7-code": ["buddy"]}}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "kimi-k2.7-code").display, "KIMI-K2.7-CODE");
    }

    /// 双源顶层 display / supports_image 跟随调度策略命中侧（修复：不再无条件取 WB 值）
    #[test]
    fn t12_dual_display_and_image_follow_policy() {
        // kimi-k2.7-code：Trae 侧 L4 推断图片不支持（Code 系列）、label = id；
        // WB 侧 display 大写、图片支持 true
        let f = fixture(&[("Kimi-K2.7-Code", None)], &["kimi-k2.7-code"], None);
        // 默认策略 buddy 优先 → 展示名/图片 = WB 值
        let list = unified_models(&f.dir, true, true, true);
        let m = find(&list, "kimi-k2.7-code");
        assert_eq!(m.display, "KIMI-K2.7-CODE");
        assert_eq!(m.supports_image, Some(true));
        // per_model 覆盖为 trae 优先 → 展示名 = Trae 侧 L2 label、图片 = Trae 侧 L4 推断
        crate::store::db(&f.dir)
            .kv_set(
                "dispatch_policy",
                &json!({"priority": ["buddy", "trae"],
                   "per_model": {"kimi-k2.7-code": ["trae", "buddy"]}, "fallback": true}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let list = unified_models(&f.dir, true, true, true);
        let m = find(&list, "kimi-k2.7-code");
        assert_eq!(m.display, "Kimi-K2.7-Code");
        assert_eq!(m.supports_image, Some(false));
        // 命中 trae 且 Trae 侧未声明图片（glm-5.3 L4 无推断）→ 退 WB 声明兜底
        let f2 = fixture(&[("glm-5.3", None)], &["glm-5.3"], None);
        crate::store::db(&f2.dir)
            .kv_set("dispatch_policy", &json!({"priority": ["trae", "buddy"], "fallback": true}))
            .unwrap();
        super::super::config_cache::invalidate(&f2.dir, "dispatch_policy");
        let list2 = unified_models(&f2.dir, true, true, true);
        let g = find(&list2, "glm-5.3");
        assert_eq!(g.display, "glm-5.3", "命中 trae → Trae 侧展示名");
        assert_eq!(g.supports_image, Some(true), "Trae 侧未声明退 WB 兜底");
    }

    /// disabled 自定义条目不得覆盖聚合视图顶层 supports_image（仅 enabled 参与）。
    /// 用不在内置目录的唯一模型名，避开 wb_catalog 缺失自愈内置表的干扰
    #[test]
    fn t13_disabled_custom_entry_does_not_override_supports_image() {
        // Trae 侧 L4 对 my-vision-model 无图片推断 → supports_image = None；
        // disabled 自定义条目声明 supports_image=true → 不得覆盖
        let f = fixture(&[("my-vision-model", None)], &[], None);
        // SQLite 化（P3）：custom_models 表
        crate::store::docs::custom_models_save(
            &crate::store::db(&f.dir),
            &crate::api_server::custom_models::CustomModelsFile {
                models: vec![crate::api_server::custom_models::CustomModel {
                    id: "cm1".into(),
                    name: "my-vision-model".into(),
                    base_url: "https://x".into(),
                    enabled: false,
                    supports_image: true,
                    ..Default::default()
                }],
                updated_at: 0,
            },
        )
        .unwrap();
        super::super::config_cache::invalidate(&f.dir, "custom_models");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(
            find(&list, "my-vision-model").supports_image,
            None,
            "disabled 条目不覆盖顶层 supports_image"
        );
        // enabled 条目参与覆盖 → true
        crate::store::docs::custom_models_save(
            &crate::store::db(&f.dir),
            &crate::api_server::custom_models::CustomModelsFile {
                models: vec![crate::api_server::custom_models::CustomModel {
                    id: "cm1".into(),
                    name: "my-vision-model".into(),
                    base_url: "https://x".into(),
                    enabled: true,
                    supports_image: true,
                    ..Default::default()
                }],
                updated_at: 0,
            },
        )
        .unwrap();
        super::super::config_cache::invalidate(&f.dir, "custom_models");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "my-vision-model").supports_image, Some(true));
    }

    /// 自定义模型 rate=0 = 免费（有效展示语义）：source/顶层均透传 Some(0.0)，
    /// 帮助列表按「免费」徽标展示（不得再当「未声明」丢弃为 None）
    #[test]
    fn t14_custom_zero_rate_is_free() {
        let f = fixture(&[], &[], None);
        // SQLite 化（P3）：custom_models 表
        crate::store::docs::custom_models_save(
            &crate::store::db(&f.dir),
            &crate::api_server::custom_models::CustomModelsFile {
                models: vec![crate::api_server::custom_models::CustomModel {
                    id: "cm1".into(),
                    name: "my-free-model".into(),
                    base_url: "https://x".into(),
                    enabled: true,
                    rate: 0.0,
                    ..Default::default()
                }],
                updated_at: 0,
            },
        )
        .unwrap();
        super::super::config_cache::invalidate(&f.dir, "custom_models");
        let list = unified_models(&f.dir, true, true, true);
        let m = find(&list, "my-free-model");
        assert_eq!(m.rate, Some(0.0), "rate=0 必须透传为免费（Some(0.0)）");
        assert_eq!(m.sources[0].rate, Some(0.0));
    }

    /// P1 上游组目录聚合（方案 §4.4/§4.6）：同 canonical 两条 custom 条目
    /// 聚合后目录单行单 custom 源；倍率取组内最小；组内一条 disabled 不影响
    /// 整体可命中（enabled = 任一条 enabled）
    #[test]
    fn t13b_custom_group_aggregates_single_row_min_rate() {
        let f = fixture(&[], &[], None);
        let cm = |id: &str, url: &str, rate: f64, enabled: bool| {
            crate::api_server::custom_models::CustomModel {
                id: id.into(),
                name: "My-Relay-Model".into(),
                base_url: url.into(),
                enabled,
                rate,
                ..Default::default()
            }
        };
        crate::store::docs::custom_models_save(
            &crate::store::db(&f.dir),
            &crate::api_server::custom_models::CustomModelsFile {
                models: vec![
                    cm("cm-a", "https://a.example.com", 0.05, true),
                    cm("cm-b", "https://b.example.com", 0.01, true),
                    // 完全第三条：disabled 且 rate=0（免费）——不得污染组内最小倍率
                    cm("cm-c", "https://c.example.com", 0.0, false),
                ],
                updated_at: 0,
            },
        )
        .unwrap();
        super::super::config_cache::invalidate(&f.dir, "custom_models");
        let list = unified_models(&f.dir, true, true, true);
        let hits: Vec<_> = list.iter().filter(|m| m.id == "My-Relay-Model").collect();
        assert_eq!(hits.len(), 1, "同 canonical 多条必须聚合为目录单行");
        let m = hits[0];
        let custom_sources: Vec<_> = m.sources.iter().filter(|s| s.pool == "custom").collect();
        assert_eq!(custom_sources.len(), 1, "单 custom 源标记（非多条）");
        assert_eq!(custom_sources[0].rate, Some(0.01), "倍率取组内 enabled 最小（disabled 免费(0) 条目不污染）");
        assert!(custom_sources[0].enabled, "任一条 enabled 即整体可命中");
        assert_eq!(m.rate, Some(0.01), "顶层展示倍率随聚合倍率");
    }

    // ==================== issue #26 全局模型白名单 ====================

    /// save 归一（canonical + 去空 + 去重保序）/ 回读 / 判定语义（空 = 不限）
    #[test]
    fn t15_whitelist_save_normalize_and_allows() {
        let f = fixture(&[("glm-5.3", None)], &[], None);
        let saved = save_whitelist(
            &f.dir,
            &["  GLM-5.3 ".into(), "".into(), "glm-5.3".into(), "DeepSeek-V4-Flash".into()],
        )
        .unwrap();
        // 归一 + 去空 + 去重保序
        assert_eq!(saved, vec!["glm-5.3".to_string(), "deepseek-v4-flash".to_string()]);
        assert_eq!(load_whitelist(&f.dir), saved, "回读与保存值一致");
        // 命中：canonical 化匹配（大小写/空白不敏感）
        assert!(whitelist_allows(&saved, "glm-5.3"));
        assert!(whitelist_allows(&saved, "  DeepSeek-V4-Flash "));
        assert!(!whitelist_allows(&saved, "kimi-k3"));
        // 空名单 = 不限（未保存时缺失也是空）
        assert!(whitelist_allows(&[], "anything"));
        // 空保存 → 归一为空列表（= 不限）
        let cleared = save_whitelist(&f.dir, &[]).unwrap();
        assert!(cleared.is_empty());
        assert!(whitelist_allows(&load_whitelist(&f.dir), "kimi-k3"));
    }

    /// unified_models_whitelisted：白名单过滤对外目录；空名单全量透传
    #[test]
    fn t16_unified_models_whitelisted_filter() {
        let f = fixture(&[("glm-5.3", None)], &["hy4"], None);
        // 空名单 → 全量
        let all = unified_models_whitelisted(&f.dir, true, true, true);
        assert_eq!(all.len(), 2);
        // 仅 glm-5.3 → hy4 被过滤
        save_whitelist(&f.dir, &["GLM-5.3".to_string()]).unwrap();
        let filtered = unified_models_whitelisted(&f.dir, true, true, true);
        assert_eq!(filtered.len(), 1);
        assert_eq!(canonical_id(&filtered[0].id), "glm-5.3");
    }

    /// 未知条目允许保存（先建名单后同步目录的工作流，save 不校验目录）；
    /// 仅含未知条目时对外目录收紧为空（/v1/models 无可返回模型，不静默放行）
    #[test]
    fn t17_whitelist_unknown_entries_and_empty_catalog() {
        let f = fixture(&[("glm-5.3", None)], &[], None);
        // 目录不存在的条目可直接保存
        let saved = save_whitelist(
            &f.dir,
            &["future-model-x".to_string(), "GLM-5.3".to_string()],
        )
        .unwrap();
        assert_eq!(saved.len(), 2, "未知 + 已知条目均入库");
        assert_eq!(load_whitelist(&f.dir), saved);
        // 已知模型保留，未知条目不产生目录条目
        let filtered = unified_models_whitelisted(&f.dir, true, true, true);
        assert_eq!(filtered.len(), 1);
        assert_eq!(canonical_id(&filtered[0].id), "glm-5.3");
        // 仅未知条目 → 对外目录为空
        save_whitelist(&f.dir, &["future-model-x".to_string()]).unwrap();
        assert!(unified_models_whitelisted(&f.dir, true, true, true).is_empty());
    }

    // ==================== issue #31 档位统一（并集 + 归一） ====================

    /// 双源档位声明取并集（WB 不再覆盖 Trae 侧），context 按命中侧选定
    #[test]
    fn t18_dual_source_efforts_union_and_context_hit_side() {
        // glm-5.3：Trae 侧 L3 实证 [low,high,xhigh]；WB 侧目录 [low,medium,high]
        let f = fixture(&[("glm-5.3", None)], &["glm-5.3"], None);
        let list = unified_models(&f.dir, true, true, true);
        let m = find(&list, "glm-5.3");
        assert_eq!(
            m.efforts,
            vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string()
            ],
            "双源并集：Trae 实证 ∪ WB 目录"
        );
        // context 按命中侧选定（issue #38-4）：默认策略 buddy 优先 → WB 目录值
        assert_eq!(m.context_length, Some(200_000));
        // per_model 覆盖为 trae 优先 → 命中 trae → Trae L3 诚实兜底 128K
        //（主条目不声明 1M，issue #31）
        crate::store::db(&f.dir)
            .kv_set(
                "dispatch_policy",
                &json!({"priority": ["buddy", "trae"],
                    "per_model": {"glm-5.3": ["trae", "buddy"]}, "fallback": true}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(find(&list, "glm-5.3").context_length, Some(CTX_128K));
    }

    /// L2 同步档位归一：wire 值（light/extra_high）映射统一档位，
    /// 已是统一值的保留、大小写归一、未知值丢弃；L2 非空时不回退 L3 实证表
    #[test]
    fn t19_l2_efforts_normalized_to_unified() {
        let f = fixture(&[], &[], None);
        crate::store::db(&f.dir)
            .kv_set(
                "api_models",
                &json!([
                    {"id": "wire-model", "label": "W", "efforts": ["light", "extra_high"]},
                    {"id": "mixed-model", "label": "M", "efforts": ["light", "low", "bogus", "HIGH"]}
                ]),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "api_models");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(
            find(&list, "wire-model").efforts,
            vec!["low".to_string(), "xhigh".to_string()],
            "wire 值归一为统一档位"
        );
        assert_eq!(
            find(&list, "mixed-model").efforts,
            vec!["low".to_string(), "high".to_string()],
            "统一值保留 / 大小写归一 / 未知值丢弃 / 去重"
        );
    }

    /// /v1/models 上下文诚实口径（issue #31）：L2 dev 槽（实际请求口径）传导为
    /// 统一 context_length；max 声明槽不冒充——即使 L2 带出 1M 声明也取 dev 值
    #[test]
    fn t20_l2_dev_slot_flows_through_max_not_claimed() {
        let f = fixture(&[], &[], None);
        crate::store::db(&f.dir)
            .kv_set(
                "api_models",
                &json!([
                    {"id": "ctx-model", "label": "C",
                     "context_length": 168000, "context_length_max": 1000000},
                    {"id": "ctx-max-only", "label": "M", "context_length_max": 1000000}
                ]),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "api_models");
        let list = unified_models(&f.dir, true, true, true);
        assert_eq!(
            find(&list, "ctx-model").context_length,
            Some(168_000),
            "dev 实际口径胜出，1M 声明不冒充（issue #31）"
        );
        // 仅 max（dev 缺失）→ 不冒充声明值，回落 L3 保守 128K
        assert_eq!(
            find(&list, "ctx-max-only").context_length,
            Some(CTX_128K),
            "仅声明槽不冒充实际口径，L3 保守兜底"
        );
    }

    /// L2 全未知档位（脏数据）不遮蔽 L3 实证表：归一后为空视为未声明，
    /// 回退 L3（审查修复：原判断用原始 efforts 非空，脏档位会静默清空档位列）
    #[test]
    fn t21_l2_all_unknown_efforts_fall_back_to_l3() {
        let f = fixture(&[], &[], None);
        crate::store::db(&f.dir)
            .kv_set(
                "api_models",
                &json!([
                    {"id": "glm-5.3", "label": "G", "efforts": ["bogus-a", "bogus-b"]}
                ]),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "api_models");
        let list = unified_models(&f.dir, true, true, true);
        // 双源并集：WB 内置 [low,medium,high] ∪ Trae L3 实证 [low,high,xhigh]；
        // 修复前 L2 脏档位遮蔽 L3 → 实证侧为空 → 并集缺 xhigh
        assert_eq!(
            find(&list, "glm-5.3").efforts,
            vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string()
            ],
            "L2 脏档位归一为空 → 回退 L3 实证表（xhigh 仅来自 L3）"
        );
    }

    /// issue #145 渠道内单模型开关：L1 meta.enabled=false → 该模型 Trae 源标记
    /// disabled（目录条目保留，管理端可见可重新启用）；未设置/显式 true 不受影响
    #[test]
    fn t22_meta_enabled_false_marks_trae_source_disabled() {
        let f = fixture(
            &[("Kimi-K3.1-Pro", None), ("DeepSeek-V4-Flash", None)],
            &[],
            Some(json!({
                "kimi-k3.1-pro": {"enabled": false},
                "deepseek-v4-flash": {"enabled": true}
            })),
        );
        let list = unified_models(&f.dir, true, true, true);
        let kimi = find(&list, "Kimi-K3.1-Pro");
        assert_eq!(kimi.sources.len(), 1, "wb 目录为空 → Kimi 仅 Trae 源");
        assert!(
            kimi.sources[0].disabled,
            "meta.enabled=false → 源级静态禁用"
        );
        // 显式 true：与未设置同语义，不禁用
        let ds = find(&list, "DeepSeek-V4-Flash");
        assert!(ds.sources.iter().all(|s| !s.disabled));
    }

    /// vendor_of 系列推断：CodeArts 实测模型 openpangu-* → 华为盘古；
    /// 未知前缀仍为空串（前端显示 —）
    #[test]
    fn t23_vendor_of_openpangu_is_huawei_pangu() {
        assert_eq!(vendor_of("openpangu-2.0-flash"), "华为盘古");
        assert_eq!(vendor_of("openpangu-2.1-pro"), "华为盘古");
        assert_eq!(vendor_of("openpangu"), "华为盘古");
        assert_eq!(vendor_of("unknown-model-x"), "");
    }

    /// T10：思考档位按来源池隔离存储（sources[].efforts），顶层 efforts 保持多池并集：
    /// kimi-k3.2-flash 与 glm-5.3-flash Trae 权威 3 档 [low, high, xhigh]，
    /// doubao-seed-code / step-5-preview Trae 权威 2 档 [low, high]，
    /// mimo-v2.6-pro / minimax-m3（明确不支持思考）与表外未知模型 Trae 源均为空数组，
    /// 顶层仍保留多池并集
    #[test]
    fn t25_source_efforts_isolated_per_pool() {
        let f = fixture(&[], &[], None);
        crate::store::db(&f.dir)
            .kv_set(
                "api_models",
                &json!([
                    {"id": "kimi-k3.2-flash", "label": "Kimi-K3.2-Flash"},
                    {"id": "glm-5.3-flash", "label": "GLM-5.3-Flash"},
                    {"id": "doubao-seed-code", "label": "Doubao-Seed-Code"},
                    {"id": "step-5-preview", "label": "Step-5-Preview"},
                    {"id": "mimo-v2.6-pro", "label": "MiMo-V2.6-Pro"},
                    {"id": "minimax-m3", "label": "MiniMax-M3"},
                    {"id": "unverified-trae-model", "label": "Unverified-Trae-Model"}
                ]),
            )
            .unwrap();
        crate::store::db(&f.dir)
            .kv_set(
                "wb_model_catalog",
                &json!({
                    "models": [
                        {
                            "id": "kimi-k3.2-flash",
                            "display": "Kimi K3.2 Flash",
                            "context_length": 200000,
                            "max_tokens": 64000,
                            "supports_image": false,
                            "supported_efforts": ["max", "low", "high", "medium", "xhigh"],
                            "rate": 0.2
                        },
                        {
                            "id": "glm-5.3-flash",
                            "display": "GLM 5.3 Flash",
                            "context_length": 200000,
                            "max_tokens": 64000,
                            "supports_image": false,
                            "supported_efforts": ["low", "medium", "high"],
                            "rate": 0.1
                        },
                        {
                            "id": "doubao-seed-code",
                            "display": "Doubao Seed Code",
                            "context_length": 256000,
                            "max_tokens": 64000,
                            "supports_image": false,
                            "supported_efforts": ["low", "medium", "high"],
                            "rate": 0.1
                        },
                        {
                            "id": "mimo-v2.6-pro",
                            "display": "MiMo V2.6 Pro",
                            "context_length": 200000,
                            "max_tokens": 64000,
                            "supports_image": false,
                            "supported_efforts": ["low", "medium", "high"],
                            "rate": 0.1
                        },
                        {
                            "id": "unverified-trae-model",
                            "display": "Unverified Trae Model",
                            "context_length": 200000,
                            "max_tokens": 64000,
                            "supports_image": false,
                            "supported_efforts": ["low", "medium", "high"],
                            "rate": 0.1
                        }
                    ],
                    "builtin_rev": crate::api_server::wb_catalog::BUILTIN_REV
                }),
            )
            .unwrap();
        super::super::config_cache::invalidate(&f.dir, "api_models");
        super::super::config_cache::invalidate(&f.dir, "wb_model_catalog");

        let list = unified_models(&f.dir, true, true, true);
        let kimi = find(&list, "kimi-k3.2-flash");
        let trae_src = kimi.sources.iter().find(|s| s.pool == "trae").unwrap();
        let buddy_src = kimi.sources.iter().find(|s| s.pool == "buddy").unwrap();
        assert_eq!(
            trae_src.efforts,
            vec!["low".to_string(), "high".to_string(), "xhigh".to_string()],
            "Trae 源按权威表仅声明 3 档"
        );
        assert_eq!(
            buddy_src.efforts,
            vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
            ],
            "Buddy 源按统一档位序归一为 5 档"
        );
        assert_eq!(
            kimi.efforts,
            vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
            ],
            "顶层 efforts 保持多池并集"
        );

        // glm-5.3-flash：Trae 3 档 [low, high, xhigh]，Buddy 保持 [low, medium, high]，顶层 4 档并集
        let flash = find(&list, "glm-5.3-flash");
        let flash_trae = flash.sources.iter().find(|s| s.pool == "trae").unwrap();
        let flash_buddy = flash.sources.iter().find(|s| s.pool == "buddy").unwrap();
        assert_eq!(
            flash_trae.efforts,
            vec!["low".to_string(), "high".to_string(), "xhigh".to_string()],
            "glm-5.3-flash Trae 源按权威表声明 3 档"
        );
        assert_eq!(
            flash_buddy.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        assert_eq!(
            flash.efforts,
            vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
            ]
        );

        // 2 档模型：doubao-seed-code / step-5-preview Trae 源均为 [low, high]
        let seed_code = find(&list, "doubao-seed-code");
        let seed_trae = seed_code.sources.iter().find(|s| s.pool == "trae").unwrap();
        let seed_buddy = seed_code.sources.iter().find(|s| s.pool == "buddy").unwrap();
        assert_eq!(
            seed_trae.efforts,
            vec!["low".to_string(), "high".to_string()],
            "doubao-seed-code Trae 源按权威表声明 2 档"
        );
        assert_eq!(
            seed_buddy.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        assert_eq!(
            seed_code.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );

        let step5 = find(&list, "step-5-preview");
        let step5_trae = step5.sources.iter().find(|s| s.pool == "trae").unwrap();
        assert_eq!(
            step5_trae.efforts,
            vec!["low".to_string(), "high".to_string()],
            "step-5-preview Trae 源按权威表声明 2 档"
        );
        assert_eq!(step5.efforts, vec!["low".to_string(), "high".to_string()]);

        // 明确不支持思考的模型（mimo-v2.6-pro / minimax-m3）：Trae 源为空数组，不混入 Buddy 声明
        let mimo = find(&list, "mimo-v2.6-pro");
        let mimo_trae = mimo.sources.iter().find(|s| s.pool == "trae").unwrap();
        let mimo_buddy = mimo.sources.iter().find(|s| s.pool == "buddy").unwrap();
        assert!(mimo_trae.efforts.is_empty(), "mimo-v2.6-pro Trae 源不支持思考应为空");
        assert_eq!(
            mimo_buddy.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        assert_eq!(
            mimo.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );

        let mm3 = find(&list, "minimax-m3");
        let mm3_trae = mm3.sources.iter().find(|s| s.pool == "trae").unwrap();
        assert!(mm3_trae.efforts.is_empty(), "minimax-m3 Trae 源不支持思考应为空");
        assert!(mm3.efforts.is_empty());

        // 表外真正未知模型：Trae 源诚实为空，不混入 Buddy 侧声明；顶层仍保留多池并集
        let unverified = find(&list, "unverified-trae-model");
        let unverified_trae = unverified.sources.iter().find(|s| s.pool == "trae").unwrap();
        let unverified_buddy = unverified.sources.iter().find(|s| s.pool == "buddy").unwrap();
        assert!(unverified_trae.efforts.is_empty(), "表外未知模型 Trae 源应为空数组");
        assert_eq!(
            unverified_buddy.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        assert_eq!(
            unverified.efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
    }
}
