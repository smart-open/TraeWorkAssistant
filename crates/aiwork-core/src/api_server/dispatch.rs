//! 统一调度器（unified-api-gateway-design §4）
//!
//! 资源化调度：Trae / Buddy 降级为两份"服务资源池"，请求按模型 ID 匹配可用
//! 资源池集合（统一目录派生），按 `dispatch_policy.json` 配置的调度策略统一选池。
//!
//! 请求处理流程（§4.1）：
//! ① 鉴权（auth 中间件，不变）→ ② 模型名归一化（wb_model_route 四段管线，
//! 定位为"名字归一化层"全保留）→ ③ 查统一目录得 sources（剔除 enabled=false）
//! → ④ 选池（会话池粘性 TTL 内优先沿用 → 否则 dispatch_policy 优先级序，
//! per_model 覆盖）→ ⑤ 池内调度（沿用各池现有算法，由各执行路径自理）
//! → ⑥ 池间故障转移（仅双源模型）→ ⑦ 记账 is_wb 分桶（不变）。
//!
//! 命名约定（v1.2 §2）：对外池标识统一 `trae` / `buddy`；内部实现 wb_* 前缀
//! 保留不改名，本模块做标识映射（TargetPool::Buddy ↔ wb_* 数据）。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::models_sync;
use super::unified_catalog::canonical_id;
use super::wb_model_route;
use super::ApiSharedState;
use crate::tasks::qoder_upstream;

/// 池优先级默认序：显式化现状（Buddy 目录命中即 Buddy）。
/// Qoder 追加尾部：双源/三源模型的默认命中顺序保持改造前行为
///（Buddy → Trae），Qoder 池仅在前两者不可用或单源时接管（§9.1 零行为差异）
pub fn default_priority() -> Vec<String> {
    vec!["buddy".into(), "trae".into(), "qoder".into(), "codearts".into()]
}

/// 池固定序（A2 共享常量）：候选序尾部补全与统一目录显示层兜底回退共用同一
/// 顺序，杜绝两处字面量漂移（unified_catalog 曾按 sources 插入序回退，buddy-ai
/// 被插在 trae 之前与默认候选序不一致）。默认 priority 下尾部补全结果
/// [buddy, trae, qoder, buddy-ai, codearts, custom]；custom 保持尾部兜底位。
pub const POOL_FIXED_ORDER: [TargetPool; 6] = [
    TargetPool::Buddy,
    TargetPool::Trae,
    TargetPool::Qoder,
    TargetPool::BuddyAi,
    TargetPool::CodeArts,
    TargetPool::Custom,
];

/// 资源池标识（对外统一 `trae` / `buddy` / `qoder` / `codearts` / `buddy-ai` / `custom`）。
/// v3 拍板：custom 为第五资源池参与统一调度规则（priority / per_model / Smart /
/// Key 绑定 / fallback 全链路生效），默认候选序尾部兜底——不再「命中即直达」
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetPool {
    Trae,
    Buddy,
    /// Buddy 国际版（buddy-ai 独立池，阶段 2）：与 `buddy` 档平级的独立档位，
    /// 模型源判定共用 wb 目录（R-9 两域同一账号体系，同名模型跨区不混轮靠独立池保证）；
    /// 默认不启用（buddy_ai_enabled，用户在 API 服务页显式开启国际档——避免
    /// 用户仍在国内账号消耗时模型被静默路由到国际池的歧义）
    BuddyAi,
    /// 自定义模型上游组（P1 同名多条 = 上游组；custom_lb 组内负载均衡 + 熔断；
    /// v3：普通池参与统一调度，`custom/模型名` 前缀锁池、per_model/Key 绑定可写 custom）
    Custom,
    /// Qoder 上游（p3-3，gateway.qoder.com.cn 推理网关；Qoder 目录命中即源）
    Qoder,
    /// CodeArts 上游（华为云码道，snap-access 推理网关；AK/SK 签名请求，
    /// 目录命中即源；开关默认关，用户在资源调度页显式开启）
    CodeArts,
}

impl TargetPool {
    pub fn as_str(self) -> &'static str {
        match self {
            TargetPool::Trae => "trae",
            TargetPool::Buddy => "buddy",
            TargetPool::BuddyAi => "buddy-ai",
            TargetPool::Custom => "custom",
            TargetPool::Qoder => "qoder",
            TargetPool::CodeArts => "codearts",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "trae" => Some(TargetPool::Trae),
            "buddy" => Some(TargetPool::Buddy),
            "buddy-ai" => Some(TargetPool::BuddyAi),
            "qoder" => Some(TargetPool::Qoder),
            "codearts" => Some(TargetPool::CodeArts),
            // v3 拍板：custom 转正——前缀锁池（custom/xxx）与 per_model/priority
            // 写入 "custom" 随 parse 打通自然生效
            "custom" => Some(TargetPool::Custom),
            _ => None,
        }
    }
}

/// 解析池前缀模型 id（issue #90 修复③a）：`trae/xxx` / `buddy/xxx` / `qoder/xxx`
/// / `custom/xxx` → (锁定池, 裸模型名)。v3：custom 前缀锁池直达（单池候选、
/// 不可用显式报错不跨池回退，与其他池前缀同语义）。
/// 前缀段/裸名均 trim + 小写比对；裸名为空视为无效前缀，原样透传（不误吞
/// 斜杠模型名）。白名单准入（routes::whitelist_check）复用本函数剥离前缀。
pub(crate) fn split_pool_prefix(model: &str) -> Option<(TargetPool, &str)> {
    let (prefix, bare) = model.split_once('/')?;
    if bare.trim().is_empty() {
        return None;
    }
    Some((TargetPool::parse(prefix)?, bare.trim()))
}

// ==================== 调度策略配置（§4.2） ====================

/// 池间调度策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DispatchStrategy {
    /// 智能调度（默认）：按请求模型对可用源池排序——
    /// ① 池内最早积分到期优先（无到期数据视为最晚，后置）
    /// ② 该模型倍率小者优先（0 = 免费最优；未声明视为最大，后置）
    /// ③ 池内健康账号剩余积分总和多优先
    /// 全并列时回退固定优先级序（Buddy 优先现状）；per_model 显式覆盖不受重排影响
    #[default]
    Smart,
    /// 固定优先级（改造前现状）：严格按 priority/per_model 顺序取首个可用池
    Priority,
}

/// `data/dispatch_policy.json`：池间策略 + 池优先级 + 模型级覆盖 + 回退开关。
/// 优先级缺失回退默认 `["buddy","trae"]`（与现状路由行为一致，§9.1）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchPolicy {
    /// 池间调度策略（缺省 smart）
    #[serde(default)]
    pub strategy: DispatchStrategy,
    /// 池优先级顺序数组（取值 `trae` / `buddy`；priority 模式或 smart 并列时生效）
    #[serde(default = "default_priority")]
    pub priority: Vec<String>,
    /// 模型级覆盖（键为 canonical_id，值同为优先级数组），优先于 priority；
    /// 显式覆盖的模型不做智能重排（用户显式配置优先）
    #[serde(default)]
    pub per_model: HashMap<String, Vec<String>>,
    /// 双源模型首选池不可用时按序回退；关闭后仅用首选池
    #[serde(default = "default_true")]
    pub fallback: bool,
    /// 节点链（v4 nodes 模式）：显式池节点序列（`trae` / `buddy` / `buddy-ai` /
    /// `qoder` / `codearts` / `custom`）+ 特殊节点 `auto`（在原位对链上未出现的
    /// 其余池按 smart 序兜底）。从前到后取首个预检健康池，其余节点构成执行期
    /// 移交链；除 auto 展开外不再按 POOL_FIXED_ORDER 补尾。
    /// None = 旧 JSON 未保存（按 strategy/priority/fallback 存量映射）；
    /// Some(vec![]) = 用户显式保存空链——显式空链 ≡ `[auto]`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes: Option<Vec<String>>,
    /// 账号保留剩余积分（issue #91）：剩余 ≤ 该值的账号暂停调度（0 = 关闭），
    /// 默认 50——防止账号积分被调度耗尽后连免费模型也不可用
    #[serde(default = "default_reserve_credits")]
    pub reserve_credits: f64,
    /// /v1/models 为多源同名模型附带池前缀别名条目（issue #90 修复③a）：
    /// `trae/xxx` / `buddy/xxx` / `qoder/xxx`——三家池同名模型倍率与效果不同，
    /// 开启后客户端可按前缀点名指定池服务（resolve_target 按前缀锁定单池）。
    /// 默认关（目录保持原形态，零行为差异）
    #[serde(default)]
    pub model_source_labels: bool,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_true() -> bool {
    true
}

fn default_reserve_credits() -> f64 {
    50.0
}

impl Default for DispatchPolicy {
    fn default() -> Self {
        DispatchPolicy {
            strategy: DispatchStrategy::Smart,
            priority: default_priority(),
            per_model: HashMap::new(),
            fallback: true,
            nodes: None,
            reserve_credits: default_reserve_credits(),
            model_source_labels: false,
            updated_at: 0,
        }
    }
}

/// 读取调度策略：缺失/损坏回退默认（不落盘——首次 set 时才写，保持数据干净）。
/// SQLite 化（P2）：kv 文档直读（单行 SELECT+解析 µs 级，替代原 mtime 解析缓存）。
pub fn load_policy(data_dir: &Path) -> DispatchPolicy {
    // 热路径缓存（批次 A）：resolve_target 每请求读取；写路径 save_policy 显式失效
    super::config_cache::get_or_load(data_dir, "dispatch_policy", || load_policy_uncached(data_dir))
}

/// 是否「存量安装」（用于区分「从未保存策略的老用户」与「全新安装」）：
/// 三池账号表任一非空，或 SQLite 化前的 checkin_accounts.json 仍在
fn has_existing_accounts(data_dir: &std::path::Path) -> bool {
    let db = crate::store::db(data_dir);
    for table in ["accounts", "wb_accounts", "qoder_accounts"] {
        if matches!(db.rows_all(table), Ok(rows) if !rows.is_empty()) {
            return true;
        }
    }
    // SQLite 化前的老版本：JSON 未迁出（或迁移尚未执行）也算存量
    data_dir.join("data").join("checkin_accounts.json").exists()
}

fn load_policy_uncached(data_dir: &Path) -> DispatchPolicy {
    let db = crate::store::db(data_dir);
    // 存量策略兼容（issue #91 审查）：reserve_credits 默认 50 只对**新建**策略成立。
    // 已是既有记录但缺该字段（1.4.9 及更早落盘的 kv）若沿用 serde 默认值，
    // 用户升级后会在无感知情况下突然启用 50 保留额过滤——余额偏低的账号停止
    // 调度、可能直接 NoHealthy。
    //   - 有 kv 记录但缺 reserve_credits 键 → 明确是旧落盘记录 → 按旧行为 0
    //   - 无 kv 记录：从未保存过策略，但**存量安装**（库里已有账号）同样按 0，
    //     真正全新安装才用默认 50
    let legacy_no_reserve = match db.kv_get_raw("dispatch_policy") {
        Some(raw) => serde_json::from_str::<serde_json::Value>(&raw)
            .map(|v| v.get("reserve_credits").is_none())
            .unwrap_or(false),
        None => has_existing_accounts(data_dir),
    };
    let mut p: DispatchPolicy = db.kv_get("dispatch_policy");
    if legacy_no_reserve {
        p.reserve_credits = 0.0;
    }
    // 防御：优先级数组非法值过滤 + 空数组回退默认
    let valid: Vec<String> = p
        .priority
        .iter()
        .filter_map(|s| TargetPool::parse(s).map(|t| t.as_str().to_string()))
        .collect();
    p.priority = if valid.is_empty() { default_priority() } else { valid };
    // 防御：保留积分阈值负值归零（0 = 关闭过滤）
    p.reserve_credits = p.reserve_credits.max(0.0);
    // per_model 键统一 canonical_id（与目录归并/元数据覆盖层同语义），
    // 值规范化（合法池名统一小写、auto 保留、去空白、非法值剔除，与 p.nodes 同口径）
    p.per_model = p
        .per_model
        .drain()
        .map(|(k, v)| {
            let canon_v = parse_chain(&v)
                .into_iter()
                .map(|n| match n {
                    ChainNode::Pool(t) => t.as_str().to_string(),
                    ChainNode::Auto => "auto".to_string(),
                })
                .collect();
            (canonical_id(&k), canon_v)
        })
        // 空模型级链保留：命中时等价 [auto]，不能被误当作「未配置」回落全局链
        .collect();
    // v4 nodes：节点链规范化（合法池名统一小写、auto 保留、非法值剔除）；
    // 缺省 None 保持——存量映射路径依赖「旧 JSON 未保存」与「显式空链」的区分
    p.nodes = p.nodes.map(|list| {
        parse_chain(&list)
            .into_iter()
            .map(|n| match n {
                ChainNode::Pool(t) => t.as_str().to_string(),
                ChainNode::Auto => "auto".to_string(),
            })
            .collect()
    });
    p
}

/// 保存调度策略（调用方负责校验后的最终形态落盘）
pub fn save_policy(data_dir: &Path, policy: &DispatchPolicy) -> Result<(), String> {
    let mut p = policy.clone();
    p.updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    crate::store::db(data_dir).kv_set("dispatch_policy", &p)?;
    // 写路径显式失效（批次 A）：策略改动即时生效
    super::config_cache::invalidate(data_dir, "dispatch_policy");
    Ok(())
}

// ==================== 选池决策（§4.3/§4.4） ====================

/// 调度错误（错误矩阵 §4.3，由端点按客户端协议映射响应格式）
// Copy 随 issue #186 候选链摘要取消：NoHealthy 携带 String 后不可 Copy
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchError {
    /// 仅 Buddy 源模型且 wb_enabled=false（保持现有 wb_upstream_disabled 语义）
    WbDisabled,
    /// 仅 Qoder 源模型且 qoder_enabled=false（同 WbDisabled 语义镜像）
    QoderDisabled,
    /// 仅 CodeArts 源模型且 codearts_enabled=false（同 WbDisabled 语义镜像）
    CodeArtsDisabled,
    /// 仅 Trae 源模型且 trae_enabled=false（同族镜像；Trae 开关默认开，
    /// 关闭属用户显式动作，与"池耗尽 503"区分开）
    TraeDisabled,
    /// 模型级冷却中（单源显式 429；双源已在选池时回退）。携带实际池——buddy /
    /// buddy-ai / qoder 冷却共用本变体，池标识需随错误下行，否则日志与用量看板
    /// 会把国际池/Qoder 的冷却记到国内 buddy 池（审查修复）
    ModelCooling(TargetPool, i64),
    /// issue #289：模型级冷却 + 最近归因（Qoder 池）。.2 = (成因 kind, 摘要,
    /// 时刻)——响应文案据此区分「上游排队/限流」「上游 5xx」「首字超时」，
    /// 用户不再对着裸 429 猜工具是否坏了；归因缺失（旧条目/探测前）时 None
    ModelCoolingWithCause(TargetPool, i64, Option<(String, String, String)>),
    /// 首选（唯一可用）池耗尽：无健康账号 / 全冷却。
    /// .1 = 候选链摘要（issue #186：逐池失败原因，形如
    /// `buddy=no_healthy_account,trae=no_healthy_account`，仅 resolve_target
    /// 主循环两条耗尽路径携带；测试直调等无候选序上下文的构造点传 None）
    NoHealthy(TargetPool, Option<String>),
    /// 池内账号全部处于软冷却（上游限流）：应回 429 + 退避秒数，
    /// 而非 503「无健康账号」——限流是瞬时的，退避后重试即可成功。
    /// .0 = 目标池，.1 = 最早恢复秒数
    PoolCooling(TargetPool, i64),
}

/// 选池结果
#[derive(Debug, Clone)]
pub struct Resolved {
    /// 实际服务的资源池
    pub pool: TargetPool,
    /// Buddy 池：四段管线归一化后的最终模型；Trae 池：后缀剥离后的基名
    /// （issue #31 T3.1，无后缀/透传语义 = 原名）；Custom：原名
    pub model: String,
    /// 路由级 effort 提示（统一档位）：Buddy 池直接注入 reasoning_effort；
    /// Trae 池由 routes 层转 wire 档位下发（efforts::trae_request_wire）
    pub effort_hint: Option<String>,
    /// Max Mode 入口标志（issue #31 T4.2）：请求模型带 `-max` 入口后缀且基名可由
    /// Trae 服务时置位（整名命中列表的真模型不置位，见 trae_final 计算段守卫）；
    /// 实际注入由 routes 层结合 efforts::TRAE_MAX_MODE_REF 门控，仅 Trae 池为 true
    pub max_mode_hint: bool,
    /// 跨池回退来源：Some(首选池) 表示发生了回退（warn 日志已在 resolve_target
    /// 内部落 app_log；本字段供调度测试断言与 Phase 2 资源页展示预留）
    #[allow(dead_code)]
    pub fallback_from: Option<TargetPool>,
    /// F-81：执行期跨池回退链——调度时点按**当前有效节点链**顺序收集的其余
    /// 健康池（不含本池，本池耗尽时按序移交执行）；旧 fallback 关闭或前缀锁定
    /// 时恒空。显式链/per_model 严格按链，不补尾；auto 展开才带出其余池
    pub fallback_chain: Vec<PoolCandidate>,
    /// 降级改写生效标注（issue #239 可观测）：Some("bg"|"longctx") 表示本请求
    /// 的 Buddy 候选经后台任务降级/长上下文降档改写且胜出池为 Buddy 源
    /// （Buddy/BuddyAi——双收录模型可落国际池）——客户端请求模型 ≠ 实际服务
    /// 模型的场景据此可辨（app_log 同步落 served 明细行）。
    /// None = 未降级（含模型锁生效 / 候选改写后与原模型相同 / 非 Buddy 源胜出）
    /// 当前消费面 = 调度测试断言（t239）+ app_log served 明细行；Phase 2 预留
    /// 请求日志/用量看板展示（比照 fallback_from 口径）
    #[allow(dead_code)]
    pub degraded: Option<&'static str>,
}

/// F-81：跨池回退链单项（轻量，仅执行期跨池所需字段；模型名按池归一化完毕）
#[derive(Debug, Clone)]
pub struct PoolCandidate {
    pub pool: TargetPool,
    pub model: String,
    pub effort_hint: Option<String>,
}

/// 回退原因（供 warn 日志）
#[derive(Debug, Clone, Copy, PartialEq)]
enum FallbackReason {
    NoHealthyAccount,
    /// 池内账号账号级状态健康，但被积分维度过滤整池排除（issue #237 归因细化）：
    /// 零积分 / 积分过期 / 低于「账号保持剩余积分」阈值（含预估余额暂停）。
    /// 与 NoHealthyAccount 区分：用户动作是调低保留阈值或补积分，而非查冷却/禁用
    CreditReserve,
    ModelCooldown,
    /// 池内账号全部处于**软冷却**（上游限流等短冷却），非「池空/无健康账号」。
    /// 与 NoHealthyAccount 区分：前者应回 429 + 退避秒数（可立即重试），
    /// 后者回 503（配置/凭据问题，重试无意义）。
    PoolCooling,
}

impl FallbackReason {
    fn as_str(self) -> &'static str {
        match self {
            FallbackReason::NoHealthyAccount => "no_healthy_account",
            FallbackReason::CreditReserve => "credit_reserve",
            FallbackReason::ModelCooldown => "model_cooldown",
            FallbackReason::PoolCooling => "pool_cooling",
        }
    }
}

/// 单请求资源源集合：该模型可用的资源池（③ 统一目录查表结果）
struct ModelSources {
    /// Buddy 源：四段管线归一化命中（Some(最终模型, effort 提示)）；含 Intl 静态
    /// 目录折入（buddy_intl_only 区分来源域）
    buddy: Option<(String, Option<String>)>,
    /// Intl 专属标记（审查修复）：buddy 源来自 Intl 静态目录而非 CN 目录——
    /// Buddy(CN) 池不服务该模型（available 门控），仅 buddy-ai 池可取号
    buddy_intl_only: bool,
    /// 双目录标记（审查修复第二轮）：该模型 CN 与 Intl 目录均收录——buddy-ai 池
    /// 可服务（否则 CN 专属模型会被智能调度静默切到国际上游，跨区计费/合规歧义）
    buddy_in_both: bool,
    /// Trae 源：api_models 命中；或模型不属于任何目录（透传语义，单源 Trae）
    trae: bool,
    /// Trae 侧最终模型 + effort 提示 + Max Mode 入口标志（issue #31 T3.1/T4.2：
    /// Trae-only 模型带路由后缀时剥离为基名，effort 提示随池携带、由 routes 层转
    /// wire 下发；带 `-max` 入口后缀时剥离为基名并置 max 标志、由 routes 层结合
    /// efforts::TRAE_MAX_MODE_REF 门控注入 is_max_mode:true；透传语义为原名）
    trae_final: (String, Option<String>, bool),
    /// Qoder 源（p3-3）：Qoder 目录命中（Some(目录归一化 id)）；
    /// upstreamKey/efforts 等请求素材由执行路径经 qoder_upstream::resolve 再查
    qoder: Option<String>,
    /// CodeArts 源：CodeArts 目录命中（Some(目录归一化 model_id)）；
    /// upstreamKey 等请求素材由执行路径经 codearts_catalog::resolve 再查
    codearts: Option<String>,
    /// custom 上游组（P1::find_enabled_all 结果，空 = 无 custom 源；v3 第四源：
    /// 与 buddy/trae/qoder 并列参与源集合判定与 fallback 管线，组内选路/熔断
    /// 由 custom_lb 在执行路径自理，pool_health 仅判「任一上游未熔断」）
    custom: Vec<super::custom_models::CustomModel>,
}

impl ModelSources {
    /// 可用源计数（感知开关状态）：智能调度重排与回退闸门用
    ///（BM-3：原 is_dual 家族计数已由本方法取代——Buddy/BuddyAi 独立失败域各自计数）
    fn available_count(
        &self,
        trae_enabled: bool,
        wb_enabled: bool,
        qoder_enabled: bool,
        buddy_ai_enabled: bool,
        codearts_enabled: bool,
    ) -> usize {
        let mut n = 0;
        if self.trae && trae_enabled {
            n += 1;
        }
        if self.buddy.is_some() && wb_enabled && !self.buddy_intl_only {
            n += 1;
        }
        // buddy-ai 与 buddy 平级计数（同一 wb 目录源、独立池/开关）；仅 Intl 专属
        // 或双目录模型计入（CN 专属模型不进国际池，见 available 门控）
        if self.buddy.is_some() && buddy_ai_enabled && (self.buddy_intl_only || self.buddy_in_both) {
            n += 1;
        }
        if self.qoder.is_some() && qoder_enabled {
            n += 1;
        }
        if self.codearts.is_some() && codearts_enabled {
            n += 1;
        }
        // custom 上游组（v3 第四源）：组非空即独立失败域计数（组内熔断细节由
        // pool_health 判定，此处只算源存在性）
        if !self.custom.is_empty() {
            n += 1;
        }
        n
    }

    /// 源存在性（忽略开关状态）：unavailable 归因细分用——
    /// has_source 但 !available = 上游开关未启用（switch_off）；
    /// !has_source = 该池无此模型源（no_source）
    fn has_source(&self, pool: TargetPool) -> bool {
        match pool {
            TargetPool::Trae => self.trae,
            TargetPool::Buddy => self.buddy.is_some() && !self.buddy_intl_only,
            TargetPool::BuddyAi => {
                self.buddy.is_some() && (self.buddy_intl_only || self.buddy_in_both)
            }
            TargetPool::Qoder => self.qoder.is_some(),
            TargetPool::CodeArts => self.codearts.is_some(),
            TargetPool::Custom => !self.custom.is_empty(),
        }
    }

    /// 源是否可用（trae/buddy/qoder/custom 各感知自己的池状态；custom = 组非空）
    fn available(
        &self,
        pool: TargetPool,
        trae_enabled: bool,
        wb_enabled: bool,
        qoder_enabled: bool,
        buddy_ai_enabled: bool,
        codearts_enabled: bool,
    ) -> bool {
        match pool {
            TargetPool::Trae => self.trae && trae_enabled,
            // Intl 专属模型源不得路由 Buddy(CN) 池（审查修复：CN 上游无该模型 id）
            TargetPool::Buddy => self.buddy.is_some() && wb_enabled && !self.buddy_intl_only,
            // 审查修复（第二轮）：国际池仅服务 Intl 专属 / 双目录模型——原门控只看
            // 开关，CN 专属模型在开启国际档后也会被智能调度（到期/倍率更优时）切到
            // 国际上游，与「国际档显式开启、避免模型被静默路由到国际池」的定调冲突
            TargetPool::BuddyAi => {
                self.buddy.is_some()
                    && buddy_ai_enabled
                    && (self.buddy_intl_only || self.buddy_in_both)
            }
            TargetPool::Qoder => self.qoder.is_some() && qoder_enabled,
            TargetPool::CodeArts => self.codearts.is_some() && codearts_enabled,
            // v3：custom 为真源判定（原恒 false 仅为匹配穷尽）——组非空即可候选，
            // 全熔断由 pool_health 拦截走 fallback
            TargetPool::Custom => !self.custom.is_empty(),
        }
    }
}

/// 跨池回退 warn 日志（§4.5）：`dispatch fallback: model=… preferred=… actual=… reason=…`
/// 回退日志节流窗口（秒）：同一 model+reason 组合在该窗口内只落一条 app.log。
///
/// 上游 504/5xx 期间每个请求都会触发跨池回退（`resolve_target` 在热路径），
/// 逐请求写盘会造成同步文件 IO 抖动并让日志被同一行刷爆（审查发现）。
const FALLBACK_LOG_THROTTLE_SECS: i64 = 60;

fn log_fallback(state: &ApiSharedState, model: &str, preferred: TargetPool, actual: TargetPool, reason: FallbackReason) {
    // 节流键：model + reason（preferred/actual 由二者组合派生，不必进键）
    let key = format!("{}|{}", model, reason.as_str());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    {
        let mut m = state
            .fallback_log_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 惰性清理：条目数无界增长时（大量不同模型）丢弃过期项
        if m.len() > 256 {
            m.retain(|_, v| now - *v < FALLBACK_LOG_THROTTLE_SECS);
        }
        if let Some(last) = m.get(&key) {
            if now - *last < FALLBACK_LOG_THROTTLE_SECS {
                return;
            }
        }
        m.insert(key, now);
    }
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!(
            // pool= 上下文（issue #90 F-80）：跨池回退排查需明确首选/落点池标签
            "dispatch fallback: pool={}->{} model={} preferred={} actual={} reason={}",
            preferred.as_str(),
            actual.as_str(),
            model,
            preferred.as_str(),
            actual.as_str(),
            reason.as_str(),
        ),
    );
}

/// Key 绑定池候选序（issue #25/#90 绑定语义：绑定池优先 + 池内同构兜底位）。
/// 主循环选池与粘性命中建链（审查 A-3）共用，防两处字面量漂移。
/// b 经 parse_bind_pool 归一化，仅可能为 "trae"/"buddy"/"buddy-ai"/"qoder"/"codearts"/"custom"
fn bind_pool_order(b: &str) -> Vec<TargetPool> {
    if b == "trae" {
        vec![TargetPool::Trae, TargetPool::Buddy]
    } else if b == "custom" {
        // v3 决策 C：绑定 custom = custom 优先 + 不可用按序回退（「偏好非硬限制」）；
        // 其余池由尾部补全循环按默认序追加
        vec![TargetPool::Custom]
    } else if b == "qoder" {
        // Qoder 绑定（审查修复：原先落 else 被当 Buddy 处理，「Key 绑定池 >
        // 全局策略」对 Qoder 断链——多源模型先打 Buddy，仅回退才到 Qoder）
        vec![TargetPool::Qoder, TargetPool::Buddy, TargetPool::Trae]
    } else if b == "buddy-ai" {
        // buddy-ai 绑定：国际档优先，国内 Buddy 兜底（同源回退不跨账号体系）
        vec![TargetPool::BuddyAi, TargetPool::Buddy, TargetPool::Trae]
    } else if b == "codearts" {
        // CodeArts 绑定：CodeArts 优先，Buddy/Trae 兜底
        vec![TargetPool::CodeArts, TargetPool::Buddy, TargetPool::Trae]
    } else {
        vec![TargetPool::Buddy, TargetPool::Trae]
    }
}

// ==================== v4 nodes 节点链（§4.2 节点化改造） ====================

/// 节点链元素：具体池节点或 `auto` 兜底节点
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainNode {
    Pool(TargetPool),
    Auto,
}

/// `auto` 节点字符串判定（trim + 大小写宽容，与池名解析同口径）
fn is_auto_node(s: &str) -> bool {
    s.trim().eq_ignore_ascii_case("auto")
}

/// 节点字符串列表 → 节点链（保序；非法值剔除；auto 识别）
fn parse_chain(list: &[String]) -> Vec<ChainNode> {
    list.iter()
        .filter_map(|s| {
            if is_auto_node(s) {
                Some(ChainNode::Auto)
            } else {
                TargetPool::parse(s).map(ChainNode::Pool)
            }
        })
        .collect()
}

/// 本请求生效的节点链（v4 nodes 语义 + 存量 dispatch_policy 映射）：
/// - per_model 命中：模型级链**原样**使用（严格按链，不 smart 重排、不补尾，issue #239）
/// - policy.nodes 显式：原样使用（空链/全非法 ≡ `[auto]`）
/// - 旧配置（无 nodes）：strategy=smart → `[auto]`（priority 仅作 auto 内并列回退序）；
///   strategy=priority → priority 数组即链
/// - fallback=false（存量关闭回退）→ 仅首节点（其余节点不参与选池与移交）
pub(crate) fn effective_chain_nodes(policy: &DispatchPolicy, canonical: &str) -> Vec<ChainNode> {
    let mut nodes: Vec<ChainNode> = if let Some(list) = policy.per_model.get(canonical) {
        parse_chain(list)
    } else if let Some(list) = &policy.nodes {
        parse_chain(list)
    } else if policy.strategy == DispatchStrategy::Priority {
        parse_chain(&policy.priority)
    } else {
        // 旧 smart：链 = [auto]（下方空链补全统一处理）
        Vec::new()
    };
    if nodes.is_empty() {
        nodes.push(ChainNode::Auto); // 空链（含旧 smart 映射）≡ [auto]
    }
    if !policy.fallback {
        nodes.truncate(1); // 旧语义：fallback=false 仅首节点
    }
    nodes
}

/// 节点链与 auto 兜底序合并（纯函数）：显式池节点按链序保位（重复首现保留）；
/// 每个 auto 在原位按序消费兜底序中尚未出现的池。去重规则 = 同一池在展开序中
/// 至多出现一次：显式节点占位优先，auto 只补链上未出现的池；多个 auto 时后位
/// auto 只补前位 auto 未覆盖的池。
fn merge_chain_order(nodes: &[ChainNode], rest: &[TargetPool]) -> Vec<TargetPool> {
    let mut out: Vec<TargetPool> = Vec::with_capacity(POOL_FIXED_ORDER.len());
    let explicit: HashSet<TargetPool> = nodes
        .iter()
        .filter_map(|n| match n {
            ChainNode::Pool(p) => Some(*p),
            ChainNode::Auto => None,
        })
        .collect();
    let mut rest = rest.iter().copied();
    for n in nodes {
        match n {
            ChainNode::Pool(p) => {
                if !out.contains(p) {
                    out.push(*p);
                }
            }
            ChainNode::Auto => {
                for p in rest.by_ref() {
                    // 显式节点无论在 auto 前/后都保位，不能被 auto 提前消费
                    if !out.contains(&p) && !explicit.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

/// 节点链展开为池候选序：auto 兜底基序 = priority（存量并列回退序）+
/// POOL_FIXED_ORDER 补齐其余池，链上出现的显式节点从基序剔除后按
/// smart_pool_order 排序。除本处 auto 展开外不再无条件补尾（issue #239）。
fn expand_chain_order(
    state: &Arc<ApiSharedState>,
    policy: &DispatchPolicy,
    nodes: &[ChainNode],
    canonical: &str,
    catalog: &[super::wb_catalog::WbModel],
    sources: &ModelSources,
) -> Vec<TargetPool> {
    let mut base: Vec<TargetPool> = policy
        .priority
        .iter()
        .filter_map(|s| TargetPool::parse(s))
        .collect();
    for p in POOL_FIXED_ORDER {
        if !base.contains(&p) {
            base.push(p);
        }
    }
    base.retain(|p| {
        !nodes
            .iter()
            .any(|n| matches!(n, ChainNode::Pool(q) if q == p))
    });
    let rest = smart_pool_order(state, &base, canonical, catalog, sources);
    merge_chain_order(nodes, &rest)
}

/// 目录展示用候选序：显式链/per_model 与 dispatch 同序；auto 的并列位按
/// priority + POOL_FIXED_ORDER 展开。目录层没有池积分/到期快照，不能复算 smart，
/// 实际选池仍以 resolve_target 为准。
pub(crate) fn catalog_chain_order(policy: &DispatchPolicy, canonical: &str) -> Vec<TargetPool> {
    let nodes = effective_chain_nodes(policy, canonical);
    let mut base: Vec<TargetPool> = policy
        .priority
        .iter()
        .filter_map(|s| TargetPool::parse(s))
        .collect();
    for pool in POOL_FIXED_ORDER {
        if !base.contains(&pool) {
            base.push(pool);
        }
    }
    merge_chain_order(&nodes, &base)
}

/// 统一调度分流点（§4.1 ②~⑥）：替代原 `resolve_wb_target` 单向判定。
///
/// - `key_id`：命中 Key 条目 id（None = 匿名/未启用鉴权）；用于 Key 级资源池
///   绑定（issue #25）。选池优先级：**Key 绑定池 > 会话池粘性 > 全局策略**
///   （per_model > priority，smart 重排）。
/// - 返回 `Ok(Resolved)`：按 pool 分发到对应执行路径（Buddy → wb_route，Trae → solo）；
/// - 返回 `Err(DispatchError)`：错误矩阵处置，由端点按协议格式化响应。
///
/// 默认策略（无绑定 Key）下路由行为与改造前一致（§9.1 零行为差异）。
pub fn resolve_target(
    state: &Arc<ApiSharedState>,
    model: &str,
    body: &Value,
    key_id: Option<&str>,
    model_lock: bool,
) -> Result<Resolved, DispatchError> {
    // issue #239 模型锁：请求级逃生口——header `X-Aiwork-Model-Lock: 1`（路由层
    // 解析后传入）或 body 字段 `aiwork_model_lock: true`（本函数读端点原始请求
    // 体 peek：chat/messages/responses 直设即生效；completions 端点传的是
    // prompt→messages 投影体，该字段不存在只能走 header；客户端中间层若会剥
    // 未知字段，header 是最稳妥口径）。锁定后跳过后台任务降级与长上下文降档，
    // 指定模型刚性透传，magpie 等中间路由可按需加锁
    let model_lock = model_lock
        || body
            .get("aiwork_model_lock")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    // 端点层 model 仅过滤非空未 trim：入口统一去空白（strip_route_suffix 后缀
    // 匹配 / canonical 比对 / Custom 条目查找均依赖干净形态，错误信息同步受益）
    let model = model.trim();
    // issue #90 修复③a：池前缀模型 id（`trae/xxx` / `buddy/xxx` / `qoder/xxx`）
    // 显式锁定服务池——单池候选、跳过粘性/per_model/smart 重排，不可用即显式
    // 报错不跨池回退（用户点名的就是这一池；前缀语义 > Key 绑定与全局策略）
    let (forced_pool, model) = match split_pool_prefix(model) {
        Some((pool, bare)) => (Some(pool), bare),
        None => (None, model),
    };
    // v3（P4）：⓪ custom 短路已移除——custom 为独立源，与前缀锁定解耦：
    // 源集合照常收集（下方 sources.custom 填充），前缀锁定只影响候选序
    //（custom/xxx = 单池候选直达；同名多源默认按统一调度规则、custom 尾部兜底）。
    // 纯 custom 模型（无同名 trae/buddy/qoder 源）为唯一源，天然直达不受序影响

    // buddy-ai 国际档开关（阶段 2）：显式开启制，默认关（前移读取：Intl 专属
    // id 折入与双收录判定均以本开关为前提；Intl 直连判定（⓪）同样要先于 resolve）
    let buddy_ai_enabled = state
        .buddy_ai_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    // ② 模型名归一化（四段管线）+ Buddy 源判定：管线命中目录 → Buddy 源存在
    let cfg = wb_model_route::load_config(&state.data_dir);
    let catalog = super::wb_catalog::load(&state.data_dir);
    // Intl 目录动态化（2026-10-15）：动态抓取结果优先（kv buddy_ai_model_catalog），
    // 缺失回落内置静态表——/v3/config 实抓成功后倍率/上下文即随动态目录生效
    // 先于 resolve 加载：Intl 直连判定（⓪）需要它——否则 gpt-*/gemini-* 真实模型
    // 会被内置系列通配改写成 CN 目录模型（详见 resolve_with_intl 注释）
    let intl_catalog = super::wb_catalog::buddy_ai_load(&state.data_dir);
    let r = wb_model_route::resolve_with_intl(
        &cfg,
        &catalog,
        if buddy_ai_enabled { Some(&intl_catalog) } else { None },
        model,
    );
    // T7 P2 / P1-2 可观测性（纯计算，零 IO）：仅暂存 series 改写摘要，待最终选池
    // 确认落入 TargetPool::Buddy 且未被降级/拒绝覆盖后再落日志
    let series_rewrite = wb_model_route::format_series_rewrite(model, &r);
    // Intl 目录并查（§4.4 Global 专属模型可路由）——deepseek-v4.1-flash / gpt-* 等
    // Intl 专属 id 不在 CN 目录，命中折入 buddy 源（final_model/effort/冷却链路复用），
    // buddy_intl_only 标记随源携带：Buddy(CN) 池不得服务 Intl 专属模型（available 门控）。
    //
    // 审查修复（第二轮）：折入**仅在国际档开启时生效**——无条件折入会让国际档默认
    // 关闭时「Intl 专属 id 且不在 Trae 列表」的模型四源全不可用 → 503 NoHealthy(Trae)，
    // 而改动前是 Trae 透传语义（上游如实报错），且 503 文案指向「Trae 池无健康账号」
    // 误导排障。关闭态即保持既有透传语义，零行为变化
    let cn_hit = super::wb_catalog::find(&catalog, &r.model).is_some();
    let intl_entry = super::wb_catalog::find(&intl_catalog, &r.model)
        .or_else(|| super::wb_catalog::find(&intl_catalog, model));
    // 审查修复（第2项）：CN+Intl 双收录判定——CN 目录命中且 Intl 目录同收录，
    // 国际档开启时 buddy-ai 池可服务（available 门控放行依据）
    let buddy_in_both = cn_hit && intl_entry.is_some();
    let intl_hit = if !cn_hit && buddy_ai_enabled {
        intl_entry.map(|m| (m.id.clone(), None))
    } else {
        None
    };
    let buddy_intl_only = intl_hit.is_some();
    // T5.6③ 后台任务降级（显式开启才生效）：标题/摘要类短请求 → 目录最低倍率模型
    // issue #26 白名单感知：降级候选 ∩ 白名单为空则跳过降级（原模型已过端点准入）
    // Intl 专属请求跳过降级：降级候选出自 CN 目录，替换后的模型 id 发往
    // buddy-ai 池上游不存在（审查修复）
    // issue #239 可观测性重构：降级计算从 buddy_hit 的 map 闭包提升至此——
    // 改写结果（buddy_final_model/downgrade_reason）供 Resolved.degraded 标注与
    // served 明细 app_log 使用；白名单加载仍以 cn_hit 为前提（非 CN 模型零开销）
    let (buddy_final_model, mut downgrade_reason) = if cn_hit {
        let whitelist = super::unified_catalog::load_whitelist(&state.data_dir);
        let in_wl = |m: &str| super::unified_catalog::whitelist_allows(&whitelist, m);
        // 审查 #19：双收录模型可能落 buddy-ai 池（Intl 上游）——降级候选出自
        // CN 目录，若候选 id 不在 Intl 目录，降级后发往 buddy-ai 池上游不存在。
        // buddy_in_both 时候选取 CN∩Intl 交集；单收录保持 CN 目录候选不变。
        // Intl 收录过滤以国际档开启为前提（对齐 Intl 折入门控口径）：国际档
        // 关闭时 buddy-ai 池不可用、请求必落 Buddy CN 池，CN 专属低价候选
        // （如 hy4-preview 0.00，Intl 目录未收录）不得被排除（t38/t38a 回归锁定）
        let in_wl_intl = |m: &str| {
            in_wl(m)
                && (!buddy_ai_enabled
                    || !buddy_in_both
                    || super::wb_catalog::find(&intl_catalog, m).is_some())
        };
        if !buddy_intl_only
            && !model_lock
            && state
                .wb_bg_downgrade
                .load(std::sync::atomic::Ordering::Relaxed)
            && wb_model_route::is_background_task(body)
        {
            (
                wb_model_route::cheapest_catalog_model_filtered(&catalog, &in_wl_intl)
                    .unwrap_or_else(|| r.model.clone()),
                "bg",
            )
        } else if !buddy_intl_only
            && !model_lock
            && state
                .wb_longctx_downgrade
                .load(std::sync::atomic::Ordering::Relaxed)
            // F-76④ 长上下文降档：输入粗估超阈值（默认 100k token）→ flash 档模型
            && wb_model_route::estimate_input_tokens(body)
                >= wb_model_route::LONGCTX_TOKEN_THRESHOLD
        {
            (
                wb_model_route::flash_catalog_model_filtered(&catalog, &in_wl_intl)
                    .unwrap_or_else(|| r.model.clone()),
                "longctx",
            )
        } else {
            (r.model.clone(), "")
        }
    } else {
        (r.model.clone(), "")
    };
    // issue #239：候选改写失败回落原模型（如白名单交集为空）时降级未实际发生，
    // reason 归一化为空——degraded 只标注真实改写
    if buddy_final_model == r.model {
        downgrade_reason = "";
    }
    // issue #184 修复（可观测性）：降级改写模型名必须落 app_log——
    // 此前改写零日志，用户请求 A 实际服务 B 完全无感知，无从排查。
    // 此处为选池前的候选改写（改写候选未必最终中选），日志注明
    // 「实际生效以选池结果为准」，避免被读作已降级生效
    // 审查修复：候选改回请求原名（候选 == model）时无实际改写发生，不落日志
    if !downgrade_reason.is_empty() && buddy_final_model != r.model && buddy_final_model != model {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!(
                "dispatch downgrade (候选改写，实际生效以选池结果为准): requested={} routed={} -> cn_candidate={} reason={}",
                model, r.model, buddy_final_model, downgrade_reason
            ),
        );
    }
    let buddy_hit = super::wb_catalog::find(&catalog, &r.model)
            .map(|_| (buddy_final_model.clone(), r.effort_hint.clone()))
            .or(intl_hit);

    // ③ Trae 源判定：canonical_id 命中 Trae 模型列表；未命中任何目录时保持
    // 透传语义（单源 Trae，与现状一致）。
    // issue #31 T3.1 后缀剥离跨池：Trae-only 模型带路由后缀（如 "glm-5.3-thinking"，
    // 基名仅在 Trae 源）时，Buddy 管线 ④ 段因基名不在 Buddy 目录直落 direct，
    // 全名带后缀透传 Trae 上游会报模型不存在 → 剥离后缀以基名作为 Trae 侧模型，
    // effort 提示随池携带。基名未命中 Trae 模型列表时保持原名透传（未知模型零行为差异）
    // issue #31 T4.2 Max Mode 入口：`-max` 后缀同链路剥离（内置后缀最低优先），
    // 剥离成功置 max 入口标志随池携带；整名以 -max/-thinking 结尾的真模型
    // （如 qwen3.8-max）整名在列表时优先透传、不误剥（t47 固化；未请求 = 不注入，
    // 保持零行为差异）。整名真模型开 Max 的逃生口：① 双后缀 "qwen3.8-max-max"
    // （整名不在列表 → 剥外层 -max → 基名命中列表，正常注入）；② OpenAI 协议
    // 请求直传 is_max_mode 字段（payload 层透传+增补不删未知字段，可存活到上游）；
    // Anthropic 协议经 anthropic_to_openai 重建请求对象会丢弃直传字段，不可用
    // Trae 模型列表一次加载（config_cache 缓存），③ 段剥离守卫与 trae_hit 判定共用
    let trae_list = models_sync::load_models(&state.data_dir);
    let in_trae = |n: &str| trae_list.iter().any(|m| canonical_id(&m.id) == canonical_id(n));
    // ③⁻ Qoder 源判定（p3-3）前移：③ 段后缀剥离需先知道 Qoder 是否命中，防
    // 「Qoder 目录收录形如 xxx-max 的模型、基名恰在 Trae 列表」时被 -max 剥离
    // 劫持到 Trae 池（审查 m1）。resolve 先 CN 区后 Global 区——v1 恒以 CN 网关
    // 执行，区域分流见 qoder_route 注释。final model 取目录归一化 id。
    // v1 不做路由后缀剥离（-thinking/-max 是 WB/Trae 侧机制），请求素材由执行路径按条目再查
    let qoder_hit = qoder_upstream::resolve(model, qoder_upstream::QoderRegion::Cn)
        .and_then(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string));
    // ③⁻ CodeArts 源判定：目录 canonical 命中（upstream_key/model_id 由执行路径
    // 再查 codearts_catalog::resolve；此处只做源存在性与归一化 id 判定）
    let codearts_hit = crate::tasks::codearts_catalog::resolve(model).map(|(_, id)| id);
    let trae_final = if buddy_hit.is_none() {
        if in_trae(model) {
            // 整名命中：真模型名透传，不做任何后缀剥离
            (model.to_string(), None, false)
        } else if qoder_hit.is_some() || codearts_hit.is_some() {
            // Qoder / CodeArts 目录命中且整名未命中 Trae 列表：跳过后缀剥离，整名保留
            // （剥离只服务 WB/Trae 侧机制，此处剥离会把其专属模型改写为
            // 基名误路由 Trae）
            (model.to_string(), None, false)
        } else if let Some((base, hint)) = wb_model_route::strip_route_suffix(model, &cfg)
            .filter(|(base, _)| in_trae(base))
        {
            (base, hint, false)
        } else if let Some(base) =
            wb_model_route::strip_max_suffix(model).filter(|base| in_trae(base))
        {
            // 可观测性：基名在 Trae 列表但不在 Max Mode 支持表（efforts::
            // TRAE_MAX_MODE_REF）→ 注入层将静默跳过 is_max_mode，落日志避免
            // 「请求带 -max 却无 1M 行为」无从排查（零行为变更）
            if !super::efforts::trae_max_mode_supported(&canonical_id(&base)) {
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!(
                        "dispatch max-mode unsupported: model={} base={} (-max suffix stripped, is_max_mode not injected)",
                        model,
                        base,
                    ),
                );
            }
            (base, None, true)
        } else {
            (model.to_string(), None, false)
        }
    } else {
        (model.to_string(), None, false)
    };
    let canonical = canonical_id(&trae_final.0);
    // issue #145 渠道内单模型开关：L1 meta.enabled=false 的模型不再作为 Trae 源
    // 参与调度（目录保留条目，管理端可重新启用）。其余源判定不受影响——多源模型
    // 仍可由 Buddy/Qoder/custom 服务；唯一源被禁则选池循环耗尽 → NoHealthy
    //（免费账号请求付费受限模型的场景由该开关根治，配合 PaidRestricted 不误冷却）
    let trae_model_disabled = super::unified_catalog::load_meta(&state.data_dir)
        .get(&canonical)
        .and_then(|l| l.enabled)
        .map_or(false, |e| !e);
    // custom 上游组（v3 第四源）：先于 Trae 透传判定收集（透传收窄需感知组是否非空；
    // P1 find_enabled_all，与 buddy/qoder 判定并列全量收集后按序筛选同构；命中信息由
    // 执行路径重新按 data_dir 读取一致性由 config_cache 5s TTL 保证，此处仅做源存在性
    // 与健康判定）
    let custom_group = super::custom_models::find_enabled_all(&state.data_dir, model);
    // Trae 透传语义收窄：Qoder/CodeArts 目录命中的模型不再默认透传 Trae（透传会让
    // Trae 上游报「模型不存在」；显式在 Trae 列表中的仍按双源处理）。
    // 纯 custom 模型同理：custom 组非空 = 该模型已有 custom 上游，不再默认透传
    // Trae——透传按候选序优先截胡会让纯 custom 场景主链路误发 Trae 上游
    let trae_hit = !trae_model_disabled
        && ((buddy_hit.is_none()
            && qoder_hit.is_none()
            && codearts_hit.is_none()
            && custom_group.is_empty())
            || trae_list.iter().any(|m| canonical_id(&m.id) == canonical));
    let sources = ModelSources {
        buddy: buddy_hit,
        buddy_intl_only,
        buddy_in_both,
        trae: trae_hit,
        trae_final,
        qoder: qoder_hit,
        codearts: codearts_hit,
        // v3 第四源：custom 上游组
        custom: custom_group,
    };

    let wb_enabled = state.wb_enabled.load(std::sync::atomic::Ordering::Relaxed);
    let qoder_enabled = state
        .qoder_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let trae_enabled = state
        .trae_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let codearts_enabled = state
        .codearts_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    // buddy_ai_enabled 已在 ② 段读取（Intl 折入前置），此处不再重复读

    // 仅 Buddy 源模型 + wb_enabled=false → 显式报错（§4.3：保持现有
    // wb_upstream_disabled 语义；"关闭"与"不可用"是两个概念）。
    // 三源扩展（p3-3 审查修复）：Qoder 源可用时 Buddy 关闭不构成"无源可用"，
    // 不早退、交由下方选池路由 Qoder（与下方镜像判定的 buddy.is_none() 守卫对称）；
    // 阶段 2：buddy-ai 国际档开启且该模型可走国际池时同样不早退。
    // 审查修复（第二轮）：原条件只看 `!buddy_ai_enabled`（开关），致「wb 关 + intl 开 +
    // CN 专属模型」不再 400 而被国际池接管——用户显式关闭 WB 上游的语义失效，且错误码
    // 由 400 变 503。改按「国际池是否真能服务该模型」判定（与 available 门控同口径）
    if sources.buddy.is_some()
        && !sources.trae
        && !wb_enabled
        && !sources.available(
            TargetPool::BuddyAi,
            trae_enabled,
            wb_enabled,
            qoder_enabled,
            buddy_ai_enabled,
            codearts_enabled,
        )
        && !(sources.qoder.is_some() && qoder_enabled)
        && !(sources.codearts.is_some() && codearts_enabled)
        && sources.custom.is_empty()
    {
        return Err(DispatchError::WbDisabled);
    }
    // 仅 Qoder 源模型 + qoder_enabled=false → 同语义镜像
    if sources.qoder.is_some()
        && !sources.trae
        && sources.buddy.is_none()
        && !qoder_enabled
        && sources.codearts.is_none()
        && sources.custom.is_empty()
    {
        return Err(DispatchError::QoderDisabled);
    }
    // 仅 CodeArts 源模型 + codearts_enabled=false → 同语义镜像
    if sources.codearts.is_some()
        && !sources.trae
        && sources.buddy.is_none()
        && sources.qoder.is_none()
        && !codearts_enabled
        && sources.custom.is_empty()
    {
        return Err(DispatchError::CodeArtsDisabled);
    }
    // 仅 Trae 源模型 + trae_enabled=false → 同族镜像（Trae 开关默认开，
    // 关闭属用户显式动作，与"池耗尽 503"区分开）
    if sources.trae
        && sources.buddy.is_none()
        && sources.qoder.is_none()
        && sources.codearts.is_none()
        && !trae_enabled
        && sources.custom.is_empty()
    {
        return Err(DispatchError::TraeDisabled);
    }

    // ③⁻ Key 级资源池绑定（issue #25）：解析命中 Key 的约束快照。
    // 绑定是「池偏好」而非模型过滤——绑定池无该模型源时仍路由到唯一可用池（D2）；
    // 未绑定（""/非法值/无 Key）跟随全局调度，行为与改造前一致
    let key_rk = key_id.and_then(|id| super::api_keys::constraints_for(&state.data_dir, id));
    let bind = key_rk.as_ref().and_then(|rk| rk.bind_pool());
    // bind_pool_strict（只调度所选池）：候选序仅绑定池（见下方 ④），跨池回退链
    // 同步禁止——strict 是用户显式配置的硬限制，fallback 开关不得越过它
    let bind_strict = key_rk.as_ref().is_some_and(|rk| rk.bind_pool_strict && rk.bind_pool().is_some());
    // 绑定 Key 的白名单健康预检（仅绑定池生效）：绑定池内若仅剩白名单外账号，
    // 选池阶段即判不健康走全局 fallback，而非取号阶段才失败。
    // issue #30 混合白名单：未绑定但带池前缀的 Key 同样预检感知（按前缀作用域
    // 分池，零条目池 = 排除 → 预检不健康走 fallback）；旧未绑定 Key 维持现状——
    // 预检不感知白名单，F-35 约束由执行路径取号时自理
    let key_allowed_for = |pool: TargetPool| -> Option<HashSet<String>> {
        let rk = key_rk.as_ref()?;
        if bind.is_none() && !rk.is_mixed_whitelist() {
            return None;
        }
        rk.pool_constraints(pool.as_str()).and_then(|c| c.allowed)
    };

    // 调度策略（A-3 前移）：粘性命中建链与主循环候选序共用一次读盘（缓存命中），
    // 避免粘性命中路径重复加载
    let policy = load_policy(&state.data_dir);

    // ④ 候选序（v4 nodes 链，前移到粘性之前——粘性池必须属于当前有效链）：
    // - 前缀锁定：单池候选（不追加其他池，无跨池回退）
    // - Key 绑定：绑定序 + POOL_FIXED_ORDER 尾补（issue #25 绑定语义保持不变）；
    //   bind_pool_strict（只调度所选池）时跳过尾补——候选序仅含绑定池，绑定池
    //   不可用即走 NoHealthy 显式报错（归因指向绑定池），不跨池回退
    // - 其余：节点链展开——显式节点按链序保位；auto 原位对链上未出现的其余池
    //   按 smart 序兜底；显式空链 ≡ [auto]，缺省走存量映射。除 auto 展开外不再按
    //   POOL_FIXED_ORDER 无条件补尾（issue #239：per_model/显式链严格按链）
    // 优先级拍板（审查 G，仅注释不改行为）：请求级显式点名池（模型名池前缀
    // trae/xxx 等解析出的 forced_pool）允许越过 Key 的 bind_pool_strict 绑定——
    // strict 约束的是「Key 绑定池」对全局调度/回退链的收紧，而 forced_pool 是
    // 调用方本请求的显式点名，语义上优先于 Key 级静态配置
    let order: Vec<TargetPool> = if let Some(p) = forced_pool {
        vec![p]
    } else if let Some(b) = bind {
        let mut o = bind_pool_order(b);
        if bind_strict {
            // 只调度所选池：绑定序首位的同构兜底位（如 trae→buddy）也属跨池回退，
            // 截断到绑定池本体——候选序仅含绑定池，绑定池不可用即显式报错
            o.truncate(1);
        } else {
            for p in POOL_FIXED_ORDER {
                if !o.contains(&p) {
                    o.push(p);
                }
            }
        }
        o
    } else {
        expand_chain_order(
            state,
            &policy,
            &effective_chain_nodes(&policy, &canonical),
            &canonical,
            &catalog,
            &sources,
        )
    };

    // P1-2 / P2-3 统一落日志收口：仅在最终路由确认目标池为 Buddy CN、未被降级改写
    // 且实际服务模型就是 series 改写目标时，异步记 [SCHED] 并 60s 节流留痕 app.log
    let maybe_log_series_rewrite =
        |pool: TargetPool, served: &str, degraded: Option<&'static str>| {
            if pool == TargetPool::Buddy && degraded.is_none() && served == r.model {
                if let Some(msg) = series_rewrite.as_deref() {
                    wb_model_route::record_series_rewrite(&state.data_dir, &state.logger, msg);
                }
            }
        };

    // 会话池粘性（§4.4 软粘，TTL 60s，内存态不落盘）：命中且池仍在当前有效链上
    // 可用 → 直接沿用。Key 绑定池优先于粘性：粘性池 ≠ 绑定池时不沿用（重新按
    // 候选序选池）
    let sticky_key = pool_session_key(body);
    if let Some(sk) = &sticky_key {
        // issue #90 修复③a：前缀锁定池时跳过粘性（粘住的是调度选择，显式点名优先）
        let sticky_pool = if forced_pool.is_none() {
            take_sticky(state, sk)
        } else {
            None
        };
        if let Some(pool) = sticky_pool {
            if bind.map_or(true, |b| pool.as_str() == b)
                // v4：粘性池必须属于当前有效链——用户改链移除节点后，TTL 内旧
                // 粘性不得复活已移除节点
                && order.contains(&pool)
                && sources.available(pool, trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled)
                && pool_healthy(state, pool, &sources, wb_enabled, key_allowed_for(pool).as_ref())
            {
                // 审查 A-3：粘性命中也构建跨池回退链——粘性池耗尽后可移交下一池，
                // 而非直接 503。链序 = 主循环候选序 order（v4：含 auto 展开的 smart
                // 序）去除粘性胜出池本身，逐池 available + pool_healthy 复核（与
                // 主循环收链同口径）。链内去重（审查 M-1：与主循环同口径，防耗尽后
                // 回头重试刚失败的粘性池）。
                // Custom 胜出不建链（与主循环 A-4 门控同口径）：custom 组内自冗余、
                // 不参与跨池移交，链上候选无人消费，纯死数据
                let mut sticky_chain: Vec<PoolCandidate> = Vec::new();
                if policy.fallback && pool != TargetPool::Custom {
                    for p in order.iter().copied() {
                        if p == pool
                            || sticky_chain.iter().any(|c| c.pool == p)
                            || !sources.available(p, trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled)
                            || !pool_healthy(state, p, &sources, wb_enabled, key_allowed_for(p).as_ref())
                        {
                            continue;
                        }
                        sticky_chain.push(PoolCandidate {
                            pool: p,
                            model: final_model_for(p, &sources, model),
                            effort_hint: effort_for(p, &sources),
                        });
                    }
                }
                // issue #237 可观测：粘性命中且 ≠ 当前策略首选可用池时落 [SCHED] 行——
                // 用户调整池优先级后，TTL 内的同会话请求仍沿用旧池（软粘设计），
                // 此前粘性命中零日志，「改了优先级不生效」无从排查。
                // 粘性池即首选（正常命中）不落，避免逐请求噪声
                // 首选池按当前生效候选序计算（已含 Key 绑定 / per_model / nodes /
                // auto 展开），与主循环同口径；粘性池 ≠ 该首选时落日志
                let policy_first = order.iter().copied().find(|p| {
                    sources.available(*p, trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled)
                });
                if policy_first.map_or(true, |first| first != pool) {
                    state.logger.log_sched_event(&format!(
                        "落池(粘性): pool={} model={} 策略首选={} (会话粘性 TTL 内沿用上次池，TTL 过期或重启网关后恢复按策略选池)",
                        pool.as_str(),
                        model,
                        policy_first.map(|p| p.as_str()).unwrap_or("-"),
                    ));
                }
                record_sticky(state, sk, pool);
                // issue #239 可观测：降级实际生效且粘性命中 Buddy 源时，落逐请求
                // served 明细行（requested ≠ served 场景直接可辨）
                let sticky_served = final_model_for(pool, &sources, model);
                let degraded = if matches!(pool, TargetPool::Buddy | TargetPool::BuddyAi)
                    && !downgrade_reason.is_empty()
                    && sticky_served != model
                {
                    Some(downgrade_reason)
                } else {
                    None
                };
                if degraded.is_some() {
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!(
                            "dispatch downgrade served: requested={} served={} pool={} reason={}",
                            model, sticky_served, pool.as_str(), downgrade_reason
                        ),
                    );
                }
                maybe_log_series_rewrite(pool, &sticky_served, degraded);
                return Ok(Resolved {
                    pool,
                    model: sticky_served,
                    effort_hint: effort_for(pool, &sources),
                    max_mode_hint: max_mode_for(pool, &sources),
                    fallback_from: None,
                    fallback_chain: sticky_chain,
                    degraded,
                });
            }
        }
    }

    // ④ 候选序已在粘性判定前统一构造（见上 order）；此处仅定位首选池，
    // 供错误归因与日志使用
    let preferred = order
        .iter()
        .copied()
        .find(|p| sources.available(*p, trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled));

    let mut fallback_from: Option<(TargetPool, FallbackReason)> = None;
    // issue #136 逐池归因：记录候选序中每个池的失败原因（unavailable / 账号不健康 /
    // 模型冷却），全部耗尽时随 app_log 落盘——「白名单把池排除」与「账号不健康」
    // 在一行日志内即可区分，替代盲猜调用路径
    let mut pool_reasons: Vec<String> = Vec::new();
    // F-81：首个健康池（正式胜出者）字段暂存与跨池回退链收集——胜出后不立即
    // 返回，继续遍历把其余健康池收进链（原实现 return 先于链收集，链恒空）
    let mut win: Option<(TargetPool, String, Option<String>, bool)> = None;
    let mut chain: Vec<PoolCandidate> = Vec::new();
    for (i, pool) in order.iter().copied().enumerate() {
        if !sources.available(pool, trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled) {
            // 审查 F-3 修复：原 unavailable 二义（「上游开关未启用」与「该池无此
            // 模型源」混用），用户无从判断该开开关还是换模型——细分为
            // switch_off（源存在，去开开关）/ no_source（该池目录不含此模型）
            let kind = if sources.has_source(pool) { "switch_off" } else { "no_source" };
            pool_reasons.push(format!("{}={kind}", pool.as_str()));
            continue;
        }
        match pool_health(state, pool, &sources, wb_enabled, key_allowed_for(pool).as_ref()) {
            Ok(()) => {
                // F-81：首个健康池 = 正式胜出者（日志/sticky 语义不变）；
                // 后续健康池仅收进跨池回退链（fallback 开 && 非前缀锁定）
                if win.is_some() {
                    // 审查 A-4：Custom 胜出时跳过收链——custom 上游组内自冗余
                    //（组内熔断/换上游自理，不参与跨池移交），链上候选无人消费。
                    // 审查 M-1：链去重——胜出池与已入链池不得重复入链（priority/
                    // per_model 配置重复池场景，防链尾回头重试刚失败的胜出池）
                    if policy.fallback
                        && forced_pool.is_none()
                        && !bind_strict
                        && !matches!(win, Some((TargetPool::Custom, ..)))
                        && !matches!(win, Some((p, ..)) if p == pool)
                        && !chain.iter().any(|c| c.pool == pool)
                    {
                        chain.push(PoolCandidate {
                            pool,
                            model: final_model_for(pool, &sources, model),
                            effort_hint: effort_for(pool, &sources),
                        });
                    }
                    continue;
                }
                win = Some((
                    pool,
                    final_model_for(pool, &sources, model),
                    effort_for(pool, &sources),
                    max_mode_for(pool, &sources),
                ));
                // 首个可用池胜出；此前有可用池失败 → 跨池回退 warn 日志（§4.5）。
                // 源剔除（如 wb_enabled=false）不算回退，不记日志
                if let Some((pref, reason)) = fallback_from {
                    log_fallback(state, model, pref, pool, reason);
                }
                // issue #99 ④：请求落池原因逐请求可观测——Key 绑定池生效或发生
                // 跨池回退时，在请求日志流落 [SCHED] 行（紧邻该请求的请求日志行；
                // log_fallback 另有 60s 节流的 app.log 运维行，此处为逐请求口径）
                if bind.is_some() || fallback_from.is_some() {
                    state.logger.log_sched_event(&format!(
                        "落池: pool={} model={} bind={} fallback_from={}",
                        pool.as_str(),
                        model,
                        bind.unwrap_or("-"),
                        fallback_from.map(|p| p.0.as_str()).unwrap_or("-"),
                    ));
                }
                if let Some(sk) = &sticky_key {
                    record_sticky(state, sk, pool);
                }
                // F-81：胜出后不立即返回——继续遍历收集其余健康池进跨池链，
                // 循环外统一组装 Resolved（链收集与胜出解耦）
            }
            Err(reason) => {
                pool_reasons.push(format!("{}={}", pool.as_str(), reason.as_str()));
                // F-81：已有胜出者时，后续池预检失败仅记录归因（不进链、不触发
                // 提前 Err——胜出者循环外统一返回）
                if win.is_some() {
                    continue;
                }
                // 首选池不可用：双源 + fallback 开 + 后续还有可用源 → 按序回退；
                // 单源（或 fallback 关）→ 错误矩阵显式报错（§4.3，不静默换池）。
                // BM-3 审查修复：门控从 is_dual（家族计数，Buddy/BuddyAi 同族不叠加）
                // 改为可用源计数 ≥2——同目录模型的 buddy/buddy-ai 是两个独立失败域
                //（§3.1），姊妹池回退应放行；available_count 只数可用源，语义更精确
                //（旧 is_dual 把已停用池也计入家族数）
                let has_next = order[i + 1..]
                    .iter()
                    .any(|p| sources.available(*p, trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled));
                let can_fallback = policy.fallback
                    && sources.available_count(trae_enabled, wb_enabled, qoder_enabled, buddy_ai_enabled, codearts_enabled) >= 2
                    && has_next;
                if !can_fallback {
                    // issue #136：提前终止（无更多回退目标）同样落逐池归因——实证
                    // 「白名单排除 + 单/末位可用池」场景走的是本提前 return，仅
                    // 零可用源才会自然走到循环末尾的 exhausted 块，两处都须落日志
                    log_dispatch_exhausted(
                        state,
                        model,
                        key_id,
                        preferred,
                        &sources,
                        wb_enabled,
                        buddy_ai_enabled,
                        &pool_reasons,
                    );
                    return Err(match (pool, reason) {
                        (TargetPool::Buddy, FallbackReason::ModelCooldown) => {
                            let view = super::wb_route::WbView::wb(state.clone());
                            let secs = super::wb_route::model_cooling_remaining(&view, &final_buddy_model(&sources))
                                .unwrap_or(0);
                            DispatchError::ModelCooling(TargetPool::Buddy, secs)
                        }
                        // buddy-ai 模型级冷却同构映射（独立冷却表：同名模型跨区不混轮）
                        (TargetPool::BuddyAi, FallbackReason::ModelCooldown) => {
                            let view = super::wb_route::WbView::intl(state.clone());
                            let secs = super::wb_route::model_cooling_remaining(&view, &final_buddy_model(&sources))
                                .unwrap_or(0);
                            DispatchError::ModelCooling(TargetPool::BuddyAi, secs)
                        }
                        // Qoder 模型级冷却同构映射（审查修复）：单源排队冷却显式 429。
                        // issue #289：冷却最近归因随错误透传——响应文案据此区分
                        // 「上游排队/限流」「上游 5xx」「首字超时」，用户不再裸猜
                        (TargetPool::Qoder, FallbackReason::ModelCooldown) => {
                            let model = sources.qoder.clone().unwrap_or_default();
                            let secs = super::qoder_route::model_cooling_remaining_secs(&model)
                                .unwrap_or(0) as i64;
                            let attribution =
                                super::qoder_route::model_cooling_attribution(&model);
                            DispatchError::ModelCoolingWithCause(
                                TargetPool::Qoder,
                                secs,
                                attribution.map(|a| (a.kind.to_string(), a.detail, a.at)),
                            )
                        }
                        // CodeArts 模型级冷却同构映射：独立静态表（与 WB 池隔离）
                        (TargetPool::CodeArts, FallbackReason::ModelCooldown) => {
                            let secs = super::codearts_route::model_cooling_remaining_secs(
                                &sources.codearts.clone().unwrap_or_default(),
                            )
                            .unwrap_or(0) as i64;
                            DispatchError::ModelCooling(TargetPool::CodeArts, secs)
                        }
                        // CodeArts 池全在软冷却（上游限流）：回 429 + 退避秒数，
                        // 不回 503「无健康账号」——限流瞬时，退避后重试即可成功
                        (TargetPool::CodeArts, FallbackReason::PoolCooling) => {
                            let secs = state
                                .codearts_pool
                                .soft_cooldown_stats()
                                .1
                                .map(|t| t.saturating_sub(now_ts()).max(1))
                                .unwrap_or(60);
                            DispatchError::PoolCooling(TargetPool::CodeArts, secs)
                        }
                        (p, _) => DispatchError::NoHealthy(p, Some(pool_reasons.join(","))),
                    });
                }
                if fallback_from.is_none() {
                    fallback_from = Some((pool, reason));
                }
            }
        }
    }
    // F-81：有胜出者 → 链已收齐，组装返回（fallback_from 语义不变：仅记录
    // 胜出前的首个失败池）；无胜出者才走下方耗尽块
    if let Some((pool, win_model, effort_hint, max_mode_hint)) = win {
        // issue #239 可观测：降级实际生效且胜出池为 Buddy 源（Buddy/BuddyAi，
        // 双收录模型可落国际池）时，落逐请求 served 明细行——客户端请求模型
        // ≠ 实际服务模型据此可辨，与候选改写行（选池前）形成两级日志
        let degraded = if matches!(pool, TargetPool::Buddy | TargetPool::BuddyAi)
            && !downgrade_reason.is_empty()
            && win_model != model
        {
            Some(downgrade_reason)
        } else {
            None
        };
        if degraded.is_some() {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "dispatch downgrade served: requested={} served={} pool={} reason={}",
                    model, win_model, pool.as_str(), downgrade_reason
                ),
            );
        }
        maybe_log_series_rewrite(pool, &win_model, degraded);
        return Ok(Resolved {
            pool,
            model: win_model,
            effort_hint,
            max_mode_hint,
            fallback_from: fallback_from.map(|(p, _)| p),
            fallback_chain: chain,
            degraded,
        });
    }
    // 仅零可用源（循环内全部 continue）才走到此处；有可用池但失败的场景均在
    // 循环内 !can_fallback 提前终止并落同款归因日志（issue #136）。落盘调度
    // 日志便于排查轮询异常（issue #30：凭证调度可观测，含 Key 展示名）
    log_dispatch_exhausted(
        state,
        model,
        key_id,
        preferred,
        &sources,
        wb_enabled,
        buddy_ai_enabled,
        &pool_reasons,
    );
    Err(DispatchError::NoHealthy(
        // issue #90 修复③a：前缀锁定池不可用时错误指向该池（而非兜底 Trae，
        // 否则「qoder/xxx 但 qoder 池耗尽」报成 Trae 无健康账号，误导排障）；
        // strict 绑定同口径：候选序仅绑定池，绑定池无源/不健康时 preferred 可为
        // None，归因必须指向绑定池（兜底 Trae 会把「buddy strict 池耗尽」报成
        // Trae 无健康账号，误导排障）
        forced_pool
            .or(preferred)
            .or(if bind_strict { bind.and_then(TargetPool::parse) } else { None })
            .unwrap_or(TargetPool::Trae),
        Some(pool_reasons.join(",")),
    ))
}

/// dispatch 耗尽/提前终止的逐池归因日志（issue #30 可观测 + issue #136 逐池
/// candidates）：候选序中每个池的失败原因（unavailable / no_healthy_account /
/// model_cooldown）一行落盘，「白名单把池排除」与「账号不健康」直接可辨。
/// 连续相同归因 60s 内去重（客户端重试风暴防刷屏，对齐调度器 Busy 不重复
/// 落日志先例），data_dir 参与去重键——多实例/测试目录互不干扰。
/// docker 版保留既有源判定与开关快照字段（审查修复：Intl 专属模型在国际档
/// 关闭时四源全不可用，仅 model/preferred 会误判成「Trae 池耗尽」）
fn log_dispatch_exhausted(
    state: &Arc<ApiSharedState>,
    model: &str,
    key_id: Option<&str>,
    preferred: Option<TargetPool>,
    sources: &ModelSources,
    wb_enabled: bool,
    buddy_ai_enabled: bool,
    reasons: &[String],
) {
    let key_label = key_id
        .map(|id| super::api_keys::key_name_for(&state.data_dir, id))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "anonymous".to_string());
    let line = format!(
        "dispatch exhausted: model={} key={} preferred={} trae={} buddy={} intl_only={} qoder={} buddy_ai_on={} wb_on={} candidates={}",
        model,
        key_label,
        preferred.map(|p| p.as_str()).unwrap_or("none"),
        sources.trae,
        sources.buddy.is_some(),
        sources.buddy_intl_only,
        sources.qoder.is_some(),
        buddy_ai_enabled,
        wb_enabled,
        reasons.join(","),
    );
    static LAST: std::sync::OnceLock<std::sync::Mutex<(String, std::time::Instant)>> =
        std::sync::OnceLock::new();
    let cell = LAST
        .get_or_init(|| std::sync::Mutex::new((String::new(), std::time::Instant::now())));
    if let Ok(mut g) = cell.lock() {
        let dedup_key = format!("{}\u{1}{}", state.data_dir.display(), line);
        if g.0 == dedup_key && g.1.elapsed() < std::time::Duration::from_secs(60) {
            return;
        }
        *g = (dedup_key, std::time::Instant::now());
    }
    crate::fs_utils::app_log(&state.data_dir, &line);
}

/// 会话池粘性键（§4.4：复用现有粘性会话键，conversation 维度）。
/// 空指纹（无 messages / 无 conversation_id）不可粘 → None。
/// pub：custom 上游组会话粘上游（custom_lb）复用同款会话键口径
pub fn pool_session_key(body: &Value) -> Option<String> {
    let key = super::wb_sticky::SessionKey::from_body(body).cache_key();
    // 空指纹的 cache_key 为 "fp:"（无内容后缀）→ 不可粘
    (!key.is_empty() && !key.ends_with(':')).then_some(key)
}

// ==================== 智能调度（§4.2 DispatchStrategy::Smart） ====================

/// 智能调度排序键：①最早积分到期（升序，无到期数据 = i64::MAX 后置）
/// ②模型倍率（升序，0 = 免费最优，未声明 = f64::MAX 后置）③健康积分总和多优先（负值升序）
type SmartKey = (i64, f64, f64);

/// 双源候选池按「到期 → 倍率/免费 → 积分多」复合键稳定排序；
/// 全并列保持传入序（= priority/per_model 固定优先级，Buddy 优先现状）。
fn smart_pool_order(
    state: &Arc<ApiSharedState>,
    order: &[TargetPool],
    canonical: &str,
    catalog: &[super::wb_catalog::WbModel],
    sources: &ModelSources,
) -> Vec<TargetPool> {
    let trae_stats = state.pool.stats();
    let wb_stats = state.wb_pool.stats();
    let buddy_ai_stats = state.buddy_ai_pool.stats();
    let qoder_stats = state.qoder_pool.stats();
    let codearts_stats = state.codearts_pool.stats();
    // 倍率数据源：Buddy = wb 目录原始值（0 = 免费）；Trae = 官网同步声明值（None = 未声明）；
    // Qoder = 目录 credits 文本解析（"x0.1 credits" → 0.1）。
    // 各列表均为内存缓存，热路径零磁盘读
    let trae_rate = models_sync::load_models(&state.data_dir)
        .iter()
        .find(|m| canonical_id(&m.id) == canonical)
        .and_then(|m| m.rate);
    let buddy_rate = sources
        .buddy
        .as_ref()
        .and_then(|(m, _)| catalog.iter().find(|c| c.id == *m))
        .map(|c| c.rate);
    let qoder_rate = sources
        .qoder
        .as_ref()
        .and_then(|id| {
            // 免费活动覆盖同口径：开关开启时 Qwen3.8-Flash 按 0 倍率参与排序
            //（免费最优），否则排序键与取号豁免口径分叉
            qoder_upstream::list_overridden(
                state
                    .qoder_flash_free_rate
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .into_iter()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str()))
        })
        .and_then(|m| {
            m.get("credits")
                .and_then(Value::as_str)
                .and_then(qoder_upstream::credits_rate_of)
        });
    // CodeArts 倍率：目录条目 rate 文本解析（无声明按后置处理）
    let codearts_rate = sources
        .codearts
        .as_ref()
        .and_then(|id| {
            crate::tasks::codearts_catalog::list_models()
                .into_iter()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str()))
        })
        .and_then(|m| m.get("rate").and_then(Value::as_f64));
    // custom 组倍率键（v3 四池参与）：组内最小 rate 正常参与（rate=0 免费上游
    // 可在 Smart 下自然胜出）；到期/积分两键无数据按后置处理，不阻塞排序
    let custom_rate = sources
        .custom
        .iter()
        .map(|m| m.rate)
        .fold(None::<f64>, |acc, r| Some(acc.map_or(r, |a| a.min(r))));
    let key_of = |p: TargetPool| -> SmartKey {
        let ((earliest, total), rate) = match p {
            TargetPool::Trae => (trae_stats, trae_rate),
            TargetPool::Buddy => (wb_stats, buddy_rate),
            // buddy-ai：同目录倍率（R-9 同账号体系定价同构），积分快照取国际池
            TargetPool::BuddyAi => (buddy_ai_stats, buddy_rate),
            TargetPool::Qoder => (qoder_stats, qoder_rate),
            TargetPool::CodeArts => (codearts_stats, codearts_rate),
            // custom：到期 = i64::MAX 后置、倍率 = 组内最小 rate 正常参与、
            // 积分和 = f64::MIN（-total = f64::MAX，第三键后置）
            TargetPool::Custom => ((None, f64::MIN), custom_rate),
        };
        (
            earliest.unwrap_or(i64::MAX),
            // issue #184 同源修复（smart 调度）：倍率键遇 NaN 哨兵（目录
            // rate:null → f64::NAN）时 partial_cmp→Equal 把该池与任意值并列、
            // 退化回稳定优先级序——NaN = 元数据缺失，与 None 同语义后置（MAX）
            match rate {
                Some(x) if !x.is_nan() => x,
                _ => f64::MAX,
            },
            -total,
        )
    };
    let mut sorted = order.to_vec();
    sorted.sort_by(|a, b| {
        let (ka, kb) = (key_of(*a), key_of(*b));
        ka.0.cmp(&kb.0)
            .then_with(|| ka.1.partial_cmp(&kb.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| ka.2.partial_cmp(&kb.2).unwrap_or(std::cmp::Ordering::Equal))
    });
    sorted
}

/// 首选池健康检查：Buddy 池额外检查模型级冷却（优先级高于账号级）
/// `allowed`：Key 绑定的白名单（仅绑定池生效），None = 不感知白名单
fn pool_health(
    state: &Arc<ApiSharedState>,
    pool: TargetPool,
    sources: &ModelSources,
    _wb_enabled: bool,
    allowed: Option<&HashSet<String>>,
) -> Result<(), FallbackReason> {
    match pool {
        TargetPool::Buddy => {
            let model = final_buddy_model(sources);
            let view = super::wb_route::WbView::wb(state.clone());
            if super::wb_route::model_cooling_remaining(&view, &model).is_some() {
                return Err(FallbackReason::ModelCooldown);
            }
            // issue #206：账号级 until 不再钉 429——改按账号×模型冷却对判定，
            // 部分账号 (uid, model) 冷却不影响其他账号可用性（口径同桌面版）
            if !state.wb_pool.has_selectable_in_matching(allowed, false, &|uid| {
                super::wb_route::account_model_cooling_remaining(&view, uid, &model).is_none()
            }) {
                // issue #237 归因细化（与 Trae/Qoder/CodeArts 同构）：reserve_credits
                // 对 wb_pool 同样生效（pool_set/策略热应用写全 5 池），账号级状态健康
                // 但被积分维度（零积分/积分过期/低于保留阈值）整池排除时单独归因，
                // 排障方向（调低阈值/补积分）与「查冷却/禁用」不同；硬冷却账号
                // healthy=false 不计入，由 no_healthy_detail 的 credit_exhausted 归因
                if state.wb_pool.credit_blocked_stats_in(allowed) > 0 {
                    return Err(FallbackReason::CreditReserve);
                }
                return Err(FallbackReason::NoHealthyAccount);
            }
            Ok(())
        }
        TargetPool::BuddyAi => {
            // 与 Buddy 同构：独立模型冷却表 + 独立池账号健康预检（§3.1 失败域隔离）
            let model = final_buddy_model(sources);
            let view = super::wb_route::WbView::intl(state.clone());
            if super::wb_route::model_cooling_remaining(&view, &model).is_some() {
                return Err(FallbackReason::ModelCooldown);
            }
            // issue #206：同构账号×模型冷却判定（独立冷却表，口径同桌面版）
            if !state.buddy_ai_pool.has_selectable_in_matching(allowed, false, &|uid| {
                super::wb_route::account_model_cooling_remaining(&view, uid, &model).is_none()
            }) {
                // issue #237 归因细化（与 Buddy 池同构）：buddy_ai_pool 同样受
                // reserve_credits 约束，健康账号被积分维度整池排除时单独归因
                if state.buddy_ai_pool.credit_blocked_stats_in(allowed) > 0 {
                    return Err(FallbackReason::CreditReserve);
                }
                return Err(FallbackReason::NoHealthyAccount);
            }
            Ok(())
        }
        TargetPool::Trae => {
            if !state.pool.has_selectable_in(allowed, false) {
                // issue #237 归因细化：账号级状态健康但被保留积分阈值/零积分
                // 整池排除时单独归因——「调低账号保持剩余积分或补积分」与
                // 「查账号冷却/禁用」排障方向不同，混用 no_healthy_account
                // 会让用户对着健康的账号白白排查（保留积分整池排除即本 issue 实证形态）
                if state.pool.credit_blocked_stats_in(allowed) > 0 {
                    return Err(FallbackReason::CreditReserve);
                }
                return Err(FallbackReason::NoHealthyAccount);
            }
            Ok(())
        }
        TargetPool::Qoder => {
            // 模型级冷却预检（审查修复，与 Buddy 同构）：排队/超限类错误后窗口
            // 内快速回退——多源交由后续池，单源在 resolve_target 显式 429
            if super::qoder_route::model_cooling_remaining_secs(
                &sources.qoder.clone().unwrap_or_default(),
            )
            .is_some()
            {
                return Err(FallbackReason::ModelCooldown);
            }
            // 账号级健康预检（issue #111：免费模型豁免积分维度过滤，口径对齐取号路径——
            // 预检比取号严会让免费模型请求在预检即 NoHealthy，白改）
            let qoder_free = sources
                .qoder
                .as_deref()
                .map(|m| {
                    // 免费活动覆盖与取号同口径（resolve_overridden），否则开关开启时
                    // 免费活动模型（Qwen3.8-Flash / DeepSeek-Flash，issue #156）预检
                    // 仍按目录价判非免费，零积分池被误挡
                    qoder_upstream::resolve_overridden(
                        m,
                        qoder_upstream::QoderRegion::Cn,
                        state
                            .qoder_flash_free_rate
                            .load(std::sync::atomic::Ordering::Relaxed),
                    )
                    .map(|e| qoder_upstream::entry_is_free(&e))
                    .unwrap_or(false)
                })
                .unwrap_or(false);
            if !state.qoder_pool.has_selectable_in(allowed, qoder_free) {
                // issue #237 归因细化（审查 Low，与 Trae 池同构）：非免费口径下
                // 账号级状态健康但被积分维度（零积分/积分过期/低于保留阈值）整池
                // 排除时单独归因；免费模型豁免积分过滤，无此归因形态
                if !qoder_free && state.qoder_pool.credit_blocked_stats_in(allowed) > 0 {
                    return Err(FallbackReason::CreditReserve);
                }
                return Err(FallbackReason::NoHealthyAccount);
            }
            Ok(())
        }
        TargetPool::CodeArts => {
            // 模型级冷却预检（对齐 Buddy/Qoder）：单模型失败后窗口内快速回退，
            // 不再每请求硬打已知异常的模型；无积分豁免（skip_credit_filters=false）
            let model = sources.codearts.clone().unwrap_or_default();
            if super::codearts_route::model_cooling_remaining_secs(&model).is_some() {
                return Err(FallbackReason::ModelCooldown);
            }
            if !state.codearts_pool.has_selectable_in(allowed, false) {
                // 池内无可选账号：区分「上游限流软冷却」与「真的没健康账号」。
                // 软冷却是瞬时的（几十秒），回 503「无健康账号」会让客户端把
                // 限流当网关故障反复重试；应回 429 + 退避秒数。
                let (soft_cooling, _) = state.codearts_pool.soft_cooldown_stats();
                if soft_cooling > 0 {
                    return Err(FallbackReason::PoolCooling);
                }
                // issue #237 归因细化（审查 Low，与 Trae 池同构）：账号级状态健康但被
                // 积分维度（零积分/积分过期/低于保留阈值）整池排除时单独归因
                // （skip_credit_filters=false 与预检同口径，不存在豁免形态）
                if state.codearts_pool.credit_blocked_stats_in(allowed) > 0 {
                    return Err(FallbackReason::CreditReserve);
                }
                return Err(FallbackReason::NoHealthyAccount);
            }
            Ok(())
        }
        // v3：custom 上游组健康判定——任一上游「未熔断且在 Key 白名单内」即可候选
        // （M-2 预检感知白名单，与 custom_lb::pick_upstream 执行侧同口径：白名单
        // 排除组内全部健康条目时判不健康走 fallback，避免执行侧 pick_next 返回
        // None 才 503 exhausted、丢失本可成功的跨池回退）
        TargetPool::Custom => {
            if sources
                .custom
                .iter()
                .any(|cm| {
                    !super::custom_lb::circuit_open(&cm.id)
                        && allowed.map_or(true, |set| set.contains(&cm.id))
                })
            {
                Ok(())
            } else {
                Err(FallbackReason::NoHealthyAccount)
            }
        }
    }
}

fn pool_healthy(
    state: &Arc<ApiSharedState>,
    pool: TargetPool,
    sources: &ModelSources,
    wb_enabled: bool,
    allowed: Option<&HashSet<String>>,
) -> bool {
    pool_health(state, pool, sources, wb_enabled, allowed).is_ok()
}

fn final_buddy_model(sources: &ModelSources) -> String {
    sources
        .buddy
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default()
}

fn final_model_for(pool: TargetPool, sources: &ModelSources, request_model: &str) -> String {
    match pool {
        TargetPool::Buddy | TargetPool::BuddyAi => final_buddy_model(sources),
        // Trae：后缀剥离后的基名（issue #31 T3.1；无后缀/透传语义 = 原名）
        TargetPool::Trae => sources.trae_final.0.clone(),
        // Qoder：目录归一化 id（去空白形态，执行路径据此 resolve 请求素材）
        TargetPool::Qoder => sources.qoder.clone().unwrap_or_default(),
        // CodeArts：目录归一化 model_id（执行路径据此 resolve 请求素材）
        TargetPool::CodeArts => sources.codearts.clone().unwrap_or_default(),
        TargetPool::Custom => request_model.to_string(),
    }
}

fn effort_for(pool: TargetPool, sources: &ModelSources) -> Option<String> {
    match pool {
        TargetPool::Buddy | TargetPool::BuddyAi => sources.buddy.as_ref().and_then(|(_, h)| h.clone()),
        // Trae：路由级 effort 提示同样随池携带（routes 层统一档位 → wire 转换下发）
        TargetPool::Trae => sources.trae_final.1.clone(),
        // Qoder：v1 无路由级 effort 通道（思考档位由执行路径按目录条目解析）
        TargetPool::Qoder => None,
        // CodeArts：思考档位由执行路径按请求体注入（上游兼容 OpenAI reasoning_effort）
        TargetPool::CodeArts => None,
        TargetPool::Custom => None,
    }
}

/// Max Mode 入口标志随池取值（issue #31 T4.2）：仅 Trae 池携带入口标志；实际注入
/// 由 routes 层结合 efforts::TRAE_MAX_MODE_REF 门控，Buddy/Custom/Qoder 恒 false
fn max_mode_for(pool: TargetPool, sources: &ModelSources) -> bool {
    match pool {
        TargetPool::Trae => sources.trae_final.2,
        TargetPool::Buddy | TargetPool::BuddyAi | TargetPool::Custom | TargetPool::Qoder | TargetPool::CodeArts => false,
    }
}

// ==================== 会话池粘性（§4.4，内存态） ====================

// 池粘性 TTL 兜底值（秒）：软粘防抖动，重启即清不落盘；
// 实际 TTL 按胜出池读 ApiSharedState 三个 per-pool 原子量（trae/wb/qoder
// _pool_sticky_ttl_secs，F-76② 可配置，默认 300s——上游对同上下文有
// prefill 缓存收益，粘性命中 = 缓存命中）
// （默认值由 default_pool_sticky_ttl_secs() 提供，无需独立常量）

/// 取出池粘性绑定（命中后移除过期项；命中项由调用方决定是否续期）
fn take_sticky(state: &Arc<ApiSharedState>, key: &str) -> Option<TargetPool> {
    let now = now_ts();
    let mut map = state.pool_sticky.lock().unwrap_or_else(|e| e.into_inner());
    // 懒清理过期项
    map.retain(|_, (_, exp)| *exp > now);
    map.get(key).map(|(p, _)| *p)
}

/// 池粘性 TTL 按胜出池取值（per-pool 三参数，F-76② 拆分版）：
/// Custom（v3：custom 胜出后正常 record_sticky）无独立 TTL 配置，兜底取 Trae 值。
///
/// 命名区分（勿混淆）：`*_pool_sticky_ttl_secs` = 池粘性 TTL（本函数唯一
/// 消费方，内存态 state.pool_sticky，重启即清）；`*_sticky_ttl_secs` = 显式
/// 会话粘性 TTL（落库 sticky_bindings，经 set_explicit_ttl 热应用）——
/// 两条链路独立，此处取 pool 变体是正确取值
fn pool_sticky_ttl_secs(state: &ApiSharedState, pool: TargetPool) -> u64 {
    let cell = match pool {
        TargetPool::Trae | TargetPool::Custom => &state.trae_pool_sticky_ttl_secs,
        TargetPool::Buddy => &state.wb_pool_sticky_ttl_secs,
        TargetPool::BuddyAi => &state.buddy_ai_pool_sticky_ttl_secs,
        TargetPool::Qoder => &state.qoder_pool_sticky_ttl_secs,
        TargetPool::CodeArts => &state.codearts_pool_sticky_ttl_secs,
    };
    cell.load(std::sync::atomic::Ordering::Relaxed)
}

/// 记录/续期池粘性绑定（TTL 按胜出池的独立配置取值，F-76② per-pool）
fn record_sticky(state: &Arc<ApiSharedState>, key: &str, pool: TargetPool) {
    let ttl = pool_sticky_ttl_secs(state, pool).max(1) as i64;
    let mut map = state.pool_sticky.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        key.to_string(),
        (pool, now_ts() + ttl),
    );
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ==================== 测试（调度矩阵 ≥18 用例，§10 Phase 1 验收） ====================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicBool;

    /// 测试数据目录脚手架：写 api_models / wb_catalog / dispatch_policy
    struct Fixture {
        dir: std::path::PathBuf,
        state: Arc<ApiSharedState>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// `trae_models`：Trae 侧 api_models 条目 id；`wb_models`：Buddy 侧目录 id
    /// （None 表示不写 wb_model_catalog.json → wb_catalog::load 会落盘内置 15 模型；
    /// 注意 wb_catalog 语义"空文件=缺失"，显式空目录不可表达——
    /// 需要"无 WB 干扰"时传一个不相关模型，如 Some(&["hy4"])）
    fn fixture(trae_models: &[&str], wb_models: Option<&[&str]>, policy: Option<&DispatchPolicy>) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "twa_dispatch_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        // SQLite 化（P2）：测试种子改走 kv（api_models / wb_model_catalog / dispatch_policy）
        let st = crate::store::db(&dir);
        let trae: Vec<Value> = trae_models
            .iter()
            .map(|id| json!({"id": id, "label": id}))
            .collect();
        st.kv_set("api_models", &trae).unwrap();
        if let Some(wb) = wb_models {
            let list: Vec<Value> = wb
                .iter()
                .map(|id| {
                    json!({"id": id, "display": id, "context_length": 128000,
                           "max_tokens": 64000, "supports_image": false,
                           "supported_efforts": ["low","medium","high"], "rate": 0.5})
                })
                .collect();
            st.kv_set("wb_model_catalog", &json!({"models": list})).unwrap();
        }
        if let Some(p) = policy {
            st.kv_set("dispatch_policy", p).unwrap();
        }
        let state = Arc::new(ApiSharedState {
            pool: super::super::pool::ApiPool::new(),
            wb_pool: super::super::pool::ApiPool::new(),
            wb_enabled: AtomicBool::new(true),
            wb_sanitize: AtomicBool::new(true),
            wb_default_thinking: AtomicBool::new(false),
            wb_tool_exec: AtomicBool::new(false),
            wb_bg_downgrade: AtomicBool::new(false),
            wb_longctx_downgrade: AtomicBool::new(false),
            wb_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            trae_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            trae_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            wb_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            qoder_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            qoder_flash_free_rate: std::sync::atomic::AtomicBool::new(true),
            trae_sticky: super::super::wb_sticky::StickyStore::with_ns(
                super::super::wb_sticky::TRAE_NS,
            ),
            wb_sticky: super::super::wb_sticky::StickyStore::default(),
            model_cooldowns: std::sync::Mutex::new(HashMap::new()),
            buddy_ai_model_cooldowns: std::sync::Mutex::new(HashMap::new()),
            wb_account_model_cooldowns: std::sync::Mutex::new(HashMap::new()),
            buddy_ai_account_model_cooldowns: std::sync::Mutex::new(HashMap::new()),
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
            pool_sticky: std::sync::Mutex::new(HashMap::new()),
            custom_upstream_sticky: std::sync::Mutex::new(std::collections::HashMap::new()),
            custom_lb_counters: std::sync::Mutex::new(std::collections::HashMap::new()),
            logger: super::super::ApiLogger::new(dir.join("logs")),
            debug_enabled: AtomicBool::new(false),
            usage: std::sync::Mutex::new(super::super::usage::UsageFile::default()),
            usage_dirty: std::sync::Mutex::new(Vec::new()),
            wb_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
            wb_probe_ok: std::sync::atomic::AtomicI64::new(-1),
            buddy_ai_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
            buddy_ai_probe_ok: std::sync::atomic::AtomicI64::new(-1),
            trae_jwt_refresh: None,
            wb_mark_needs_relogin: None,
            fallback_log_at: std::sync::Mutex::new(HashMap::new()),
            trae_enabled: AtomicBool::new(true),
            // 遗留调度矩阵测试编码 Buddy/Trae 契约（§9.1）：按「Qoder 未启用」
            // 的部署形态构造；Qoder 参与调度的行为由 qoder 启用态的专属测试覆盖
            qoder_pool: super::super::pool::ApiPool::new(),
            qoder_enabled: AtomicBool::new(false),
            qoder_identity: None,
            qoder_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            qoder_sticky_enabled: AtomicBool::new(false),
            qoder_sticky: super::super::wb_sticky::StickyStore::with_ns(
                super::super::wb_sticky::QODER_NS,
            ),
            qoder_sanitize: AtomicBool::new(true),
            codearts_pool: super::super::pool::ApiPool::new(),
            codearts_enabled: AtomicBool::new(false),
            codearts_identity: None,
            codearts_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            codearts_sticky_enabled: AtomicBool::new(false),
            codearts_sticky: super::super::wb_sticky::StickyStore::default(),
            codearts_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
            codearts_sanitize: AtomicBool::new(true),
            buddy_ai_sticky: super::super::wb_sticky::StickyStore::with_ns(
                super::super::wb_sticky::BUDDY_AI_NS,
            ),
            buddy_ai_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            buddy_ai_pool: super::super::pool::ApiPool::new(),
            buddy_ai_enabled: AtomicBool::new(false),
            buddy_ai_sticky_enabled: AtomicBool::new(false),
            buddy_ai_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
        });
        Fixture { dir, state }
    }

    impl Fixture {
        /// 带会话指纹的解析（messages 非空 → 粘性生效）
        fn resolve(&self, model: &str) -> Result<Resolved, DispatchError> {
            resolve_target(
                &self.state,
                model,
                &json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
                None,
                false,
            )
        }

        /// 无会话键的解析（无 messages → 不粘性）
        fn resolve_no_session(&self, model: &str) -> Result<Resolved, DispatchError> {
            resolve_target(&self.state, model, &json!({"model": model}), None, false)
        }

        /// 带会话指纹 + Key 的解析（issue #25 资源池绑定用例）
        fn resolve_key(&self, model: &str, key_id: &str) -> Result<Resolved, DispatchError> {
            resolve_target(
                &self.state,
                model,
                &json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
                Some(key_id),
                false,
            )
        }

        /// 种子一个启用的 Key 条目（store 直写，追加/替换式合并；
        /// 须在首次 resolve_key 前调用——constraints_for 首读后缓存不可见后续直写）
        fn seed_key(&self, id: &str, bind_pool: &str, allowed: &[&str]) {
            self.seed_key_cfg(id, bind_pool, allowed, "", "")
        }

        /// 同上，可指定调度模式与专一账号（trae_pool_constraints 等用例用）
        fn seed_key_cfg(&self, id: &str, bind_pool: &str, allowed: &[&str], mode: &str, dedicated: &str) {
            self.seed_key_full(id, bind_pool, allowed, mode, dedicated, false)
        }

        /// bind_pool_strict（只调度所选池）Key 种子
        fn seed_key_strict(&self, id: &str, bind_pool: &str) {
            self.seed_key_full(id, bind_pool, &[], "", "", true)
        }

        fn seed_key_full(
            &self,
            id: &str,
            bind_pool: &str,
            allowed: &[&str],
            mode: &str,
            dedicated: &str,
            strict: bool,
        ) {
            let mut file = crate::store::docs::api_keys_load(&crate::store::db(&self.dir));
            file.keys.retain(|k| k.id != id);
            file.keys.push(super::super::api_keys::ApiKeyEntry {
                id: id.into(),
                name: id.into(),
                key: format!("ck-{id}"),
                enabled: true,
                daily_limit: 0,
                created_at: 0,
                used_date: String::new(),
                used_today: 0,
                allowed_accounts: allowed.iter().map(|s| s.to_string()).collect(),
                schedule_mode: mode.into(),
                dedicated_account: dedicated.into(),
                bind_pool: bind_pool.into(),
                bind_pool_strict: strict,
                daily_stats: vec![],
                allowed_groups: vec![],
                allowed_tags: vec![],
            });
            crate::store::docs::api_keys_save(&crate::store::db(&self.dir), &file).unwrap();
        }

        fn set_wb_enabled(&self, on: bool) {
            self.state
                .wb_enabled
                .store(on, std::sync::atomic::Ordering::Relaxed);
        }

        /// 往池里塞一个健康账号（credits=10）
        fn seed_healthy(&self, trae: bool) {
            let pool = if trae { &self.state.pool } else { &self.state.wb_pool };
            pool.sync_from_wb(
                &[super::super::pool::WbSyncAccount {
                    uid: if trae { "t1" } else { "b1" }.into(),
                    name: "acc".into(),
                    token: "tk".into(),
                    domain: if trae { String::new() } else { "d".into() },
                    enterprise_id: String::new(),
                    global_region: false,
                    credits: Some(10.0),
                    credits_expire_at: None,
                    credits_fetched_at: None,
                    needs_relogin: false,
                    group_id: String::new(),
                }],
                &[if trae { "t1" } else { "b1" }.to_string()],
            );
        }

        /// 再塞一个健康 WB 池账号（t206 用：单账号冷却后仍需有候选）
        fn seed_healthy_extra_wb(&self, uid: &str) {
            self.state.wb_pool.sync_from_wb(
                &[super::super::pool::WbSyncAccount {
                    uid: uid.into(),
                    name: "acc2".into(),
                    token: "tk".into(),
                    domain: "d".into(),
                    enterprise_id: String::new(),
                    global_region: false,
                    credits: Some(10.0),
                    credits_expire_at: None,
                    credits_fetched_at: None,
                    needs_relogin: false,
                    group_id: String::new(),
                }],
                &[uid.to_string()],
            );
        }

        /// 往 Trae 池塞一个「健康但低于保留积分阈值」的账号（credits=10 <
        /// 默认阈值 50，且积分快照新鲜 → reserve 过滤生效；issue #237 归因测试用）
        fn seed_reserve_blocked_trae(&self) {
            // Fixture 直构 ApiPool::new()，reserve 阈值为内存默认 0（不过滤）；
            // 生产该值由 dispatch_policy.reserve_credits（默认 50）在启动/热应用时
            // 写入池——此处对齐默认 50，模拟「账号保持剩余积分」配置生效形态
            self.state.pool.set_reserve_credits(50.0);
            self.state.pool.sync_from_wb(
                &[super::super::pool::WbSyncAccount {
                    uid: "t1".into(),
                    name: "acc".into(),
                    token: "tk".into(),
                    domain: String::new(),
                    enterprise_id: String::new(),
                    global_region: false,
                    credits: Some(10.0),
                    credits_expire_at: None,
                    credits_fetched_at: Some(now_ts()),
                    needs_relogin: false,
                    group_id: String::new(),
                }],
                &["t1".to_string()],
            );
        }

        fn app_log_contains(&self, needle: &str) -> bool {
            let log_dir = self.dir.join("logs");
            let Ok(entries) = std::fs::read_dir(&log_dir) else {
                return false;
            };
            for e in entries.flatten() {
                if let Ok(text) = std::fs::read_to_string(e.path()) {
                    if text.contains(needle) {
                        return true;
                    }
                }
            }
            false
        }
    }

    fn policy_default() -> DispatchPolicy {
        DispatchPolicy::default()
    }

    // ---------- issue #90 修复③a：池前缀模型 id ----------

    /// split_pool_prefix：合法前缀解析（trim/大小写宽容）；未知池名、
    /// 空裸名、无前缀 → None（原样透传，不误吞斜杠模型名）。
    /// v3：custom 转正为合法前缀（锁池 Custom）
    #[test]
    fn t90_split_pool_prefix_parse() {
        assert_eq!(
            split_pool_prefix("trae/glm-5.3"),
            Some((TargetPool::Trae, "glm-5.3"))
        );
        assert_eq!(
            split_pool_prefix("Qoder/DeepSeek-Flash"),
            Some((TargetPool::Qoder, "DeepSeek-Flash"))
        );
        assert_eq!(
            split_pool_prefix(" buddy/ hy4 "),
            Some((TargetPool::Buddy, "hy4"))
        );
        // v3 决策 B：custom/ 前缀锁池转正
        assert_eq!(split_pool_prefix("custom/m1"), Some((TargetPool::Custom, "m1")));
        assert_eq!(split_pool_prefix("openai/gpt-4o"), None);
        assert_eq!(split_pool_prefix("trae/"), None);
        assert_eq!(split_pool_prefix("glm-5.3"), None);
    }

    /// 前缀锁定：默认策略 Buddy 优先，`trae/` 前缀强制 Trae 胜出、`buddy/` 维持
    /// Buddy；Resolved.model 均剥为裸名（执行路径按裸名解析目录）
    #[test]
    fn t90_prefix_locks_pool_over_policy() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve("trae/glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "glm-5.3");
        let r = f.resolve("buddy/glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.model, "glm-5.3");
    }

    /// 锁定池无该模型源/池耗尽 → NoHealthy(锁定池)，不回退其他池、不误报 Trae
    #[test]
    fn t90_prefix_unavailable_source_errors_locked_pool() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert!(matches!(
            f.resolve("qoder/glm-5.3").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Qoder, _)
        ));
    }

    /// v3：同名 custom + trae/buddy 多源全部健康 → 按统一调度规则落 Buddy
    /// （custom 尾部兜底位，不再 ⓪ 短路恒赢；替代原「custom 恒赢」断言）；
    /// `custom/xxx` 前缀锁池直达；`trae/xxx` 前缀不被 custom 劫持。
    /// 用 Priority 策略隔离 Smart 干扰（custom rate=0 免费在 Smart 下按设计可胜出，
    /// 该行为由 Smart 排序键语义保证，不属本用例断言范围）
    #[test]
    fn t90_prefix_lock_not_hijacked_by_same_name_custom() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let cm: super::super::custom_models::CustomModel = serde_json::from_value(json!({
            "name": "glm-5.3",
            "base_url": "https://custom.example.invalid",
            "enabled": true
        }))
        .unwrap();
        super::super::custom_models::upsert(&f.dir, cm).unwrap();
        // v3：裸名按统一调度规则 → Buddy（默认候选序 custom 尾部兜底）
        assert_eq!(f.resolve_no_session("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // custom/ 前缀锁池直达（v3 决策 B 转正）
        let r = f.resolve_no_session("custom/glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Custom);
        assert_eq!(r.model, "glm-5.3");
        // 前缀锁池不被劫持：显式点名 Trae 池服务
        let r = f.resolve_no_session("trae/glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "glm-5.3");
    }

    /// v3 P4：纯 custom 模型（无同名 trae/buddy/qoder 源）= 唯一源直达 Custom
    /// （主场景回归——自建中转等用法零行为变化）
    #[test]
    fn t91_custom_only_model_direct() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        super::super::custom_models::upsert(
            &f.dir,
            serde_json::from_value(json!({
                "name": "my-relay-model",
                "base_url": "https://relay.example.invalid",
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        let r = f.resolve_no_session("my-relay-model").unwrap();
        assert_eq!(r.pool, TargetPool::Custom);
        assert_eq!(r.model, "my-relay-model");
    }

    /// 纯 custom 模型（无同名 trae/buddy/qoder/codearts 源）不被 Trae 透传分支
    /// 截胡：custom 组非空时透传语义收窄（该模型不再默认认 Trae 源），Priority
    /// 策略下链内 custom 位健康即落 Custom——透传不截胡优先级
    #[test]
    fn t91_custom_only_model_priority_not_hijacked_by_trae() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "custom".into()];
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&p));
        f.seed_healthy(true); // Trae 池健康：透传源若不收窄则按链序优先截胡
        super::super::custom_models::upsert(
            &f.dir,
            serde_json::from_value(json!({
                "name": "my-relay-model",
                "base_url": "https://relay.example.invalid",
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        let r = f.resolve_no_session("my-relay-model").unwrap();
        assert_eq!(r.pool, TargetPool::Custom, "纯 custom 模型不得被 Trae 透传截胡");
        assert_eq!(r.model, "my-relay-model");
    }

    /// v3 P4：custom 组全熔断 + 多源 → 按候选序回退下一池（fallback_from=Custom）
    #[test]
    fn t91_custom_all_circuit_falls_back() {
        let mut p = policy_default();
        p.per_model.insert("glm-5.3".into(), vec!["custom".into(), "trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        let cm: super::super::custom_models::CustomModel = serde_json::from_value(json!({
            "name": "glm-5.3",
            "base_url": "https://custom.example.invalid",
            "enabled": true
        }))
        .unwrap();
        let list = super::super::custom_models::upsert(&f.dir, cm).unwrap();
        // 单条上游全熔断（组内任一未熔断即可用 → 记账唯一一条即整体不健康）
        super::super::custom_lb::note_circuit_failure(&list[0].id, super::super::custom_lb::FailKind::Server);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.fallback_from, Some(TargetPool::Custom));
        assert!(f.app_log_contains(
            "dispatch fallback: pool=custom->trae model=glm-5.3 preferred=custom actual=trae reason=no_healthy_account"
        ));
        super::super::custom_lb::clear_circuit(&list[0].id);
    }

    /// M-2：custom 白名单预检感知（正反对照）——Key 白名单排除组内全部健康条目
    /// 时预检判不健康走跨池 fallback（而非执行侧 pick_next 返回 None 才 503
    /// exhausted）；白名单条目健康时照常落 Custom。
    /// seed_key 须在首次 resolve 之前调用（constraints_for 经 KEYS_STATE 首读固化
    /// 内存副本）；CustomModel 显式唯一 id 隔离进程级全局熔断表
    #[test]
    fn t91_custom_whitelist_excluded_falls_back() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        // 绑定 custom + 白名单仅含 cm-whitelist0001（bind Key → pool_constraints
        // 旧语义生效）；两条 custom 均显式唯一 id
        f.seed_key("k-cw", "custom", &["cm-whitelist0001"]);
        let cm1: super::super::custom_models::CustomModel = serde_json::from_value(json!({
            "id": "cm-whitelist0001",
            "name": "glm-5.3",
            "base_url": "https://custom-a.example.invalid",
            "enabled": true
        }))
        .unwrap();
        let cm2: super::super::custom_models::CustomModel = serde_json::from_value(json!({
            "id": "cm-excluded00001",
            "name": "glm-5.3",
            "base_url": "https://custom-b.example.invalid",
            "enabled": true
        }))
        .unwrap();
        super::super::custom_models::upsert(&f.dir, cm1).unwrap();
        super::super::custom_models::upsert(&f.dir, cm2).unwrap();

        // 反对照：白名单条目熔断 → 组内全部健康条目被白名单排除 → 预检不健康
        // → 落 Trae（fallback_from=Custom），而非留到执行侧 503。
        // 用 Auth 类 600s 长窗记账（pool_health 仅判 circuit_open，不分类别）：
        // Server 类基准窗仅 30s，全量并行跑时 constraints_for 可能在 KEYS_STATE
        // 锁上被其他测试的 vault 加密操作阻塞超 30s，窗口过期会假失败
        super::super::custom_lb::note_circuit_failure(
            "cm-whitelist0001",
            super::super::custom_lb::FailKind::Auth,
        );
        let r = f.resolve_key("glm-5.3", "k-cw").unwrap();
        assert_eq!(r.pool, TargetPool::Trae, "白名单排除全部健康条目须走跨池回退");
        assert_eq!(r.fallback_from, Some(TargetPool::Custom));
        assert!(f.app_log_contains(
            // docker 增强格式（issue #90 F-80）：fallback 日志带 pool= 与 actual= 上下文
            "dispatch fallback: pool=custom->trae model=glm-5.3 preferred=custom actual=trae reason=no_healthy_account"
        ));

        // 正对照：白名单条目熔断清除 → 预检健康 → 照常落 Custom
        super::super::custom_lb::clear_circuit("cm-whitelist0001");
        let r = f.resolve_key("glm-5.3", "k-cw").unwrap();
        assert_eq!(r.pool, TargetPool::Custom, "白名单内条目健康时正常命中 custom");
        super::super::custom_lb::clear_circuit("cm-whitelist0001");
    }

    /// v3 P4：custom/xxx 前缀锁池 + 组全熔断 → NoHealthy(Custom) 显式报错
    /// 不跨池回退（单池候选语义）
    #[test]
    fn t91_custom_prefix_lock_errors_when_exhausted() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let cm: super::super::custom_models::CustomModel = serde_json::from_value(json!({
            "name": "glm-5.3",
            "base_url": "https://custom.example.invalid",
            "enabled": true
        }))
        .unwrap();
        let list = super::super::custom_models::upsert(&f.dir, cm).unwrap();
        super::super::custom_lb::note_circuit_failure(&list[0].id, super::super::custom_lb::FailKind::Server);
        assert!(matches!(
            f.resolve_no_session("custom/glm-5.3").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Custom, _)
        ));
        super::super::custom_lb::clear_circuit(&list[0].id);
    }

    /// v3 决策 C：Key 绑定 custom + 同名多源 → 落 custom（绑定优先）
    #[test]
    fn t91_bind_custom_prefers_custom() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        super::super::custom_models::upsert(
            &f.dir,
            serde_json::from_value(json!({
                "name": "glm-5.3",
                "base_url": "https://custom.example.invalid",
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        f.seed_key("k-custom", "custom", &[]);
        assert_eq!(f.resolve_key("glm-5.3", "k-custom").unwrap().pool, TargetPool::Custom);
    }

    /// v3 P4：per_model 数组写 "custom"（任意位置）→ 校验放行且生效
    #[test]
    fn t91_per_model_custom_position() {
        let mut p = policy_default();
        p.per_model.insert("glm-5.3".into(), vec!["custom".into(), "buddy".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        super::super::custom_models::upsert(
            &f.dir,
            serde_json::from_value(json!({
                "name": "glm-5.3",
                "base_url": "https://custom.example.invalid",
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(f.resolve_no_session("glm-5.3").unwrap().pool, TargetPool::Custom);
        // load_policy 防御过滤后 custom 条目保留（不再被 parse=None 过滤丢弃）
        let loaded = load_policy(&f.dir);
        assert_eq!(
            loaded.per_model.get("glm-5.3").map(|v| v.join(",")),
            Some("custom,buddy".to_string())
        );
    }

    /// v3 §7.4：Smart 重排四池——custom rate=0（免费）+ trae 同名（rate 未声明）
    /// → Smart 按倍率键 custom 胜出（无 per_model/priority 显式覆盖时）
    #[test]
    fn t91_smart_free_custom_wins_over_trae() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        super::super::custom_models::upsert(
            &f.dir,
            serde_json::from_value(json!({
                "name": "glm-5.3",
                "base_url": "https://custom.example.invalid",
                "enabled": true,
                "rate": 0.0
            }))
            .unwrap(),
        )
        .unwrap();
        // 默认 Smart 策略：可用源 = trae + custom ≥2 → 重排生效；
        // custom rate=0（免费）< trae 未声明（f64::MAX 后置）→ custom 胜出
        assert_eq!(f.resolve_no_session("glm-5.3").unwrap().pool, TargetPool::Custom);
    }

    /// v3 §7.4：同名双源 trae 不健康（池空 = 无健康账号）→ 序回退落 custom
    /// （per_model ["trae","custom"] 显式序；fallback 管线复用）
    #[test]
    fn t91_trae_unhealthy_falls_back_custom() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.per_model.insert("glm-5.3".into(), vec!["trae".into(), "custom".into()]);
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&p));
        // 不 seed trae 池（空池 = 无健康账号）；custom 组健康
        super::super::custom_models::upsert(
            &f.dir,
            serde_json::from_value(json!({
                "name": "glm-5.3",
                "base_url": "https://custom.example.invalid",
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Custom);
        assert_eq!(r.fallback_from, Some(TargetPool::Trae));
    }

    /// 覆写 Buddy 目录为仅含 `keep` 的显式条目（builtin_rev 拉平退出内置重建）：
    /// fixture 的 wb_model_catalog 写入缺 builtin_rev 会被 wb_catalog::load 重建为
    /// 内置 15 模型（含 glm-5.3/kimi-k3），无法构造「基名不在 Buddy 目录」的
    /// Trae-only 前提（issue #31 T3.1 测试专用）
    fn catalog_only(dir: &Path, keep: &str) {
        crate::store::db(dir)
            .kv_set(
                "wb_model_catalog",
                &json!({
                    "models": [{"id": keep, "display": keep, "context_length": 128000,
                                "max_tokens": 64000, "supports_image": false,
                                "supported_efforts": ["low","medium","high"], "rate": 0.5}],
                    "builtin_rev": super::super::wb_catalog::BUILTIN_REV
                }),
            )
            .unwrap();
    }

    // ---------- v4 nodes 节点链 ----------

    /// v4：节点链解析——池名/auto/大小写/空白宽容，非法值剔除
    #[test]
    fn tv4_parse_chain_nodes() {
        assert_eq!(
            parse_chain(&[
                "trae".into(),
                "AUTO".into(),
                "bogus".into(),
                " qoder ".into(),
                "".into(),
            ]),
            vec![
                ChainNode::Pool(TargetPool::Trae),
                ChainNode::Auto,
                ChainNode::Pool(TargetPool::Qoder)
            ]
        );
    }

    /// v4 存量映射（四种）：smart→[auto]（priority 仅作 auto 内并列回退序）；
    /// priority→priority 数组即链；fallback=false→仅首节点；per_model 原样作为链。
    /// 另锁定区分：「旧 JSON 无 nodes（走存量映射）」vs「显式空链（≡[auto]，覆盖映射）」
    #[test]
    fn tv4_legacy_policy_mapping_and_empty_chain() {
        // 旧 smart：链 = [auto]
        let mut p = policy_default();
        p.priority = vec!["trae".into(), "buddy".into()];
        assert_eq!(effective_chain_nodes(&p, "m"), vec![ChainNode::Auto]);
        // 旧 priority：priority 数组即链
        p.strategy = DispatchStrategy::Priority;
        assert_eq!(
            effective_chain_nodes(&p, "m"),
            vec![
                ChainNode::Pool(TargetPool::Trae),
                ChainNode::Pool(TargetPool::Buddy)
            ]
        );
        // 旧 fallback=false：仅首节点
        p.fallback = false;
        assert_eq!(
            effective_chain_nodes(&p, "m"),
            vec![ChainNode::Pool(TargetPool::Trae)]
        );
        // 显式空模型级链也命中并等价 [auto]，不回落全局 priority 链
        p.nodes = None;
        p.per_model.insert("empty".into(), vec![]);
        assert_eq!(effective_chain_nodes(&p, "empty"), vec![ChainNode::Auto]);
        p.per_model.remove("empty");
        // per_model 原样作为链（含 auto，严格保序），优先于全局
        p.fallback = true;
        p.per_model
            .insert("m".into(), vec!["custom".into(), "auto".into(), "trae".into()]);
        assert_eq!(
            effective_chain_nodes(&p, "m"),
            vec![
                ChainNode::Pool(TargetPool::Custom),
                ChainNode::Auto,
                ChainNode::Pool(TargetPool::Trae)
            ]
        );
        // 显式空链 ≡ [auto]（即便旧字段为 priority 模式也不再按 priority 数组）
        p.per_model.clear();
        p.nodes = Some(vec![]);
        assert_eq!(effective_chain_nodes(&p, "m"), vec![ChainNode::Auto]);
        // 缺省（None）仍走存量映射
        p.nodes = None;
        assert_eq!(
            effective_chain_nodes(&p, "m"),
            vec![
                ChainNode::Pool(TargetPool::Trae),
                ChainNode::Pool(TargetPool::Buddy)
            ]
        );
    }

    /// v4：auto 展开合并去重（纯函数）——显式节点保位、链上已出现池不被 auto
    /// 重复、重复显式节点首现保留、多个 auto 时后位只补前位未覆盖部分
    #[test]
    fn tv4_merge_chain_order_dedup() {
        use ChainNode::{Auto, Pool};
        assert_eq!(
            merge_chain_order(
                &[Pool(TargetPool::Trae), Auto, Pool(TargetPool::Trae)],
                &[TargetPool::Buddy, TargetPool::Trae, TargetPool::Qoder]
            ),
            vec![TargetPool::Trae, TargetPool::Buddy, TargetPool::Qoder]
        );
        // auto 后的显式节点仍保位，不能被 auto 提前消费
        assert_eq!(
            merge_chain_order(
                &[Auto, Pool(TargetPool::Trae)],
                &[TargetPool::Trae, TargetPool::Buddy]
            ),
            vec![TargetPool::Buddy, TargetPool::Trae]
        );
        assert_eq!(
            merge_chain_order(&[Auto, Auto], &[TargetPool::Buddy, TargetPool::Qoder]),
            vec![TargetPool::Buddy, TargetPool::Qoder]
        );
        assert_eq!(
            merge_chain_order(&[], &[TargetPool::Buddy]),
            Vec::<TargetPool>::new()
        );
    }

    /// v4：显式链严格按链序选池且不再补尾——链上仅 Trae 时 Buddy 健康也不
    /// 参与胜出与移交（旧实现按 POOL_FIXED_ORDER 尾补会回退 Buddy）
    #[test]
    fn tv4_explicit_chain_no_tail_append() {
        let mut p = policy_default();
        p.nodes = Some(vec!["trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false); // Buddy 健康但在链外
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert!(r.fallback_chain.is_empty(), "链外池不得补尾进移交链");
        // 链上节点不可用：不回退链外 Buddy，显式报错
        let f2 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f2.seed_healthy(false); // 仅 Buddy 健康
        assert!(matches!(
            f2.resolve_no_session("glm-5.3").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Trae, _)
        ));
    }

    /// v4：显式链胜出后，链上后续健康节点按链序构成执行期移交链
    #[test]
    fn tv4_explicit_chain_transfer_order() {
        let mut p = policy_default();
        p.nodes = Some(vec!["trae".into(), "buddy".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(
            r.fallback_chain.iter().map(|c| c.pool).collect::<Vec<_>>(),
            vec![TargetPool::Buddy]
        );
    }

    /// v4：auto 原位展开——显式节点保位，其余池按 smart 序在 auto 位置兜底；
    /// 胜出池与移交链同序、不重复链上已出现节点
    #[test]
    fn tv4_auto_expands_rest_after_explicit_node() {
        let mut p = policy_default();
        p.nodes = Some(vec!["trae".into(), "auto".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae, "显式 trae 节点先取");
        assert_eq!(
            r.fallback_chain.iter().map(|c| c.pool).collect::<Vec<_>>(),
            vec![TargetPool::Buddy],
            "auto 兜底 Buddy 进移交链"
        );
        // auto 展开含 smart 序：Trae 声明倍率 0.3 < Buddy 0.5 → [auto] 首选 Trae
        let mut p2 = policy_default();
        p2.nodes = Some(vec!["auto".into()]);
        let f2 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p2));
        crate::store::db(&f2.dir)
            .kv_set("api_models", &json!([{"id": "glm-5.3", "label": "glm-5.3", "rate": 0.3}]))
            .unwrap();
        f2.seed_healthy(true);
        f2.seed_healthy(false);
        let r2 = f2.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r2.pool, TargetPool::Trae, "auto 内 smart 序应让低倍率 Trae 先");
        assert_eq!(
            r2.fallback_chain.iter().map(|c| c.pool).collect::<Vec<_>>(),
            vec![TargetPool::Buddy]
        );
    }

    /// v4：per_model 命中严格按链（issue #239）——不 smart 重排、不补尾；
    /// 链内 auto 亦按原位兜底（模型级链不特判）
    #[test]
    fn tv4_per_model_strict_chain() {
        // per_model 点 trae：即便 Buddy 倍率 0.5 更低（smart 本会选 Buddy）也严格 Trae
        let mut p = policy_default();
        p.per_model.insert("glm-5.3".into(), vec!["trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert!(r.fallback_chain.is_empty(), "per_model 单节点链不得补尾");
        // per_model 链内 auto 按 smart 序兜底（Buddy 倍率 0.5 先于 Trae 未声明）
        let mut p2 = policy_default();
        p2.per_model.insert("glm-5.3".into(), vec!["auto".into()]);
        let f2 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p2));
        f2.seed_healthy(true);
        f2.seed_healthy(false);
        assert_eq!(
            f2.resolve_no_session("glm-5.3").unwrap().pool,
            TargetPool::Buddy
        );
    }

    /// v4：显式空链 ≡ [auto]——落池与移交链同缺省 smart 序（旧 priority 字段不生效）
    #[test]
    fn tv4_explicit_empty_chain_equiv_auto() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        p.nodes = Some(vec![]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy, "[auto] smart 序：Buddy 倍率先于 Trae 未声明");
        assert_eq!(
            r.fallback_chain.iter().map(|c| c.pool).collect::<Vec<_>>(),
            vec![TargetPool::Trae]
        );
    }

    /// v4：粘性池必须属于当前有效链——改链移除 Buddy 后，TTL 内旧粘性不得复活
    #[test]
    fn tv4_sticky_outside_chain_not_resurrected() {
        let mut p = policy_default();
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        // 第一轮：默认策略落 Buddy 并写粘性
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // 用户保存新链 [trae]（Buddy 已移除）
        p.nodes = Some(vec!["trae".into()]);
        crate::store::db(&f.dir).kv_set("dispatch_policy", &p).unwrap();
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae, "粘性 Buddy 不得越链复活");
    }

    /// v4：存量 priority + fallback=false → 仅首节点（链上第二节点不得接管）
    #[test]
    fn tv4_priority_fallback_disabled_first_node_only() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        p.fallback = false;
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(false); // 仅 Buddy（第二节点）健康
        assert!(matches!(
            f.resolve_no_session("glm-5.3").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Trae, _)
        ));
    }

    /// v4：load_policy 规范化——nodes 非法值剔除、auto 保留（大小写归一）；
    /// per_model 值保留 auto；显式空链保持 Some(vec![])、缺省保持 None
    #[test]
    fn tv4_policy_load_normalizes_nodes() {
        let dir = std::env::temp_dir().join(format!("twa_nodes_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        crate::store::db(&dir)
            .kv_set(
                "dispatch_policy",
                &json!({"nodes": ["trae", "bogus", "", "AUTO"], "per_model": {"m": [" AUTO ", "wb", "Trae"], "empty": []}}),
            )
            .unwrap();
        super::super::config_cache::invalidate(&dir, "dispatch_policy");
        let p = load_policy(&dir);
        assert_eq!(p.nodes, Some(vec!["trae".to_string(), "auto".to_string()]));
        assert_eq!(p.per_model.get("m").map(|v| v.join(",")), Some("auto,trae".to_string()));
        assert_eq!(p.per_model.get("empty"), Some(&vec![]));
        // 显式空链/缺省保持可区分（语义上均 ≡ [auto]，但存储形态不互写）
        crate::store::db(&dir).kv_set("dispatch_policy", &json!({"nodes": []})).unwrap();
        super::super::config_cache::invalidate(&dir, "dispatch_policy");
        assert_eq!(load_policy(&dir).nodes, Some(vec![]));
        crate::store::db(&dir).kv_set("dispatch_policy", &json!({"priority": ["trae"]})).unwrap();
        super::super::config_cache::invalidate(&dir, "dispatch_policy");
        assert_eq!(load_policy(&dir).nodes, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v4 复核补缺：Key 绑定优先于 nodes；绑定池无该模型源时按既有语义
    /// 使用唯一可用源，不被全局链重排。
    #[test]
    fn tv4_key_binding_precedes_nodes() {
        let mut p = policy_default();
        p.nodes = Some(vec!["trae".into(), "buddy".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        f.seed_key("k-nodes-bind", "buddy", &["b1"]);
        let bound = f.resolve_key("glm-5.3", "k-nodes-bind").unwrap();
        assert_eq!(bound.pool, TargetPool::Buddy);
        assert_eq!(
            bound.fallback_chain.iter().map(|c| c.pool).collect::<Vec<_>>(),
            vec![TargetPool::Trae],
        );
        // 绑定 Buddy 但目录无 Buddy 源：按既有「偏好非硬限制」语义使用 Trae。
        let f2 = fixture(&["glm-5.3"], None, Some(&p));
        f2.seed_healthy(true);
        f2.seed_key("k-nodes-no-source", "buddy", &[]);
        assert_eq!(f2.resolve_key("glm-5.3", "k-nodes-no-source").unwrap().pool, TargetPool::Trae);
    }

    /// v4 复核补缺：auto 后的显式节点保位，auto 不得提前消费它。
    /// Qoder 源未提供时只断言 Trae 在 Buddy 之后的移交位置。
    #[test]
    fn tv4_auto_before_explicit_node_preserves_position() {
        let mut p = policy_default();
        p.nodes = Some(vec!["auto".into(), "trae".into(), "qoder".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve_no_session("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // 模拟执行期移交：Buddy 耗尽后，显式 Trae 先于 Qoder。
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.fallback_chain.iter().map(|c| c.pool).collect::<Vec<_>>(), vec![TargetPool::Trae]);
    }

    // ---------- 维度一：优先级 ----------

    /// 默认策略 ["buddy","trae"] + 双源 + 双池健康 → Buddy（与现状一致 §9.1）
    #[test]
    fn t01_default_policy_dual_source_healthy_goes_buddy() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.model, "glm-5.3");
        assert!(r.fallback_from.is_none());
    }

    /// 策略 ["trae","buddy"] + 双源健康 → Trae（priority 模式验证）
    #[test]
    fn t02_trae_first_policy_goes_trae() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Trae);
    }

    /// per_model 覆盖优先于全局 priority
    #[test]
    fn t03_per_model_override_beats_priority() {
        let mut p = policy_default();
        p.priority = vec!["trae".into(), "buddy".into()];
        p.per_model.insert("glm-5.3".into(), vec!["buddy".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
    }

    /// per_model 键大小写归一（canonical_id）匹配
    #[test]
    fn t04_per_model_key_canonicalized() {
        let mut p = policy_default();
        p.priority = vec!["trae".into(), "buddy".into()];
        p.per_model.insert("GLM-5.3".into(), vec!["buddy".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("GLM-5.3").unwrap().pool, TargetPool::Buddy);
    }

    // ---------- 维度二：模型源 ----------

    /// 仅 Buddy 源（hy4）→ Buddy
    #[test]
    fn t05_buddy_only_model_goes_buddy() {
        let f = fixture(&["glm-5.3"], Some(&["hy4", "glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false);
        let r = f.resolve("hy4").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
    }

    /// 仅 Trae 源（Doubao-Seed-Evolving 不在 WB 目录）→ Trae 透传
    #[test]
    fn t06_trae_only_model_goes_trae() {
        let f = fixture(&["Doubao-Seed-Evolving"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        let r = f.resolve("Doubao-Seed-Evolving").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "Doubao-Seed-Evolving");
        assert!(r.effort_hint.is_none());
    }

    /// 不属于任何目录的未知模型 → Trae 透传（现状语义：未命中 WB 目录走 SOLO）
    #[test]
    fn t07_unknown_model_passthrough_trae() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        let r = f.resolve("my-custom-model").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "my-custom-model");
    }

    // ---------- 维度三：池状态 ----------

    /// 双源 + Buddy 池耗尽 → 跨池回退 Trae + fallback_from 记录
    #[test]
    fn t08_dual_buddy_exhausted_falls_back_trae() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        // wb_pool 空 = 无健康账号
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.fallback_from, Some(TargetPool::Buddy));
        // 审查修复：回退日志补 `pool=preferred->actual` 上下文（issue #90 F-80）
        assert!(f.app_log_contains(
            "dispatch fallback: pool=buddy->trae model=glm-5.3 preferred=buddy actual=trae reason=no_healthy_account"
        ));
    }

    /// 双源 + Trae 池耗尽（priority 模式 trae 优先）→ 回退 Buddy
    #[test]
    fn t09_dual_trae_exhausted_falls_back_buddy() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(false);
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.fallback_from, Some(TargetPool::Trae));
    }

    /// issue #237：Trae 池账号全部低于「账号保持剩余积分」阈值（快照新鲜）→
    /// Trae 预检单独归因 credit_reserve，回退 Buddy；回退日志携带 credit_reserve
    /// （此前归因 no_healthy_account，用户对着健康账号排冷却/禁用白查）
    #[test]
    fn t237_trae_reserve_blocked_falls_back_buddy() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_reserve_blocked_trae();
        f.seed_healthy(false);
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.fallback_from, Some(TargetPool::Trae));
        assert!(
            f.app_log_contains("reason=credit_reserve"),
            "跨池回退日志应携带 credit_reserve 归因"
        );
    }

    /// issue #237：「关了 WB 也不行」的代码级实证——Trae 被保留积分整池排除 +
    /// wb_enabled=false（Buddy 源剔除）→ 无可回退目标，NoHealthy 显式报错，
    /// 逐池归因携带 credit_reserve（排障方向 = 调低阈值或补积分）
    #[test]
    fn t237_trae_reserve_blocked_wb_disabled_no_healthy_with_attribution() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_reserve_blocked_trae();
        f.set_wb_enabled(false);
        assert!(
            matches!(
                f.resolve("glm-5.3").unwrap_err(),
                DispatchError::NoHealthy(TargetPool::Trae, Some(ref reasons))
                    if reasons.contains("trae=credit_reserve")
            ),
            "NoHealthy 应携带 trae=credit_reserve 归因"
        );
    }

    /// 粘性日志 bind 感知（审查 Low 回归）：绑定 Key 的粘性命中绑定池是正确
    /// 语义——生效序以绑定池为先，不得按全局策略序误报「落池(粘性)」；匿名
    /// 会话粘性命中 ≠ 全局策略首选时仍应落日志（正面对照）
    #[test]
    fn t237_sticky_hit_bound_key_no_misleading_log() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        f.seed_key("k1", "trae", &[]);
        // 首轮：绑定序 [trae, buddy] → Trae，写粘性
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);
        // 同会话再解析：粘性命中 Trae（= 绑定池）。全局策略首选是 Buddy，
        // 修复前按全局策略序计算首选 → 每次粘性命中都落误导日志
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);
        assert!(
            !f.app_log_contains("落池(粘性)"),
            "绑定 Key 粘性命中绑定池不应落「落池(粘性)」误导日志"
        );
        // 正面对照（独立夹具，对齐 t17 流程）：Buddy 先服务并粘性，策略热改为
        // trae 优先后同会话粘性命中 Buddy ≠ 新策略首选 Trae → 落日志
        // （可观测性本体不受 bind 修复影响）
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["trae".into(), "buddy".into()];
        let f2 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), None);
        f2.seed_healthy(true);
        f2.seed_healthy(false);
        assert_eq!(f2.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        crate::store::db(&f2.dir).kv_set("dispatch_policy", &p).unwrap();
        super::super::config_cache::invalidate(&f2.dir, "dispatch_policy");
        assert_eq!(f2.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // [SCHED] 行经 ApiLogger 异步批量落盘（100ms 周期），app_log_contains
        // 直读文件与 flusher 存在竞态——轮询等待落盘后再断言
        let mut logged = false;
        for _ in 0..20 {
            // needle 避开 " pool=" 锚字面量——sanitize_log_value 会把值内 " pool="
            // 的前导空格替换为 ZWSP（B-7/M-3），含该锚的 needle 永远匹配不上
            if f2.app_log_contains("落池(粘性)") && f2.app_log_contains("pool=buddy") {
                logged = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            logged,
            "匿名会话粘性命中 ≠ 策略首选应落「落池(粘性)」日志"
        );
    }

    /// issue #237 归因扩展（审查 Low）：Qoder 池非免费口径下账号级状态健康但
    /// 被保留积分阈值整池排除 → 单独归因 CreditReserve；免费豁免口径
    /// （skip_credit_filters=true）积分过滤被跳过，账号照常可选
    #[test]
    fn t237_qoder_reserve_blocked_attribution() {
        let f = fixture(&[], None, None);
        f.state
            .qoder_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // 对齐生产默认保留阈值 50（启动/热应用时写入全部池）
        f.state.qoder_pool.set_reserve_credits(50.0);
        f.state.qoder_pool.sync_from_qoder(
            &[super::super::pool::QoderSyncAccount {
                uid: "q1".into(),
                name: "qacc".into(),
                group_id: String::new(),
                access_token: "tk".into(),
                machine_id: String::new(),
                needs_relogin: false,
                credits: Some(10.0),
                credits_expire_at: None,
                credits_fetched_at: Some(now_ts()),
            }],
            &["q1".to_string()],
        );
        let sources = ModelSources {
            buddy: None,
            buddy_intl_only: false,
            buddy_in_both: false,
            trae: false,
            trae_final: ("m".into(), None, false),
            qoder: Some("qmodel".into()),
            codearts: None,
            custom: Vec::new(),
        };
        let reason = pool_health(&f.state, TargetPool::Qoder, &sources, true, None)
            .expect_err("积分维度整池排除应判不健康");
        assert_eq!(
            reason,
            FallbackReason::CreditReserve,
            "10 ≤ 保留阈值 50（快照新鲜）应归因 credit_reserve，不是 no_healthy_account"
        );
        // 免费豁免口径：积分过滤被跳过 → 账号可选（归因分支不会被免费模型误触）
        assert!(f.state.qoder_pool.has_selectable_in(None, true));
    }

    /// issue #237 归因扩展（审查 Low）：CodeArts 池零积分账号整池排除
    /// （软冷却未触发）→ 单独归因 CreditReserve；软冷却优先级不变（t47 已覆盖）
    #[test]
    fn t237_codearts_zero_credit_attribution() {
        let f = fixture(&[], None, None);
        f.state
            .codearts_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        f.state.codearts_pool.sync_from_codearts(
            &[super::super::pool::CodeartsSyncAccount {
                uid: "ca-1".into(),
                name: "ca-acc".into(),
                enabled: true,
                credits: Some(0.0),
                credits_expire_at: None,
                credits_fetched_at: None,
            }],
            &["ca-1".to_string()],
        );
        let sources = ModelSources {
            buddy: None,
            buddy_intl_only: false,
            buddy_in_both: false,
            trae: false,
            trae_final: ("m".into(), None, false),
            qoder: None,
            codearts: Some("camodel".into()),
            custom: Vec::new(),
        };
        let reason = pool_health(&f.state, TargetPool::CodeArts, &sources, true, None)
            .expect_err("零积分整池排除应判不健康");
        assert_eq!(
            reason,
            FallbackReason::CreditReserve,
            "零积分（无条件过滤）应归因 credit_reserve，不是 no_healthy_account"
        );
    }

    /// 双源 + wb_enabled=false → Buddy 源剔除，走 Trae
    #[test]
    fn t10_dual_wb_disabled_goes_trae() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.set_wb_enabled(false);
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert!(r.fallback_from.is_none(), "源剔除不算回退");
    }

    /// 仅 Buddy 源 + wb_enabled=false → 显式报错（保持 wb_upstream_disabled 语义）
    #[test]
    fn t11_buddy_only_wb_disabled_errors() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.set_wb_enabled(false);
        assert_eq!(f.resolve("hy4").unwrap_err(), DispatchError::WbDisabled);
    }

    /// 仅 Buddy 源 + Buddy 池耗尽 → 503 语义（NoHealthy），不跨池回退
    #[test]
    fn t12_buddy_only_exhausted_errors() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true); // Trae 池健康但非双源，不得回退
        assert!(matches!(
            f.resolve("hy4").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Buddy, _)
        ));
    }

    /// 仅 Buddy 源 + 模型级冷却 → 429 语义（ModelCooling）
    #[test]
    fn t13_buddy_only_model_cooldown_errors() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(false);
        super::super::wb_route::note_model_failure(
            &super::super::wb_route::WbView::wb(f.state.clone()),
            "hy4",
        );
        assert!(matches!(
            f.resolve("hy4").unwrap_err(),
            DispatchError::ModelCooling(TargetPool::Buddy, _)
        ));
    }

    /// 双源 + Buddy 模型级冷却 → 跨池回退 Trae（reason=model_cooldown）
    #[test]
    fn t14_dual_model_cooldown_falls_back_trae() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        super::super::wb_route::note_model_failure(
            &super::super::wb_route::WbView::wb(f.state.clone()),
            "glm-5.3",
        );
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert!(f.app_log_contains("reason=model_cooldown"));
    }

    /// issue #206：账号×模型维度冷却——部分账号对某模型 429 冷却时，
    /// pool_health 对该模型仍判定健康（其他账号可用），不误报 NoHealthyAccount；
    /// 全部账号对该模型冷却时才 NoHealthy。账号级 until 不再被 429 钉死
    #[test]
    fn t206_pool_health_account_model_cooldown() {
        let f = fixture(&[], Some(&["kimi", "deepseek"]), None);
        f.seed_healthy(false); // buddy 池健康账号 b1
        f.seed_healthy_extra_wb("b2"); // 第二个健康账号（单账号冷却后仍有候选）
        let view = super::super::wb_route::WbView::wb(f.state.clone());
        let mk_sources = |m: &str| ModelSources {
            buddy: Some((m.to_string(), None)),
            buddy_intl_only: false,
            buddy_in_both: false,
            trae: false,
            trae_final: (m.to_string(), None, false),
            qoder: None,
            codearts: None,
            custom: Vec::new(),
        };
        let sources = mk_sources("kimi");

        // 无冷却：健康
        assert!(pool_health(&f.state, TargetPool::Buddy, &sources, true, None).is_ok());

        // 单账号对 kimi 429 冷却：仍有其他可用账号 → 健康（核心修复点）
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        super::super::wb_route::note_account_model_cooldown(&view, "b1", "kimi", now + 3600);
        assert!(
            pool_health(&f.state, TargetPool::Buddy, &sources, true, None).is_ok(),
            "单账号×模型冷却不得导致全池 NoHealthy（issue #206）"
        );

        // 全部账号对 kimi 冷却 → NoHealthyAccount（该模型维度确实无号可用）
        super::super::wb_route::note_account_model_cooldown(&view, "b1", "kimi", now + 7200);
        super::super::wb_route::note_account_model_cooldown(&view, "b2", "kimi", now + 7200);
        assert_eq!(
            pool_health(&f.state, TargetPool::Buddy, &sources, true, None).unwrap_err(),
            FallbackReason::NoHealthyAccount
        );

        // 换模型 deepseek：冷却表按模型隔离 → 健康
        let sources_ds = mk_sources("deepseek");
        assert!(
            pool_health(&f.state, TargetPool::Buddy, &sources_ds, true, None).is_ok(),
            "kimi 全冷却不得波及 deepseek（issue #206 主诉）"
        );
    }

    /// 仅 Trae 源 + Trae 池耗尽 → 503 语义
    #[test]
    fn t15_trae_only_exhausted_errors() {
        let f = fixture(&["Doubao-Seed-Evolving"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(false); // Buddy 池健康但非双源
        assert!(matches!(
            f.resolve("Doubao-Seed-Evolving").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Trae, _)
        ));
    }

    /// fallback=false + 双源 + 首选池耗尽 → 不回退，显式报错
    #[test]
    fn t16_fallback_disabled_no_cross_pool() {
        let mut p = policy_default();
        p.fallback = false;
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true); // Trae 池健康，但 fallback 关闭
        assert!(matches!(
            f.resolve("glm-5.3").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Buddy, _)
        ));
    }

    // ---------- 会话池粘性（§4.4） ----------

    /// 粘性命中：上一轮 Buddy 服务成功后，链内重排为 trae 优先仍在 TTL 内沿用
    /// Buddy（v4：粘性池只要仍属于当前有效链就允许沿用）
    #[test]
    fn t17_pool_sticky_overrides_policy() {
        let mut p = policy_default();
        p.nodes = Some(vec!["buddy".into(), "trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        // 第一轮：显式链 → Buddy，写入粘性
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // 策略热改为链内 trae 优先（Buddy 仍在链上）
        p.nodes = Some(vec!["trae".into(), "buddy".into()]);
        crate::store::db(&f.dir).kv_set("dispatch_policy", &p).unwrap();
        // 批次 A：绕过 save_policy 的 kv 直写需手动失效缓存（与生产写路径语义对齐）
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        // 同一会话（消息指纹相同）→ 沿用 Buddy
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
    }

    /// 粘性池不可用（Buddy 耗尽）→ 实时回退，不卡死在粘性池
    #[test]
    fn t18_sticky_pool_unavailable_falls_back() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // Buddy 池清空（模拟全冷却）：注入冷却使账号不可选
        f.state.wb_pool.note_error("b1", super::super::ErrKind::SessionDead);
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.fallback_from, Some(TargetPool::Buddy));
    }

    /// 不同会话不共享粘性：B 会话按新链走 Trae，A 会话的 Buddy 粘性只作用于 A
    #[test]
    fn t19_sticky_is_per_session() {
        let mut p = policy_default();
        p.nodes = Some(vec!["buddy".into(), "trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        // 会话 A（带 conversation_id）→ Buddy 并粘性
        let a = resolve_target(
            &f.state,
            "glm-5.3",
            &json!({"model": "glm-5.3", "conversation_id": "sessA", "messages": []}),
            None,
            false,
        )
        .unwrap();
        assert_eq!(a.pool, TargetPool::Buddy);
        // 会话 B（不同 conversation_id）：链内重排 trae 优先后走 Trae，未被 A 的
        // Buddy 粘性污染；会话 A 的 Buddy 仍在链上，故继续沿用
        p.nodes = Some(vec!["trae".into(), "buddy".into()]);
        crate::store::db(&f.dir).kv_set("dispatch_policy", &p).unwrap();
        // 批次 A：kv 直写后失效策略缓存（见 t17 注释）
        super::super::config_cache::invalidate(&f.dir, "dispatch_policy");
        let b = resolve_target(
            &f.state,
            "glm-5.3",
            &json!({"model": "glm-5.3", "conversation_id": "sessB", "messages": []}),
            None,
            false,
        )
        .unwrap();
        assert_eq!(b.pool, TargetPool::Trae);
        // 会话 A 仍然粘 Buddy
        let a2 = resolve_target(
            &f.state,
            "glm-5.3",
            &json!({"model": "glm-5.3", "conversation_id": "sessA", "messages": []}),
            None,
            false,
        )
        .unwrap();
        assert_eq!(a2.pool, TargetPool::Buddy);
    }

    /// 空消息体（无会话键）→ 不粘性，每请求按策略判定
    #[test]
    fn t20_no_session_key_no_sticky() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r1 = resolve_target(&f.state, "glm-5.3", &json!({"model": "glm-5.3"}), None, false).unwrap();
        assert_eq!(r1.pool, TargetPool::Buddy);
        // 粘性表为空
        assert!(f.state.pool_sticky.lock().unwrap().is_empty());
    }

    // ---------- 阶段 2 审查修复：Intl 专属模型源判定 ----------

    /// Intl 专属 id（仅 builtin_buddy_ai 目录，CN 目录无）：折入 buddy 源后路由
    /// buddy-ai 池；原实现 buddy_hit=None 落 Trae 透传语义被误路由 Trae 上游。
    /// 同时固化：Buddy(CN) 池不得服务 Intl 专属模型（available 门控）；
    /// buddy-ai 关闭时显式报错而非静默投 Trae；CN 目录模型 WbDisabled 语义不变
    #[test]
    fn t_intl_only_model_routes_buddy_ai_pool() {
        use std::sync::atomic::Ordering;
        // Intl 专属模型 + buddy-ai 开启且池健康 → BuddyAi 池
        let f = fixture(&["unrelated-trae"], Some(&["hy4"]), Some(&policy_default()));
        f.state.wb_enabled.store(false, Ordering::Relaxed);
        f.state.trae_enabled.store(false, Ordering::Relaxed);
        f.state.buddy_ai_enabled.store(true, Ordering::Relaxed);
        f.state.buddy_ai_pool.sync_from_wb(
            &[super::super::pool::WbSyncAccount {
                uid: "g1".into(),
                name: "intl".into(),
                token: "tk".into(),
                domain: "www.workbuddy.ai".into(),
                enterprise_id: String::new(),
                global_region: true,
                credits: Some(10.0),
                credits_expire_at: None,
                credits_fetched_at: None,
                needs_relogin: false,
                group_id: String::new(),
            }],
            &["g1".to_string()],
        );
        let r = f.resolve("deepseek-v4.1-flash").expect("Intl 专属模型应可调度");
        assert_eq!(r.pool, TargetPool::BuddyAi);
        assert_eq!(r.model, "deepseek-v4.1-flash");

        // buddy-ai 关闭 → 无可服务池，显式报错（不误投 Trae）
        let f2 = fixture(&["unrelated-trae"], Some(&["hy4"]), Some(&policy_default()));
        f2.state.wb_enabled.store(false, Ordering::Relaxed);
        f2.state.trae_enabled.store(false, Ordering::Relaxed);
        assert!(f2.resolve("deepseek-v4.1-flash").is_err());

        // CN 目录模型不受 Intl 折入影响：wb 关闭 → WbDisabled 语义保持
        //（hy4 仅 CN 目录，不在 Intl 17 表/Qoder 目录）
        let f3 = fixture(&["unrelated-trae"], Some(&["hy4"]), Some(&policy_default()));
        f3.state.wb_enabled.store(false, Ordering::Relaxed);
        f3.state.trae_enabled.store(false, Ordering::Relaxed);
        f3.state.buddy_ai_enabled.store(false, Ordering::Relaxed);
        match f3.resolve("hy4") {
            Err(DispatchError::WbDisabled) => {}
            other => panic!("CN 模型 wb 关闭应报 WbDisabled，实际 {other:?}"),
        }
    }

    // ---------- 策略加载与合法性 ----------

    /// 策略文件缺失 → 默认 ["buddy","trae","qoder","codearts"]；非法池名被过滤
    #[test]
    fn t21_policy_missing_and_invalid_values() {
        let dir = std::env::temp_dir().join(format!(
            "twa_policy_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        // 缺失
        let p = load_policy(&dir);
        assert_eq!(
            p.priority,
            vec!["buddy".to_string(), "trae".to_string(), "qoder".to_string(), "codearts".to_string()]
        );
        assert!(p.fallback);
        // 非法值（kv 直写）
        crate::store::db(&dir)
            .kv_set("dispatch_policy", &json!({"priority": ["wb", "", "trae"], "fallback": false}))
            .unwrap();
        // 批次 A：kv 直写后失效缓存（生产路径经 save_policy 自动失效）
        super::super::config_cache::invalidate(&dir, "dispatch_policy");
        let p = load_policy(&dir);
        assert_eq!(p.priority, vec!["trae".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// save → load 往返 + updated_at 落盘
    #[test]
    fn t22_policy_roundtrip() {
        let dir = std::env::temp_dir().join(format!("twa_policy_rt_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let mut p = DispatchPolicy::default();
        p.per_model.insert("glm-5.3".into(), vec!["trae".into()]);
        save_policy(&dir, &p).unwrap();
        let loaded = load_policy(&dir);
        assert_eq!(loaded.per_model.get("glm-5.3").unwrap(), &vec!["trae".to_string()]);
        assert!(loaded.updated_at > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// canonical_id 三处键统一：目录归并 / per_model / meta 覆盖层同一语义
    #[test]
    fn t23_canonical_id_semantics() {
        assert_eq!(canonical_id("  GLM-5.3 "), "glm-5.3");
        assert_eq!(canonical_id("DeepSeek-V4-Flash"), "deepseek-v4-flash");
        assert_eq!(canonical_id("glm-5.3"), canonical_id(" GLM-5.3"));
    }

    // ---------- 行为兼容（对比用例，§10 关键断言） ----------

    /// 对比用例：默认策略下，WB 目录命中即 Buddy、未命中即 Trae——
    /// 与改造前 resolve_wb_target 判定完全一致（含 -thinking 后缀四段管线）
    #[test]
    fn t24_default_routing_parity_with_pre_refactor() {
        // hy4 仅 WB → Buddy（改前：resolve_wb_target Some → WB）
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(false);
        assert_eq!(f.resolve("hy4").unwrap().pool, TargetPool::Buddy);
        // Doubao-Seed-Evolving 仅 Trae → Trae（改前：None → SOLO）
        let f2 = fixture(&["Doubao-Seed-Evolving"], Some(&["hy4"]), Some(&policy_default()));
        f2.seed_healthy(true);
        assert_eq!(f2.resolve("Doubao-Seed-Evolving").unwrap().pool, TargetPool::Trae);
        // glm-5.3 双源 → Buddy（改前：WB 优先）
        let f3 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f3.seed_healthy(true);
        f3.seed_healthy(false);
        assert_eq!(f3.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
    }

    /// 双源模型 wb_enabled=false 时走 Trae，恢复后回到 Buddy（开关热切换；
    /// 无会话键请求不受粘性干扰）
    #[test]
    fn t25_wb_toggle_hot_switch() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        f.set_wb_enabled(false);
        assert_eq!(f.resolve_no_session("glm-5.3").unwrap().pool, TargetPool::Trae);
        f.set_wb_enabled(true);
        assert_eq!(f.resolve_no_session("glm-5.3").unwrap().pool, TargetPool::Buddy);
    }

    /// 回退后软粘生效：同会话沿用实际服务的 Trae 池（TTL 内防抖动），
    /// 新会话按策略回到恢复后的 Buddy
    #[test]
    fn t26_fallback_then_recovery() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        // Buddy 耗尽 → 回退 Trae
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Trae);
        // 同会话：软粘沿用 Trae（池粘性设计语义 §4.4）
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Trae);
        // Buddy 恢复（重新注入健康账号）后，新会话按策略走 Buddy
        f.seed_healthy(false);
        let fresh = resolve_target(
            &f.state,
            "glm-5.3",
            &json!({"model": "glm-5.3", "conversation_id": "sess-new", "messages": []}),
            None,
            false,
        )
        .unwrap();
        assert_eq!(fresh.pool, TargetPool::Buddy);
    }

    /// Trae 目标透传模型名且无 effort 提示；Buddy 目标携带归一化模型
    #[test]
    fn t27_resolved_payload_shape() {
        let f = fixture(&["glm-5.3"], Some(["glm-5.3"].as_slice()), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let b = f.resolve("glm-5.3").unwrap();
        assert_eq!(b.pool, TargetPool::Buddy);
        assert_eq!(b.model, "glm-5.3");
        // 仅 Trae：模型名原样透传
        let f2 = fixture(&["Kimi-K3"], Some(&["hy4"]), Some(&policy_default()));
        f2.seed_healthy(true);
        let t = f2.resolve("Kimi-K3").unwrap();
        assert_eq!(t.pool, TargetPool::Trae);
        assert_eq!(t.model, "Kimi-K3");
        assert!(t.effort_hint.is_none());
    }

    // ---------- F-81 跨池回退链（fallback_chain） ----------

    /// 双源全健康：胜出 Buddy（smart 倍率序），其余健康池 Trae 按序收进跨池链
    ///（回归锁定：原实现胜出即 return 先于链收集，链恒空 = F-81 整体失效）
    #[test]
    fn t81_fallback_chain_collects_remaining_healthy_pools() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.fallback_chain.len(), 1);
        assert_eq!(r.fallback_chain[0].pool, TargetPool::Trae);
        assert_eq!(r.fallback_chain[0].model, "glm-5.3");
        // 单源模型：无其余健康池，链必空
        let f2 = fixture(&["Kimi-K3"], Some(&["hy4"]), Some(&policy_default()));
        f2.seed_healthy(true);
        assert!(f2.resolve_no_session("Kimi-K3").unwrap().fallback_chain.is_empty());
    }

    /// fallback 关闭：其余健康池不进链（policy.fallback 门控；路由行为不变）
    #[test]
    fn t81_fallback_chain_empty_when_fallback_disabled() {
        let mut p = policy_default();
        p.fallback = false;
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert!(r.fallback_chain.is_empty());
    }

    /// 前缀锁定池（buddy/glm-5.3）：用户点名单池，不构建跨池链（forced_pool 门控）
    #[test]
    fn t81_fallback_chain_empty_on_pool_prefix_lock() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("buddy/glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert!(r.fallback_chain.is_empty());
    }

    /// 胜出后其余池不健康：不进链（链只收健康候选），胜出语义与归因日志不变
    #[test]
    fn t81_fallback_chain_skips_unhealthy_pools() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false); // 仅 Buddy 健康，Trae 池耗尽
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert!(r.fallback_chain.is_empty());
        assert_eq!(r.fallback_from, None);
    }


    /// 审查 A-3：粘性命中（TTL 内沿用上轮胜出池）也构建跨池回退链——粘性池
    /// 耗尽后可移交下一池而非直接 503；链序与主循环同构（priority + 尾补），
    /// 且不含粘性胜出池本身（M-1 同口径）
    #[test]
    fn t81_sticky_hit_builds_fallback_chain() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        // 第一轮：Buddy 胜出并写入池粘性
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // 第二轮同会话粘性命中 Buddy：链收 Trae，粘性池本身不入链
        let r = f.resolve("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.fallback_from, None);
        assert_eq!(r.fallback_chain.len(), 1);
        assert_eq!(r.fallback_chain[0].pool, TargetPool::Trae);
    }

    /// 审查 A-4：Custom 胜出时后续健康池不进链——custom 上游组内自冗余
    ///（组内熔断/换上游自理），链上候选无人消费，收链纯噪音
    #[test]
    fn t81_custom_win_skips_chain_collection() {
        // per_model 把 custom 排前：custom 胜出（上游健康），Trae 健康 → 门控下不进链
        let mut p = policy_default();
        p.per_model
            .insert("glm-5.3".into(), vec!["custom".into(), "trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        let cm: super::super::custom_models::CustomModel = serde_json::from_value(json!({
            "name": "glm-5.3",
            "base_url": "https://custom.example.invalid",
            "enabled": true
        }))
        .unwrap();
        super::super::custom_models::upsert(&f.dir, cm).unwrap();
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Custom);
        assert!(r.fallback_chain.is_empty());
    }

    /// 审查 M-1：priority 配置重复池（[buddy, trae, buddy]）且 Buddy 胜出时，
    /// 第二个 Buddy 不得再次入链——防链尾回头重试刚失败的胜出池
    #[test]
    fn t81_fallback_chain_dedupes_duplicate_priority() {
        let mut p = policy_default();
        p.strategy = DispatchStrategy::Priority;
        p.priority = vec!["buddy".into(), "trae".into(), "buddy".into()];
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        let r = f.resolve_no_session("glm-5.3").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        // Trae 收进链一次；重复的 Buddy（胜出池）不入链
        assert_eq!(r.fallback_chain.len(), 1);
        assert_eq!(r.fallback_chain[0].pool, TargetPool::Trae);
        assert!(!r.fallback_chain.iter().any(|c| c.pool == TargetPool::Buddy));
    }

    // ---------- 后缀剥离跨池（issue #31 T3.1） ----------

    /// Trae-only 模型带 -thinking 后缀 → 剥离后以基名路由，effort 提示随池携带
    /// （Buddy 管线 ④ 段因基名不在 Buddy 目录未命中，全名透传会报模型不存在）
    #[test]
    fn t42_trae_only_suffix_stripped_with_effort_hint() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        // 目录排除 glm-5.3 → "glm-5.3-thinking" 的基名仅在 Trae 源（T3.1 触发前提）
        catalog_only(&f.dir, "hy4");
        f.seed_healthy(true);
        let r = f.resolve("glm-5.3-thinking").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "glm-5.3");
        assert_eq!(r.effort_hint.as_deref(), Some("high"));
    }

    /// 无后缀 Trae-only 模型保持原名透传 + 无 effort 提示（零行为差异）
    #[test]
    fn t43_trae_only_no_suffix_unchanged() {
        let f = fixture(&["Kimi-K3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        let r = f.resolve("Kimi-K3").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "Kimi-K3");
        assert!(r.effort_hint.is_none());
    }

    /// 未知模型带后缀但基名不在 Trae 模型列表 → 原名透传（不剥离，透传语义不变）
    #[test]
    fn t44_unknown_model_suffix_passthrough() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        let r = f.resolve("ghost-model-thinking").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "ghost-model-thinking");
        assert!(r.effort_hint.is_none());
    }

    /// 自定义后缀跨池剥离（effort 值取条目配置；基名命中 Trae 源即生效）
    #[test]
    fn t45_custom_suffix_stripped_cross_pool() {
        let f = fixture(&["kimi-k3"], Some(&["hy4"]), Some(&policy_default()));
        // 目录排除 kimi-k3 → "kimi-k3-deep" 的基名仅在 Trae 源（T3.1 触发前提）
        catalog_only(&f.dir, "hy4");
        crate::store::db(&f.dir)
            .kv_set(
                "wb_model_route",
                &json!({"suffixes": [{"suffix": "-deep", "effort": "xhigh"}]}),
            )
            .unwrap();
        f.seed_healthy(true);
        let r = f.resolve("kimi-k3-deep").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "kimi-k3");
        assert_eq!(r.effort_hint.as_deref(), Some("xhigh"));
    }

    // ---------- Max Mode 入口后缀（issue #31 T4.2） ----------

    /// Trae-only 模型带 -max 入口后缀 → 剥离为基名 + max 入口标志置位（无 effort 提示）
    #[test]
    fn t46_trae_only_max_suffix_stripped() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        // 目录排除 glm-5.3 → "glm-5.3-max" 的基名仅在 Trae 源
        catalog_only(&f.dir, "hy4");
        f.seed_healthy(true);
        let r = f.resolve("glm-5.3-max").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "glm-5.3");
        assert!(r.max_mode_hint);
        assert!(r.effort_hint.is_none());
    }

    /// 整名以 -max 结尾的真模型（qwen3.8-max）整名在列表 → 原名透传不误剥、
    /// 不置 max 入口标志（整名优先守卫）
    #[test]
    fn t47_real_name_max_suffix_not_stripped() {
        let f = fixture(&["qwen3.8-max"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        let r = f.resolve("qwen3.8-max").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "qwen3.8-max");
        assert!(!r.max_mode_hint);
    }

    /// -max 基名不在 Trae 模型列表 → 原名透传（透传语义不变、不置标志）
    #[test]
    fn t48_unknown_model_max_suffix_passthrough() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(true);
        let r = f.resolve("ghost-model-max").unwrap();
        assert_eq!(r.pool, TargetPool::Trae);
        assert_eq!(r.model, "ghost-model-max");
        assert!(!r.max_mode_hint);
    }

    // ---------- 智能调度（DispatchStrategy::Smart） ----------

    /// smart：Buddy 声明倍率 0.5 < Trae 未声明（后置）→ 即使 priority trae 优先也选 Buddy
    #[test]
    fn t28_smart_prefers_declared_rate() {
        let mut p = policy_default();
        p.priority = vec!["trae".into(), "buddy".into()];
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
    }

    /// smart：Trae 声明更低倍率 0.3 < Buddy 0.5 → Trae 胜出（倍率序反向验证）
    #[test]
    fn t29_smart_lower_rate_wins() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        // 给 Trae 侧 api_models 条目补 rate=0.3（fixture 默认不带 rate）
        crate::store::db(&f.dir)
            .kv_set("api_models", &json!([{"id": "glm-5.3", "label": "glm-5.3", "rate": 0.3}]))
            .unwrap();
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Trae);
    }

    /// smart：per_model 显式覆盖不做智能重排（用户显式配置优先）
    #[test]
    fn t30_smart_skips_per_model_override() {
        let mut p = policy_default();
        p.per_model.insert("glm-5.3".into(), vec!["trae".into()]);
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f.seed_healthy(true);
        f.seed_healthy(false);
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Trae);
    }

    // ---------- Key 资源池绑定（issue #25） ----------

    /// 绑定池 > 全局策略：默认策略 Buddy 优先 + smart 重排，Key 绑定 trae → Trae
    #[test]
    fn t31_bind_pool_overrides_policy_and_smart() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        // 先无 Key 请求：按全局策略走 Buddy 并写粘性（避免污染后续断言）
        assert_eq!(f.resolve("glm-5.3").unwrap().pool, TargetPool::Buddy);
        // 绑定 trae 的 Key 同会话请求：粘性池 ≠ 绑定池不沿用，绑定序覆盖全局策略
        f.seed_key("k1", "trae", &[]);
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);
    }

    /// 绑定池 > 会话池粘性（双向）：粘性池 ≠ 当前 Key 绑定池时不沿用，
    /// 每次都按当前 Key 的绑定序重新选池
    #[test]
    fn t32_bind_pool_beats_sticky() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        f.seed_key("k1", "trae", &[]);
        f.seed_key("k2", "buddy", &[]);
        // k1 → Trae，写粘性 Trae
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);
        // 同会话 k2：粘性 Trae ≠ 绑定 Buddy → 不沿用 → Buddy
        assert_eq!(f.resolve_key("glm-5.3", "k2").unwrap().pool, TargetPool::Buddy);
        // 同会话 k1：粘性 Buddy ≠ 绑定 Trae → 不沿用 → Trae
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);
    }

    /// 绑定池不健康：fallback 开（默认）→ 回退另一池 + warn 日志（D1 优先非硬限制）
    #[test]
    fn t33_bind_pool_unhealthy_falls_back() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false); // 仅 Buddy 健康，Trae 池耗尽
        f.seed_key("k1", "trae", &[]);
        let r = f.resolve_key("glm-5.3", "k1").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.fallback_from, Some(TargetPool::Trae));
        // 同 t08：回退日志含 pool= 上下文
        assert!(f.app_log_contains(
            "dispatch fallback: pool=trae->buddy model=glm-5.3 preferred=trae actual=buddy reason=no_healthy_account"
        ));

        // fallback 关：绑定池不健康 → 显式报错（不回退）
        let mut p = policy_default();
        p.fallback = false;
        let f2 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f2.seed_healthy(false);
        f2.seed_key("k1", "trae", &[]);
        assert!(matches!(
            f2.resolve_key("glm-5.3", "k1").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Trae, _)
        ));
    }

    /// 绑定池白名单感知健康预检：绑定 buddy + 白名单 [b2]（池内仅 b1）→
    /// Buddy 对该 Key 不健康 → 回退 Trae；fallback 关 → NoHealthy(Buddy)
    #[test]
    fn t34_bind_pool_whitelist_aware_health() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false); // 池内仅 b1，不在白名单
        f.seed_key("k1", "buddy", &["b2"]);
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);

        let mut p = policy_default();
        p.fallback = false;
        let f2 = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&p));
        f2.seed_healthy(true);
        f2.seed_healthy(false);
        f2.seed_key("k1", "buddy", &["b2"]);
        assert!(matches!(
            f2.resolve_key("glm-5.3", "k1").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Buddy, _)
        ));
    }

    /// D2 绑定是池偏好非模型过滤：绑定 trae + 模型仅 Buddy 源（hy4）→ 仍走 Buddy
    #[test]
    fn t35_bind_pool_is_preference_not_filter() {
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.seed_key("k1", "trae", &[]);
        let r = f.resolve_key("hy4", "k1").unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert!(r.fallback_from.is_none(), "唯一可用池不算回退");
    }

    /// 非法 bind_pool 值视为未绑定：跟随全局策略（默认 Buddy 优先）
    #[test]
    fn t36_bind_pool_invalid_value_follows_global() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_healthy(false);
        f.seed_key("k1", "openai", &[]);
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Buddy);
    }

    /// bind_pool_strict（只调度所选池）：绑定池不健康 → 不回退，显式 NoHealthy
    /// 归因绑定池——即使全局 fallback 开（strict 是用户显式配置的硬限制，越过
    /// fallback 开关）
    #[test]
    fn t36a_bind_strict_no_fallback_on_unhealthy() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false); // 仅 Buddy 健康，Trae 池耗尽
        f.seed_key_strict("k1", "trae");
        assert!(matches!(
            f.resolve_key("glm-5.3", "k1").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Trae, _)
        ));
    }

    /// strict Key 绑定池健康时正常走绑定池（strict 只收紧回退，不改正向选池）
    #[test]
    fn t36b_bind_strict_uses_bound_pool_when_healthy() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(true);
        f.seed_key_strict("k1", "trae");
        assert_eq!(f.resolve_key("glm-5.3", "k1").unwrap().pool, TargetPool::Trae);
    }

    /// strict 与 D2 偏好非过滤的交互：绑定 trae + 模型仅 Buddy 源 → strict 下
    /// 不再路由唯一可用池（候选序仅 Trae，Trae 无该模型源 = 显式报错）；
    /// 同配置非 strict 维持 D2 旧行为（走 Buddy）——语义分界回归
    #[test]
    fn t36c_bind_strict_overrides_preference_not_filter() {
        // 非 strict：D2 旧行为，绑定池无模型源仍走唯一可用池
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.seed_key("k1", "trae", &[]);
        assert_eq!(f.resolve_key("hy4", "k1").unwrap().pool, TargetPool::Buddy);

        // strict：候选序仅 Trae，无源即报错
        let f2 = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f2.seed_healthy(false);
        f2.seed_key_strict("k1", "trae");
        assert!(matches!(
            f2.resolve_key("hy4", "k1").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Trae, _)
        ));
    }

    /// strict Key 绑定池无该模型源时 503 归因指向绑定池：bind=buddy strict +
    /// 透传模型（不属于任何目录 → 仅 Trae 单源，Buddy 无源 → preferred=None）→
    /// NoHealthy(Buddy) 而非兜底 Trae（误导排障——「buddy strict 池无源」报成
    /// 「Trae 无健康账号」）
    #[test]
    fn t36d_bind_strict_no_source_attributes_bound_pool() {
        // "zzz-pass" 不在任何目录：Trae 透传单源，Buddy 无源
        let f = fixture(&["glm-5.3"], Some(&["hy4"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.seed_key_strict("k1", "buddy");
        assert!(matches!(
            f.resolve_key("zzz-pass", "k1").unwrap_err(),
            DispatchError::NoHealthy(TargetPool::Buddy, _)
        ));
    }

    /// routes::trae_pool_constraints 四种作用域（复用本模块 Fixture 构造状态）：
    /// 未绑定/绑定 buddy → (None, None)；绑定 trae → 提取白名单 + 专一；未知 Key → 匿名
    #[test]
    fn t37_trae_pool_constraints_scopes() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), None);
        // 先种满全部 Key 再断言：constraints_for 首读后走内存缓存，后续直写不可见
        f.seed_key("k0", "", &["b1"]);
        f.seed_key_cfg("k1", "trae", &["t1", "t2"], super::super::api_keys::MODE_DEDICATED, "t2");
        f.seed_key("k2", "buddy", &["b1"]);
        f.seed_key_cfg("k3", "trae", &["t1"], super::super::api_keys::MODE_EXPIRE_FIRST, "");

        // 未绑定 Key：白名单历来只作用 WB 池，绝不波及 Trae 池（F-35 兼容红线）
        let (a, d) = super::super::routes::trae_pool_constraints(&f.state, "k0");
        assert!(a.is_none() && d.is_none(), "未绑定 Key 的白名单不得作用于 Trae 池");

        // 绑定 trae + 专一：白名单与 dedicated 均提取（dedicated 非空优先于 allowed 首个）
        let (a, d) = super::super::routes::trae_pool_constraints(&f.state, "k1");
        let set = a.expect("绑定 trae 应提取白名单");
        assert!(set.contains("t1") && set.contains("t2"));
        assert_eq!(d.as_deref(), Some("t2"));

        // 绑定 buddy：白名单指 Buddy 账号体系，Trae 侧不应用
        let (a, d) = super::super::routes::trae_pool_constraints(&f.state, "k2");
        assert!(a.is_none() && d.is_none());

        // 绑定 trae + 临期优先：只提取白名单，无 dedicated
        let (a, d) = super::super::routes::trae_pool_constraints(&f.state, "k3");
        assert!(a.is_some() && d.is_none());

        // 未知 Key（已注销/匿名）：不限制
        let (a, d) = super::super::routes::trae_pool_constraints(&f.state, "nope");
        assert!(a.is_none() && d.is_none());
    }

    // ---------- issue #29 调度失败可观测性 ----------

    /// NoHealthy 详情（修复2）：匿名/未知 Key 仅报池健康数，不编造约束细节
    #[test]
    fn t39_no_healthy_detail_anonymous_pool_only() {
        let f = fixture(&[], None, None);
        let msg = super::super::routes::no_healthy_detail(&f.state, TargetPool::Trae, "anonymous");
        assert!(msg.starts_with("no healthy account available"), "{msg}");
        assert!(msg.contains("pool=trae healthy=0"), "{msg}");
        assert!(!msg.contains("key="), "匿名 Key 不应携带约束细节: {msg}");
    }

    /// issue #159：NoHealthy 归因「前置候选池因模型级冷却被跳过」——buddy 池
    /// 已启用且同名模型在冷却表内时，503 消息显式携带 buddy skipped 注记
    #[test]
    fn t39b_no_healthy_detail_attributes_model_cooldown_skip() {
        let f = fixture(&[], None, None);
        let view = super::super::wb_route::WbView::wb(f.state.clone());
        // 渐进退避路径：连注 3 次失败 → 40s 冷却窗口（10/20/40 封顶）。
        // 单次注记仅 10s 窗口，并行全量跑时 t39b 线程被慢 IO（并行 fixture 开
        // SQLite + 杀软扫描）挤过窗口会假失败——40s 留足余量，测试语义不变
        super::super::wb_route::note_model_failure_ex(&view, "hy4", None);
        super::super::wb_route::note_model_failure_ex(&view, "hy4", None);
        super::super::wb_route::note_model_failure_ex(&view, "hy4", None);
        let msg = super::super::routes::no_healthy_detail_with_model(
            &f.state,
            TargetPool::Trae,
            "anonymous",
            Some("hy4"),
        );
        assert!(
            msg.contains("buddy skipped: model_cooldown remaining="),
            "{msg}"
        );
        // 无模型上下文（旧包装口径）不追加归因
        let plain =
            super::super::routes::no_healthy_detail(&f.state, TargetPool::Trae, "anonymous");
        assert!(!plain.contains("skipped:"), "{plain}");
    }

    /// buddy-ai 11140 事故回归：池内账号被上游风控禁用（Forbidden）时，NoHealthy
    /// 详情显式携带 upstream_restricted 注记——与登录失效（可重登自愈）分流，
    /// 客户端可见「重登无效、勿重试」，不再把排障方向带偏到重新登录/OAuth
    #[test]
    fn t39c_no_healthy_detail_notes_upstream_restricted() {
        let f = fixture(&[], None, None);
        f.state.buddy_ai_pool.sync_from_wb(&[super::super::pool::WbSyncAccount {
            uid: "g1".into(),
            name: "intl".into(),
            token: "tk".into(),
            domain: "d".into(),
            enterprise_id: String::new(),
            global_region: true,
            credits: Some(10.0),
            credits_expire_at: None,
            credits_fetched_at: None,
            needs_relogin: false,
            group_id: String::new(),
        }], &["g1".to_string()]);
        f.state
            .buddy_ai_pool
            .note_error("g1", super::super::ErrKind::Forbidden);
        let msg =
            super::super::routes::no_healthy_detail(&f.state, TargetPool::BuddyAi, "anonymous");
        assert!(msg.contains("pool=buddy-ai healthy=0"), "{msg}");
        assert!(msg.contains("upstream_restricted=1"), "{msg}");
    }

    /// NoHealthy 详情（修复2）：Key 约束细节（绑定池/白名单条数/作用域健康数）——
    /// 白名单指向池外账号时 healthy_in_scope=0 直接暴露「约束排除致败」根因
    #[test]
    fn t40_no_healthy_detail_key_constraints() {
        let f = fixture(&[], None, None);
        f.seed_healthy(true); // trae 池健康账号 t1
        // 先种满全部 Key 再断言：constraints_for 首读后走内存缓存，后续直写不可见
        f.seed_key("k1", "trae", &["t9"]); // 白名单指向池外账号
        f.seed_key("k2", "trae", &["t1"]); // 白名单命中池内健康账号

        let msg = super::super::routes::no_healthy_detail(&f.state, TargetPool::Trae, "k1");
        assert!(msg.contains("pool=trae healthy=1"), "{msg}");
        assert!(msg.contains("key=k1"), "{msg}");
        assert!(msg.contains("bind=trae"), "{msg}");
        assert!(msg.contains("whitelist=1"), "{msg}");
        assert!(msg.contains("healthy_in_scope=0"), "{msg}");
        // issue #130 指引：约束排除全部健康账号（池内尚有 1 个）→ 显式 hint
        assert!(msg.contains("hint=约束排除了池内全部健康账号"), "{msg}");
        assert!(msg.contains("池内尚有 1 个"), "{msg}");

        let msg2 = super::super::routes::no_healthy_detail(&f.state, TargetPool::Trae, "k2");
        assert!(msg2.contains("healthy_in_scope=1"), "{msg2}");
        // 作用域内有健康账号 → 不追加 hint（避免噪音）
        assert!(!msg2.contains("hint="), "{msg2}");
    }

    /// issue #136 hint 按根因分流（Case A）：混合白名单条目全指向其他池（buddy-ai）
    /// → trae 池被整体排除（whitelist=0），hint 列出约束涉及池并点明「本次请求由
    /// 本池提供」；白名单含本池条目但均不可用的 Case B 文案由 t40 覆盖（前缀不变）
    #[test]
    fn t40b_no_healthy_detail_hint_pool_mismatch() {
        let f = fixture(&[], None, None);
        f.seed_healthy(true); // trae 池健康账号 t1（healthy=1，在作用域外）
        // 先种满全部 Key 再断言：constraints_for 首读后走内存缓存，后续直写不可见
        f.seed_key("k1", "", &["buddy-ai:u1", "buddy-ai:u2"]); // 白名单仅国际版账号
        // 专一锁他池变体：白名单指向 buddy-ai + 专一指向 qoder → trae 整体排除
        // （dedicated 不随行，且 dedicated 指向池对约束涉及池列表有可见增量 qoder）
        f.seed_key_cfg("k2", "", &["buddy-ai:u1"], "dedicated", "qoder:u9");

        let msg = super::super::routes::no_healthy_detail(&f.state, TargetPool::Trae, "k1");
        assert!(msg.contains("pool=trae healthy=1"), "{msg}");
        assert!(
            msg.contains("whitelist=0"),
            "白名单条目全指向其他池 → trae 作用域空集: {msg}"
        );
        assert!(
            msg.contains("hint=该 Key 的账号约束均指向其他资源池（buddy-ai）"),
            "{msg}"
        );
        assert!(msg.contains("未包含 trae 池账号"), "{msg}");
        assert!(msg.contains("由 trae 池提供"), "{msg}");
        // Case A 不得误用 Case B 文案（该文案保留给白名单含本池条目的场景）
        assert!(!msg.contains("约束排除了池内全部健康账号"), "{msg}");

        let msg2 = super::super::routes::no_healthy_detail(&f.state, TargetPool::Trae, "k2");
        assert!(msg2.contains("whitelist=0"), "{msg2}");
        assert!(msg2.contains("dedicated=-"), "非归属池排除分支 dedicated 不随行: {msg2}");
        assert!(
            msg2.contains("hint=该 Key 的账号约束均指向其他资源池（buddy-ai/qoder）"),
            "dedicated 指向池应并入约束涉及池列表: {msg2}"
        );
    }

    /// issue #136 修复2：候选池耗尽/提前终止落逐池归因日志——「白名单把池排除」
    /// （trae=no_healthy_account）与「源剔除」（buddy=switch_off/no_source）一行可辨；
    /// 实证路径是循环内提前 return（单可用池失败即终止），非循环末尾 exhausted 块
    #[test]
    fn t40c_dispatch_exhausted_logs_per_pool_reasons() {
        let f = fixture(&["glm-5.3"], None, None);
        f.seed_healthy(true); // trae 池健康账号 t1（会被 Key 白名单排除）
        f.seed_key("k1", "", &["buddy-ai:u1"]); // 混合白名单仅国际版账号

        // buddy 无源目录走内置表 → 源存在但 wb_pool 无账号 → no_healthy_account；
        // trae 有源但 Key 作用域空集 → no_healthy_account；qoder 开关关闭 → switch_off
        // → 无更多回退目标，提前终止归因 trae
        let r = f.resolve_key("glm-5.3", "k1");
        assert!(matches!(r, Err(DispatchError::NoHealthy(TargetPool::Trae, _))), "{r:?}");
        assert!(
            f.app_log_contains("dispatch exhausted: model=glm-5.3 key=k1"),
            "应落逐池归因日志"
        );
        assert!(
            f.app_log_contains("trae=no_healthy_account"),
            "被 Key 白名单排除的池应记 no_healthy_account"
        );
        assert!(
            f.app_log_contains("buddy=no_healthy_account"),
            "目录命中但池内无账号同样记 no_healthy_account"
        );
        // qoder 有 glm-5.3 源但 fixture qoder_enabled=false → switch_off
        //（审查 F-3 细分归因：开关未启用 ≠ 无源；无源才记 no_source）
        assert!(f.app_log_contains("qoder=switch_off"), "开关未启用的有源池应记 switch_off");
    }

    /// 修复1 直测：调度阶段失败落 API 请求日志——NoHealthy → status=503、
    /// uid="-"（未取号）、acct="-"、error 携带 no healthy 详情与约束根因
    #[test]
    fn t41_dispatch_error_logs_request() {
        let f = fixture(&[], None, None);
        f.seed_healthy(true); // trae 池健康账号 t1
        // 先种满全部 Key 再断言：constraints_for 首读后走内存缓存，后续直写不可见
        f.seed_key("k1", "trae", &["t9"]); // 白名单指向池外 → healthy_in_scope=0

        let resp = super::super::routes::dispatch_error_response(
            &f.state,
            DispatchError::NoHealthy(TargetPool::Trae, None),
            super::super::routes::Protocol::OpenAi,
            "glm-5.3",
            false,
            "k1",
            12,
        );
        assert_eq!(resp.status().as_u16(), 503);

        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let content = f
            .state
            .logger
            .read_log(&date)
            .expect("调度失败应落 API 请求日志");
        let line = content
            .lines()
            .find(|l| l.contains("pool=trae") && l.contains("model=glm-5.3"))
            .expect("应存在 pool=trae model=glm-5.3 日志行");
        assert!(line.contains("status=503"), "{line}");
        assert!(line.contains("key=k1"), "{line}");
        assert!(line.contains("uid=- "), "调度阶段未取号，uid 应为占位符: {line}");
        assert!(line.contains(" acct=- "), "调度阶段无账号，acct 应为占位符: {line}");
        assert!(line.contains("error=no healthy account available"), "{line}");
        assert!(line.contains("healthy_in_scope=0"), "{line}");
    }

    /// 上游限流软冷却（PoolCooling）必须回 429 + pool_cooling + 退避秒数，
    /// 而不是 503「无健康账号」——用户直接看到的就是这个响应体。
    #[tokio::test]
    async fn t49_pool_cooling_response_is_429_not_503() {
        let f = fixture(&[], None, None);
        let resp = super::super::routes::dispatch_error_response(
            &f.state,
            DispatchError::PoolCooling(TargetPool::CodeArts, 37),
            super::super::routes::Protocol::OpenAi,
            "deepseek-v4.1-flash",
            true,
            "k1",
            12,
        );
        assert_eq!(resp.status().as_u16(), 429, "限流必须回 429，不能回 503");
        let body = resp.into_body();
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("pool_cooling"), "错误码应为 pool_cooling: {text}");
        assert!(text.contains("37s"), "消息应带退避秒数: {text}");
        assert!(
            !text.contains("no healthy account"),
            "不得误报「无健康账号」: {text}"
        );
    }

    /// issue #289：ModelCooling 429 必须附带标准 `Retry-After` 头（秒）——
    /// 秒数此前只在 message 里，标准 HTTP 客户端/Agent CLI 不解析响应体，
    /// 1 秒级重试风暴打爆预检（#289 日志实证：0ms 429 每秒多条）。
    /// Anthropic 协议同样带头；负值 rem 钳到 0。
    #[tokio::test]
    async fn t289_model_cooling_carries_retry_after_header() {
        let f = fixture(&[], None, None);
        for (rem, proto, label) in [
            (50_i64, super::super::routes::Protocol::OpenAi, "openai"),
            (
                -3_i64,
                super::super::routes::Protocol::Anthropic,
                "anthropic",
            ),
        ] {
            let resp = super::super::routes::dispatch_error_response(
                &f.state,
                DispatchError::ModelCooling(TargetPool::Qoder, rem),
                proto,
                "DeepSeek-Flash",
                true,
                "k1",
                12,
            );
            assert_eq!(resp.status().as_u16(), 429, "{label}");
            let v = resp
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .expect("Retry-After 头必须存在")
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(
                v,
                rem.max(0).to_string(),
                "{label}: Retry-After 应为钳位后的剩余秒数"
            );
            // 消费 body（响应已构造完成，头断言在上）
            let _ = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        }
    }

    /// issue #289 审查补漏：PoolCooling（CodeArts 池级冷却）同为 "retry after Ns"
    /// 形态的 429，也必须附带标准 `Retry-After` 头（秒），与 ModelCooling 同治。
    #[tokio::test]
    async fn t289c_pool_cooling_carries_retry_after_header() {
        let f = fixture(&[], None, None);
        let resp = super::super::routes::dispatch_error_response(
            &f.state,
            DispatchError::PoolCooling(TargetPool::CodeArts, 37),
            super::super::routes::Protocol::OpenAi,
            "DeepSeek-Flash",
            false,
            "k1",
            8,
        );
        assert_eq!(resp.status().as_u16(), 429);
        let v = resp
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .expect("PoolCooling 也必须带 Retry-After 头")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(v, "37", "Retry-After 应为池冷却剩余秒数");
        let _ = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    }

    /// issue #289：ModelCoolingWithCause 429 文案三要素齐全——归因（成因+时刻）、
    /// 自动恢复语义、以及 issue #158 P0-1 的「无跨池回退 + per_model 配置指引」
    ///（审查发现：初版实现丢失该指引，单源用户不知道怎么配置自动切池）；归因
    /// 缺失（None）时退化为基础说明，指引仍在。
    #[tokio::test]
    async fn t289b_model_cooling_with_cause_message_has_fallback_guidance() {
        let f = fixture(&[], None, None);
        for cause in [
            Some(("queued".to_string(), "上游排队/限流（code=10605）".to_string(), "12:00:00".to_string())),
            None,
        ] {
            let resp = super::super::routes::dispatch_error_response(
                &f.state,
                DispatchError::ModelCoolingWithCause(TargetPool::Qoder, 50, cause.clone()),
                super::super::routes::Protocol::OpenAi,
                "DeepSeek-Flash",
                true,
                "k1",
                12,
            );
            assert_eq!(resp.status().as_u16(), 429);
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(text.contains("retry after 50s"), "{text}");
            assert!(
                text.contains("per_model"),
                "必须保留 per_model 备用池配置指引: {text}"
            );
            assert!(
                text.contains("无跨池回退"),
                "必须保留无跨池回退语义: {text}"
            );
            match &cause {
                Some((kind, detail, at)) => {
                    let _ = kind; // kind 中文映射已由生产代码覆盖，此处验关键字段
                    assert!(text.contains("最近探测"), "{text}");
                    assert!(text.contains(at), "{text}");
                    assert!(text.contains(detail), "{text}");
                    assert!(text.contains("换账号无效"), "{text}");
                }
                None => {
                    assert!(text.contains("上游模型级故障冷却中"), "{text}");
                }
            }
        }
    }

    /// issue #239 模型锁逃生口 + degraded 标注回归锁定：
    /// ① body 字段 `aiwork_model_lock: true` → 跳过后台任务降级，模型刚性透传，
    ///   degraded = None（header 逃生口由 routes 层解析后传入同一参数，等价）；
    /// ② 降级实际生效 → degraded = Some("bg") 且模型为改写后的降级候选；
    /// ③ 降级开启但候选改写回落原模型（白名单交集为空）→ degraded = None
    ///   （degraded 只标注真实改写，防 None→null 式恒真误判）
    #[test]
    fn t239_model_lock_escape_and_degraded_flag() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.state
            .wb_bg_downgrade
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let bg_body = || {
            json!({"model": "glm-5.3", "max_tokens": 16,
                   "messages": [{"role": "user", "content": "生成标题"}]})
        };

        // ① 模型锁：body 字段为 true → 不降级，模型原样 + degraded = None
        let locked = json!({"model": "glm-5.3", "max_tokens": 16, "aiwork_model_lock": true,
                   "messages": [{"role": "user", "content": "生成标题"}]});
        let r = resolve_target(&f.state, "glm-5.3", &locked, None, false).unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.model, "glm-5.3", "模型锁生效 → 跳过后台任务降级");
        assert_eq!(r.degraded, None, "模型锁生效 → degraded = None");

        // header 参数等价（routes 层解析 X-Aiwork-Model-Lock 后传入）：锁 = false
        // 但调用方传 true，同一逃生口
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, true).unwrap();
        assert_eq!(r.model, "glm-5.3", "model_lock 参数为 true → 跳过降级");
        assert_eq!(r.degraded, None);

        // ② 降级实际生效（空白名单 → hy4-preview）→ degraded = Some("bg")
        super::super::unified_catalog::save_whitelist(&f.dir, &[]).unwrap();
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.model, "hy4-preview", "无锁 + 降级开启 → 改写为最低倍率候选");
        assert_eq!(r.degraded, Some("bg"), "降级实际生效 → degraded = Some(\"bg\")");

        // ③ 降级开关开启但候选集只剩原模型 → 模型未改写，degraded = None
        super::super::unified_catalog::save_whitelist(&f.dir, &["GLM-5.3".to_string()]).unwrap();
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.model, "glm-5.3", "候选 ∩ 白名单为空 → 回落原模型");
        assert_eq!(r.degraded, None, "未实际改写 → degraded = None");
    }

    /// 审查回归（#239 同源）：双收录模型 + CN/Intl 候选非对称改写时，degraded
    /// 须比对实际 served 模型——降级候选在 Intl 域回落原模型（BuddyAi 池 served
    /// 未变）时不得误标 degraded，否则可观测数据失真。
    #[test]
    fn t239_asymmetric_downgrade_degraded_tracks_served() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.state
            .buddy_ai_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        f.state
            .wb_bg_downgrade
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let bg_body = || {
            json!({"model": "glm-5.3", "max_tokens": 16,
                   "messages": [{"role": "user", "content": "生成标题"}]})
        };
        // 白名单含 hy3 → CN 域（Buddy 池）降级改写生效、served 实际变化
        // （双收录 → 候选限 CN∩Intl，hy3 为交集内候选）
        super::super::unified_catalog::save_whitelist(&f.dir, &["hy3".to_string()]).unwrap();
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.model, "hy3", "白名单含 hy3 → CN 域降级改写生效");
        assert_eq!(r.degraded, Some("bg"), "served 实际变化 → 标注 degraded");

        // 白名单仅含 hy4-preview（仅 CN 收录）→ Intl 域候选集为空回落原模型：
        // BuddyAi 池 served 未变，不得误标 degraded
        super::super::unified_catalog::save_whitelist(&f.dir, &["hy4-preview".to_string()])
            .unwrap();
        // 关 Buddy 池并种 buddy-ai 健康账号，强制请求落 BuddyAi 池（非对称场景）
        f.state
            .wb_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        f.state.buddy_ai_pool.sync_from_wb(
            &[super::super::pool::WbSyncAccount {
                uid: "g1".into(),
                name: "intl".into(),
                token: "tk".into(),
                domain: "www.workbuddy.ai".into(),
                enterprise_id: String::new(),
                global_region: true,
                credits: Some(10.0),
                credits_expire_at: None,
                credits_fetched_at: None,
                needs_relogin: false,
                group_id: String::new(),
            }],
            &["g1".to_string()],
        );
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.pool, TargetPool::BuddyAi, "Buddy 不可用 → 落 BuddyAi 池");
        assert_eq!(r.model, "glm-5.3", "Intl 域候选 ∩ 白名单为空 → 回落原模型");
        assert_eq!(
            r.degraded, None,
            "served 未变 → 不得误标 degraded（非对称改写防失真）"
        );
    }
    /// 启用 CodeArts 并种入给定 uid 的账号（enabled=true 即视为有凭据）
    fn seed_codearts(f: &Fixture, uids: &[&str]) {
        f.state
            .codearts_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let accounts: Vec<super::super::pool::CodeartsSyncAccount> = uids
            .iter()
            .map(|uid| super::super::pool::CodeartsSyncAccount {
                uid: (*uid).into(),
                name: "ca-acc".into(),
                enabled: true,
                credits: Some(100.0),
                credits_expire_at: None,
                credits_fetched_at: None,
            })
            .collect();
        let enabled: Vec<String> = uids.iter().map(|u| (*u).to_string()).collect();
        f.state.codearts_pool.sync_from_codearts(&accounts, &enabled);
    }

    /// CodeArts 池全部账号处于上游限流软冷却时，调度必须判「限流中」
    ///（PoolCooling → 429 + 退避秒数），而不是「无健康账号」（503）——
    /// 后者把瞬时限流报成网关故障，客户端会反复重试并放大限流。
    #[test]
    fn t47_codearts_pool_all_rate_limited_is_429_not_503() {
        let f = fixture(&[], None, None);
        seed_codearts(&f, &["ca-a", "ca-b"]);
        let sources = ModelSources {
            buddy: None,
            buddy_intl_only: false,
            buddy_in_both: false,
            trae: false,
            trae_final: ("m".into(), None, false),
            qoder: None,
            codearts: Some("deepseek-v4.1-flash".into()),
            custom: Vec::new(),
        };
        // 初始：池健康
        assert!(
            pool_health(&f.state, TargetPool::CodeArts, &sources, true, None).is_ok(),
            "池有健康账号时应判健康"
        );
        // 两个账号都撞上游限流 → SoftRate 冷却
        f.state.codearts_pool.note_error("ca-a", super::super::ErrKind::SoftRate);
        f.state.codearts_pool.note_error("ca-b", super::super::ErrKind::SoftRate);
        let reason = pool_health(&f.state, TargetPool::CodeArts, &sources, true, None)
            .expect_err("全池限流冷却应判不健康");
        assert_eq!(
            reason,
            FallbackReason::PoolCooling,
            "全池限流冷却应判 PoolCooling（回 429），不是 NoHealthyAccount（回 503）"
        );
    }

    /// 池内**没有账号**（真·无健康账号）时仍判 NoHealthyAccount——限流与
    /// 「池空/账号失效」必须区分开。
    #[test]
    fn t48_codearts_empty_pool_is_still_no_healthy_account() {
        let f = fixture(&[], None, None);
        let sources = ModelSources {
            buddy: None,
            buddy_intl_only: false,
            buddy_in_both: false,
            trae: false,
            trae_final: ("m".into(), None, false),
            qoder: None,
            codearts: Some("deepseek-v4.1-flash".into()),
            custom: Vec::new(),
        };
        let reason = pool_health(&f.state, TargetPool::CodeArts, &sources, true, None)
            .expect_err("空池应判不健康");
        assert_eq!(
            reason,
            FallbackReason::NoHealthyAccount,
            "空池（无账号）应判 NoHealthyAccount，不是 PoolCooling"
        );
    }

    // ---------- issue #26 全局模型白名单 ----------

    /// 白名单感知后台任务降级（dispatch 白名单联动）：候选 ∩ 白名单非空 →
    /// 取白名单内最低倍率；交集为空 → 跳过降级保持原模型（原模型已过端点准入）
    #[test]
    fn t38_whitelist_aware_bg_downgrade() {
        // 内置目录（fixture 写入的 kv 因 builtin_rev=0 触发内置表重建）：
        // 全局最低为 hy4-preview(0.00 免费档)，原模型 glm-5.3(0.78)
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.state
            .wb_bg_downgrade
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // 后台任务体：max_tokens ≤ 128 + 短文本（is_background_task = true）
        let bg_body = || {
            json!({"model": "glm-5.3", "max_tokens": 16,
                   "messages": [{"role": "user", "content": "生成标题"}]})
        };

        // 白名单含 glm-5.3-flash(0.06) + glm-5.3 → 降级取白名单内最低倍率（跳过被禁的 0.00 免费档）
        super::super::unified_catalog::save_whitelist(
            &f.dir,
            &["GLM-5.3-Flash".to_string(), "GLM-5.3".to_string()],
        )
        .unwrap();
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.pool, TargetPool::Buddy);
        assert_eq!(r.model, "glm-5.3-flash", "降级候选 ∩ 白名单 → 白名单内最低倍率");

        // 白名单仅含原模型 → 候选集只剩 glm-5.3，不落入被禁模型
        super::super::unified_catalog::save_whitelist(&f.dir, &["GLM-5.3".to_string()]).unwrap();
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.model, "glm-5.3", "降级候选不在白名单 → 跳过降级保持原模型");

        // 白名单清空（不限）→ 正常降级到目录最低倍率 hy4-preview（国际档默认关闭
        // → 不做 Intl 收录过滤，CN 专属低价候选不得被排除）
        super::super::unified_catalog::save_whitelist(&f.dir, &[]).unwrap();
        let r = resolve_target(&f.state, "glm-5.3", &bg_body(), None, false).unwrap();
        assert_eq!(r.model, "hy4-preview", "空白名单不限 → 后台任务降级取目录最低倍率");
    }

    /// 审查 #19 Case A 回归锁定：国际档开启 + 双收录模型（glm-5.3 ∈ CN∩Intl），
    /// 降级候选须限 CN∩Intl 交集（防降级后发往 buddy-ai 池上游模型不存在）——
    /// CN 专属的 hy4-preview(0.00) 被排除，交集内最低价为 hy3(0.00)。
    /// 与 t38（国际档关闭不过滤）构成双向口径。
    #[test]
    fn t38a_bg_downgrade_intl_filter_requires_intl_enabled() {
        let f = fixture(&["glm-5.3"], Some(&["glm-5.3"]), Some(&policy_default()));
        f.seed_healthy(false);
        f.state
            .buddy_ai_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        f.state
            .wb_bg_downgrade
            .store(true, std::sync::atomic::Ordering::Relaxed);
        super::super::unified_catalog::save_whitelist(&f.dir, &[]).unwrap();
        let bg = json!({"model": "glm-5.3", "max_tokens": 16,
               "messages": [{"role": "user", "content": "生成标题"}]});
        let r = resolve_target(&f.state, "glm-5.3", &bg, None, false).unwrap();
        assert_eq!(
            r.model, "hy3",
            "国际档开启 + 双收录 → 降级候选限 CN∩Intl 交集最低价（hy4-preview 非 Intl 收录被排除）"
        );
    }

    /// T7 P2 / 审查 P1-2 & P2-3：dispatch 入口仅在最终落入 Buddy CN 且未被降级/拒绝覆盖时
    /// 记录 `builtin_series` 静默改写；`wb_enabled=false`、非 Buddy 池前缀（`custom/`/`trae/`/
    /// `buddy-ai/`）、同名 custom 模型胜出、`buddy-ai` Intl 直连、后台降级覆盖均不得误报。
    #[test]
    fn t7_p2_builtin_series_rewrite_logs_sched_observability() {
        let read_sched = |f: &Fixture| -> String {
            f.state
                .logger
                .list_dates(7)
                .into_iter()
                .filter_map(|d| f.state.logger.read_log(&d))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 1. 正常命中 Buddy CN：写异步 [SCHED] 日志与节流 app.log
        let f = fixture(&[], Some(&["glm-5.3", "deepseek-v4-pro"]), Some(&policy_default()));
        f.seed_healthy(false);

        let r1 = f.resolve("gemini-3.8-flash").unwrap();
        assert_eq!(r1.pool, TargetPool::Buddy);
        assert_eq!(r1.model, "glm-5.3");
        assert!(
            f.app_log_contains("rewrite: gemini-3.8-flash -> glm-5.3 (series)"),
            "gemini-* 静默改写落 Buddy CN 时应落 app.log"
        );
        assert!(
            read_sched(&f).contains("[SCHED] rewrite: gemini-3.8-flash -> glm-5.3 (series)"),
            "gemini-* 静默改写落 Buddy CN 时应落异步 [SCHED] 日志"
        );

        let r2 = f.resolve("gpt-6.2-sol").unwrap();
        assert_eq!(r2.pool, TargetPool::Buddy);
        assert_eq!(r2.model, "deepseek-v4-pro");
        assert!(
            f.app_log_contains("rewrite: gpt-6.2-sol -> deepseek-v4-pro (series)"),
            "gpt-* 静默改写落 Buddy CN 时应落 app.log"
        );

        // 2. wb_enabled=false（被拒 WbDisabled）：不得误记改写日志
        let f_off = fixture(&[], Some(&["glm-5.3", "deepseek-v4-pro"]), Some(&policy_default()));
        f_off.seed_healthy(false);
        f_off
            .state
            .wb_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            f_off.resolve("gpt-6.2-sol"),
            Err(DispatchError::WbDisabled)
        ));
        assert!(
            !f_off.app_log_contains("rewrite:") && !read_sched(&f_off).contains("rewrite:"),
            "wb_enabled=false 被拒时不得误记 series 改写日志"
        );

        // 3. 显式非 Buddy 前缀（trae/、custom/、buddy-ai/）：不得误记改写日志
        let seed_custom = |f: &Fixture, name: &str| {
            let cm: super::super::custom_models::CustomModel = serde_json::from_value(json!({
                "name": name,
                "base_url": "https://custom.example.invalid",
                "enabled": true
            }))
            .unwrap();
            super::super::custom_models::upsert(&f.dir, cm).unwrap();
        };
        let f_prefix = fixture(
            &["gpt-5"],
            Some(&["glm-5.3", "deepseek-v4-pro"]),
            Some(&policy_default()),
        );
        f_prefix.seed_healthy(true);
        seed_custom(&f_prefix, "gpt-5");
        let r_trae = f_prefix.resolve_no_session("trae/gpt-5").unwrap();
        assert_eq!(r_trae.pool, TargetPool::Trae);
        let r_custom = f_prefix.resolve_no_session("custom/gpt-5").unwrap();
        assert_eq!(r_custom.pool, TargetPool::Custom);
        let _ = f_prefix.resolve_no_session("buddy-ai/gemini-3.8-flash");
        assert!(
            !f_prefix.app_log_contains("rewrite:") && !read_sched(&f_prefix).contains("rewrite:"),
            "显式非 Buddy 前缀不得误记 series 改写日志"
        );

        // 4. 策略选中非 Buddy 池（如同名 custom / trae 优先）：不得误记改写日志
        let mut p_custom_first = policy_default();
        p_custom_first.priority = vec!["custom".into(), "trae".into(), "buddy".into()];
        let f_other = fixture(
            &["gpt-5"],
            Some(&["glm-5.3", "deepseek-v4-pro"]),
            Some(&p_custom_first),
        );
        f_other.seed_healthy(true);
        seed_custom(&f_other, "gpt-5");
        let r_other = f_other.resolve_no_session("gpt-5").unwrap();
        assert_eq!(r_other.pool, TargetPool::Custom);
        assert!(
            !f_other.app_log_contains("rewrite:") && !read_sched(&f_other).contains("rewrite:"),
            "最终选中 custom 池时不得误记 Buddy series 改写日志"
        );

        // 5. buddy-ai 国际档启用且命中 Intl 直连（gemini-3.5-flash ∈ builtin_buddy_ai）：非 series 改写，不得记录
        let f_intl = fixture(&[], Some(&["glm-5.3"]), Some(&policy_default()));
        f_intl.seed_healthy(false);
        f_intl
            .state
            .buddy_ai_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        f_intl.state.buddy_ai_pool.sync_from_wb(
            &[super::super::pool::WbSyncAccount {
                uid: "bai-u1".into(),
                name: "bai-u1".into(),
                token: "tok-bai".into(),
                domain: "d".into(),
                enterprise_id: String::new(),
                global_region: true,
                credits: Some(10.0),
                credits_expire_at: None,
                credits_fetched_at: None,
                needs_relogin: false,
                group_id: String::new(),
            }],
            &["bai-u1".to_string()],
        );
        let r_intl = f_intl.resolve_no_session("gemini-3.5-flash").unwrap();
        assert_eq!(r_intl.pool, TargetPool::BuddyAi);
        assert_eq!(r_intl.model, "gemini-3.5-flash");
        assert!(
            !f_intl.app_log_contains("rewrite:") && !read_sched(&f_intl).contains("rewrite:"),
            "buddy-ai Intl 直连命中不得记录 series 改写日志"
        );

        // 6. 命中 series 但被后台任务降级覆盖最终模型：不得误记原 series 目标
        let f_deg = fixture(
            &[],
            Some(&["glm-5.3", "glm-5.3-flash"]),
            Some(&policy_default()),
        );
        f_deg.seed_healthy(false);
        f_deg
            .state
            .wb_bg_downgrade
            .store(true, std::sync::atomic::Ordering::Relaxed);
        super::super::unified_catalog::save_whitelist(&f_deg.dir, &[]).unwrap();
        let bg = json!({
            "model": "claude-sonnet-4",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "生成标题"}]
        });
        let r_deg = resolve_target(&f_deg.state, "claude-sonnet-4", &bg, None, false).unwrap();
        assert_eq!(r_deg.pool, TargetPool::Buddy);
        assert_ne!(r_deg.model, "glm-5.3", "后台降级应覆盖 series 目标");
        assert!(r_deg.degraded.is_some());
        assert!(
            !f_deg.app_log_contains("rewrite:") && !read_sched(&f_deg).contains("rewrite:"),
            "series 目标被降级覆盖后不得误记 series 改写日志"
        );
    }
}
