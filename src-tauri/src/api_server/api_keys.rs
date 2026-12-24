//! 多 API Key 管理与每日配额（T2）+ ck_xxx 子 Key 体系（F-35，批次3）。
//!
//! 存储（审查 P3-6）：Key 注册表整体存入 vault（Stronghold + DPAPI，命名空间
//! `ns:api_keys:registry`，参照 qoder 凭证 ns 模式）；`daily_limit = 0` 表示不限。
//! 加载时 vault 优先，vault 无记录则从遗留明文存储（SQLite api_keys 表，更早版本
//! 为 data/api_keys.json，均已废弃写入）做一次性迁移——迁移失败保留旧库兜底不丢
//! 数据、下次重试；迁移成功后遗留库**保留但不再写入**。
//! 所有 Key 统一在列表中维护（无主/子之分）；未配置任何启用的 Key 时：
//! `auth_disabled = true`（显式关闭鉴权）放行并记为 anonymous，否则拒绝请求（默认）。
//!
//! 记账削峰（网关性能批次 E）：鉴权命中只更新**内存权威副本**并标脏，
//! vault 快照落盘由 flusher（2s）与 stop 时统一执行——消除「每请求一次整表替换
//! 事务」的写放大与 store 层连接锁争抢。UI 编辑走 `save`（持久化 + 缓存同步刷新），
//! 改动即时生效；进程崩溃最多丢最近 2s 的 used_today 计数（个人场景可接受）。
//!
//! F-35 子 Key 体系（对外子 Key 与上游真实凭证分离）：
//! - `ck_` 前缀子 Key（前端 crypto 随机源生成；旧 `sk-` Key 继续兼容）
//! - `allowed_accounts`：限定上游账号白名单，空 = 不限。
//!   issue #30 混合白名单：bind=""（跟随全局调度）时条目可带 `trae:`/`buddy:`
//!   池前缀（按前缀作用域分池，某池零条目 = 该池排除）；旧数据全裸 uid 保持
//!   旧语义（仅约束 WB 池）；绑定池时为对应池裸 uid
//! - `schedule_mode`：`expire_first`（默认，临期优先）| `dedicated`（专一，固定
//!   `dedicated_account` 或 allowed_accounts 首个）
//! - `daily_stats`：按日请求统计（保留最近 90 天）

use std::path::Path;

use serde::{Deserialize, Serialize};


/// vault 命名空间与记录键（审查 P3-6）：整表存单条加密记录
const VAULT_NS: &str = "api_keys";
const VAULT_KEY: &str = "registry";

/// 按日统计保留天数
const DAILY_STATS_CAP: usize = 90;

/// 调度模式：临期优先（默认）
pub const MODE_EXPIRE_FIRST: &str = "expire_first";
/// 调度模式：专一（固定上游账号）
pub const MODE_DEDICATED: &str = "dedicated";

/// 鉴权结果
pub enum KeyCheck {
    /// 命中且已记账，携带约束快照（供 WB 路由层读取上游限定与调度模式）
    Ok(ResolvedKey),
    /// Key 无效或已禁用
    Invalid,
    /// 超出当日配额
    QuotaExceeded { limit: u64 },
}

/// 鉴权通过后的 Key 约束快照（F-35 + 资源池绑定 + issue #30 混合白名单）
#[derive(Clone, Debug)]
pub struct ResolvedKey {
    pub id: String,
    /// 限定上游账号 uid 白名单；空 = 不限。
    /// bind=""（跟随全局调度）时条目可带池前缀 `trae:`/`buddy:`/`buddy-ai:`/
    /// `qoder:`/`codearts:`/`custom:`（issue #30 混合白名单）；绑定池时为对应池
    /// 裸 uid；旧数据全裸 uid = 仅约束 buddy 池
    pub allowed_accounts: Vec<String>,
    /// expire_first | dedicated
    pub schedule_mode: String,
    /// 专一模式绑定的上游账号 uid（空 = allowed_accounts 首个）；混合白名单时
    /// 同样可带池前缀（专一锁定其归属池，排除另一池）
    pub dedicated_account: String,
    /// 资源池绑定："" = 跟随全局调度 | "trae" | "buddy" | "buddy-ai" | "qoder"
    pub bind_pool: String,
    /// 只调度所选池（默认 false = 优先走所选池，异常可回退）。
    /// true 时选池候选序仅含绑定池：绑定池不可用即显式报错，不跨池回退
    pub bind_pool_strict: bool,
    /// 共享分组 id 白名单（未展开；鉴权时经 org_index 展开并入 allowed_accounts）
    pub allowed_groups: Vec<String>,
    /// 共享标签 id 白名单（未展开；同上）
    pub allowed_tags: Vec<String>,
    /// 组/标签维度已配置（展开后即使空集也视为受约束——空展开 = 该池无可取号
    /// 账号，走既有 no_healthy_account 路径，而非「不限」）
    pub org_constrained: bool,
}

/// 解析池前缀标记（issue #30）：`"trae:x"` → (Some("trae"), "x")；裸 uid → (None, 原串)。
/// 大小写不敏感；非法前缀（如 "openai:x"）不识别，整体视为裸 uid。
/// 池标识为 &'static（归一化字面量），第二个引用绑定输入串生命周期
pub fn split_pool_tagged(uid: &str) -> (Option<&'static str>, &str) {
    if let Some((tag, rest)) = uid.split_once(':') {
        match parse_bind_pool(tag) {
            Some(p) => return (Some(p), rest),
            None => return (None, uid),
        }
    }
    (None, uid)
}

/// 单池生效约束（pool_constraints 返回值）
#[derive(Clone, Debug)]
pub struct PoolConstraint {
    /// 白名单集合：None = 不限；Some(空集) = 该池被该 Key 排除
    pub allowed: Option<std::collections::HashSet<String>>,
    /// 该池专一账号 uid（已去前缀；取号侧优先锁定不让位）
    pub dedicated: Option<String>,
}

impl ResolvedKey {
    /// 从条目构造约束快照（verify_and_consume / constraints_for 共用字段拷贝）
    fn from_entry(e: &ApiKeyEntry) -> Self {
        Self {
            id: e.id.clone(),
            allowed_accounts: e.allowed_accounts.clone(),
            schedule_mode: e.schedule_mode().to_string(),
            dedicated_account: e.dedicated_account.clone(),
            bind_pool: e.bind_pool.clone(),
            bind_pool_strict: e.bind_pool_strict,
            allowed_groups: e.allowed_groups.clone(),
            allowed_tags: e.allowed_tags.clone(),
            org_constrained: false,
        }
    }

    /// D4/D5 组/标签约束展开：allowed_groups/allowed_tags 经 org_index 实时展开为
    /// 带池前缀的 uid 并入 allowed_accounts（精确白名单 ∪ 组∩标签），并标记
    /// org_constrained。展开缓存于 org_index（config_cache，TTL 5s + 写路径失效）。
    pub fn apply_org_expansion(&mut self, idx: &super::org_index::OrgIndex) {
        if self.allowed_groups.is_empty() && self.allowed_tags.is_empty() {
            return;
        }
        self.org_constrained = true;
        let extra = super::org_index::expand(&self.allowed_groups, &self.allowed_tags, idx);
        self.allowed_accounts.extend(extra);
    }

    /// 返回绑定的池标识（归一化后 Some("trae")/Some("buddy")/Some("buddy-ai")/
    /// Some("qoder")/Some("codearts")/Some("custom")；空或非法 = None）
    pub fn bind_pool(&self) -> Option<&'static str> {
        parse_bind_pool(&self.bind_pool)
    }

    /// 混合白名单判定（issue #30）：allowed_accounts 中任一条目带池前缀，或
    /// 专一账号带池前缀。新前端在 bind="" 下保存的列表必带前缀；旧数据全裸 uid
    /// = 旧语义。组/标签维度已配置（org_constrained）时恒为 true：展开条目必带
    /// 池前缀；展开为空集时各池按前缀作用域得空集 → 该池被排除（空展开 = 无可
    /// 取号账号，非「不限」——D5 风险表的运行时语义）。
    /// 专一账号前缀（2026-12 审查问题3）：dedicated_account 形如 "pool_tag:uid"
    /// 时同样按混合白名单处理——否则 bind="" + 前缀专一账号落入 legacy 分支，
    /// 专一的归属池锁定被丢弃、buddy 池拿错池 uid 必然 no healthy。
    /// 专一账号检查须与 pool_constraints 的 dedicated 解析同门控（仅 dedicated
    /// 模式生效，2026-12 合并审查 M；docker 批审查同点修复）：expire_first 等
    /// 非专一模式 + 残留前缀 dedicated_account（旧版前端数据/手工改文件）若判混合
    /// → 裸 uid 白名单按绑定池兜底归 buddy、其余池 scoped 空集整体排除 → no healthy。
    /// 现前端保存切回 expire_first 时会清空 dedicated_account（confirmKeyEdit），
    /// 残留仅来自旧数据——对齐 pool_constraints 的模式门控后按 legacy 语义处理
    /// （dedicated 字段被忽略）
    pub fn is_mixed_whitelist(&self) -> bool {
        self.org_constrained
            || self.allowed_accounts.iter().any(|u| split_pool_tagged(u).0.is_some())
            || (self.schedule_mode == MODE_DEDICATED
                && split_pool_tagged(&self.dedicated_account).0.is_some())
    }

    /// 该 Key 的 F-35 约束（allowed_accounts 白名单 + dedicated）是否作用于指定池。
    /// 作用域规则（bind_pool 决定白名单所指的账号体系）：
    /// - bind=""（未绑定）→ 仅约束 buddy 池（F-35 旧语义兼容：白名单历来只作用于
    ///   WB 上游；绝不能波及 trae，否则旧 Key 的 Trae 侧调度会被误过滤）
    /// - bind="trae" → 仅约束 trae 池（白名单/专一指 Trae 账号 uid）
    /// - bind="buddy" → 仅约束 buddy 池
    /// - 混合白名单（issue #30）→ 各池按前缀条目分别约束（见 pool_constraints）
    pub fn constrains_pool(&self, pool: &str) -> bool {
        match self.bind_pool() {
            None => pool == "buddy",
            Some(p) => p == pool,
        }
    }

    /// 指定池的生效约束（issue #30 统一入口）。
    /// 返回 None = 该 Key 不约束此池；Some(PoolConstraint)：
    /// - `allowed` None = 本池不限；Some(空集) = 该池被该 Key 排除（预检判不健康
    ///   走 fallback，取号必失败兜底）；Some(非空) = 白名单过滤
    /// - `dedicated` = 该池专一账号 uid（已去前缀，取号侧优先锁定不让位）
    ///
    /// 作用域规则：
    /// - 白名单与专一账号全空 → None（不限）
    /// - 混合白名单（任一条目带 `trae:`/`buddy:` 前缀）→ 按前缀作用域分池：
    ///   本池条目（裸 uid 兜底视为 buddy，防御旧数据混入）构成白名单；
    ///   专一模式锁定归属池（归属池白名单并入专一账号，保证预检健康集与取号
    ///   dedicated 优先语义一致；另一池整体排除）
    /// - 否则旧语义 → `constrains_pool` 为 false 返回 None；true 返回约束，
    ///   其中白名单可空（空白名单 + 专一 = 不限账号但锁定专一，F-35 原语义）
    pub fn pool_constraints(&self, pool: &str) -> Option<PoolConstraint> {
        use std::collections::HashSet;
        // 组/标签维度已配置时不得提前返回 None（空展开 = 该池排除，非「不限」）
        if self.allowed_accounts.is_empty() && self.dedicated_account.is_empty() && !self.org_constrained {
            return None;
        }
        // 专一模式生效的专一账号（空 → allowed 首个），解析归属池与裸 uid。
        // 裸 uid 归属 = 绑定池（bind_pool，缺失归 buddy）——与下方混合白名单 scoped
        // 同口径（2026-12 审查 H-1：bind=trae/custom + 组/标签时裸 uid 不得错归 buddy）
        let dedicated = if self.schedule_mode == MODE_DEDICATED {
            let raw = if self.dedicated_account.is_empty() {
                self.allowed_accounts.first().cloned().unwrap_or_default()
            } else {
                self.dedicated_account.clone()
            };
            let (p, u) = split_pool_tagged(&raw);
            let u = u.to_string();
            (!u.is_empty()).then(|| (p.or(self.bind_pool()).unwrap_or("buddy"), u))
        } else {
            None
        };
        if self.is_mixed_whitelist() {
            // 混合白名单：按前缀作用域到指定池。裸条目归属 = Key 的绑定池（bind_pool），
            // 绑定池缺失时防御性归 buddy（旧数据混入兜底）——此前硬编码 buddy，bind=trae
            // /custom 等绑定池 Key 在「绑定池 + 组/标签」组合下裸条目会被错归 buddy
            //（custom 池候选为 cm.id、五池候选为账号 uid，均不在 buddy 域）→ scoped
            // 恒空集 → 绑定池被整体排除、取号必失败（2026-12 审查 H-1）
            let bind_fallback = self.bind_pool().unwrap_or("buddy");
            let scoped: HashSet<String> = self
                .allowed_accounts
                .iter()
                .filter(|u| match split_pool_tagged(u) {
                    (Some(p), _) => p == pool,
                    (None, _) => pool == bind_fallback,
                })
                .map(|u| split_pool_tagged(u).1.to_string())
                .collect();
            match dedicated {
                // 归属池：白名单并入专一账号——预检健康集与取号「dedicated 优先
                // 锁定」一致，避免「专一账号不在勾选集 + 其余全不健康」时被误杀
                Some((dpool, duid)) if dpool == pool => {
                    let mut allowed = scoped;
                    allowed.insert(duid.clone());
                    Some(PoolConstraint { allowed: Some(allowed), dedicated: Some(duid) })
                }
                // 专一锁池：非归属池整体排除（预检判不健康 → 走归属池）
                Some(_) => {
                    Some(PoolConstraint { allowed: Some(HashSet::new()), dedicated: None })
                }
                None => Some(PoolConstraint { allowed: Some(scoped), dedicated: None }),
            }
        } else if self.constrains_pool(pool) {
            // 旧语义：constrains_pool 已判定本池受约束；白名单可空（issue #30
            // 回归修复：空白名单 + 专一时 allowed=None 不限、dedicated 仍锁定，
            // 与重构前 wb_route/trae_pool_constraints 的独立提取行为一致）
            let allowed = (!self.allowed_accounts.is_empty())
                .then(|| self.allowed_accounts.iter().cloned().collect());
            Some(PoolConstraint { allowed, dedicated: dedicated.map(|(_, u)| u) })
        } else {
            None
        }
    }
}

/// 解析 bind_pool 字段为静态池标识（空/非法→None）；buddy-ai（国际版独立池）
/// 随阶段 2 放行；custom（v3 决策 C：绑定 custom = custom 优先 + 不可用按序回退）；
/// codearts（CodeArts 池绑定：前端候选已放行，后端此前缺分支导致归一化为 None
/// 静默退回全局策略——绑定闭环补齐）
pub fn parse_bind_pool(s: &str) -> Option<&'static str> {
    match s.trim().to_lowercase().as_str() {
        "trae" => Some("trae"),
        "buddy" => Some("buddy"),
        "buddy-ai" => Some("buddy-ai"),
        "qoder" => Some("qoder"),
        "codearts" => Some("codearts"),
        "custom" => Some("custom"),
        _ => None,
    }
}

/// 子 Key 按日统计项
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct KeyDailyStat {
    pub date: String,
    pub requests: u64,
}

/// API Key 条目
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ApiKeyEntry {
    /// 唯一标识（前端生成）
    pub id: String,
    /// 展示名
    pub name: String,
    /// 实际 Key 值（ck_xxx / sk-...）
    pub key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 每日请求配额，0 = 不限
    #[serde(default)]
    pub daily_limit: u64,
    /// 创建时间（unix 秒）
    #[serde(default)]
    pub created_at: u64,
    /// 当日用量记账日期（YYYY-MM-DD）
    #[serde(default)]
    pub used_date: String,
    /// 当日已用请求数
    #[serde(default)]
    pub used_today: u64,
    // ── F-35 子 Key 体系（批次3；serde default 兼容旧文件）──
    /// 限定上游账号 uid 白名单（WB 上游 uid；空 = 不限）
    #[serde(default)]
    pub allowed_accounts: Vec<String>,
    /// 调度模式：expire_first（默认）| dedicated
    #[serde(default)]
    pub schedule_mode: String,
    /// 专一模式绑定的上游账号 uid（空 = allowed_accounts 首个）
    #[serde(default)]
    pub dedicated_account: String,
    /// 资源池绑定（issue #25）："" = 跟随全局调度 | "trae" | "buddy"。
    /// 绑定后选池优先级最高（覆盖会话粘性与全局策略），池内约束（白名单/专一）
    /// 随绑定池切换账号体系
    #[serde(default)]
    pub bind_pool: String,
    /// 只调度所选池（默认 false）：仅 bind_pool 非空时有意义；旧落盘 JSON
    /// 无此字段反序列化为 false，存量 Key 维持「优先走所选池 + 回退」语义
    #[serde(default)]
    pub bind_pool_strict: bool,
    /// 按日请求统计（升序，保留最近 90 天）
    #[serde(default)]
    pub daily_stats: Vec<KeyDailyStat>,
    // ── 共享分组/标签绑定（shared-groups-tags-design.md P2，D4/D5；serde default 兼容）──
    /// 共享分组 id 白名单（shg_ 前缀）；空 = 不通过该维度限制。运行时实时展开为
    /// 带池前缀的 uid 并入白名单（D4），与 allowed_tags 同时勾选时取交集（D5）
    #[serde(default)]
    pub allowed_groups: Vec<String>,
    /// 共享标签 id 白名单（tag_ 前缀）；空 = 不通过该维度限制。语义同上
    #[serde(default)]
    pub allowed_tags: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// 数据文件根结构
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ApiKeysFile {
    #[serde(default)]
    pub keys: Vec<ApiKeyEntry>,
    /// 显式关闭鉴权：仅当没有任何启用 Key 时生效（true = 无 Key 放行；默认 false = 无 Key 拒绝）
    #[serde(default)]
    pub auth_disabled: bool,
}

impl Default for ApiKeysFile {
    fn default() -> Self {
        Self { keys: Vec::new(), auth_disabled: false }
    }
}

impl ApiKeyEntry {
    pub fn schedule_mode(&self) -> &str {
        if self.schedule_mode.is_empty() {
            MODE_EXPIRE_FIRST
        } else {
            &self.schedule_mode
        }
    }
}

/// 当日是否仍有配额；跨天自动重置计数
fn quota_left(e: &mut ApiKeyEntry, today: &str) -> Result<(), u64> {
    if e.used_date != today {
        e.used_date = today.to_string();
        e.used_today = 0;
    }
    if e.daily_limit > 0 && e.used_today >= e.daily_limit {
        return Err(e.daily_limit);
    }
    Ok(())
}

/// 按日统计记账：当日项 find-or-insert +1，cap 90 天
fn bump_daily_stats(e: &mut ApiKeyEntry, today: &str) {
    let need_new = e
        .daily_stats
        .last()
        .map(|s| s.date.as_str() != today)
        .unwrap_or(true);
    if need_new {
        e.daily_stats.push(KeyDailyStat {
            date: today.to_string(),
            requests: 0,
        });
        if e.daily_stats.len() > DAILY_STATS_CAP {
            let drop = e.daily_stats.len() - DAILY_STATS_CAP;
            e.daily_stats.drain(0..drop);
        }
    }
    if let Some(s) = e.daily_stats.last_mut() {
        s.requests = s.requests.saturating_add(1);
    }
}

impl ApiKeysFile {
    /// 按呈现的 Key 校验并记账（命中即 +1 + 按日统计）。调用方负责把结果写盘。
    pub fn verify_and_consume(&mut self, presented: &str, today: &str) -> KeyCheck {
        // 常量时间比较（审查 P2-3）：对两侧求 sha256 再比对，避免逐字节提前返回泄露前缀匹配长度
        let digest = |s: &str| {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(s.as_bytes());
            h.finalize()
        };
        let pd = digest(presented);
        let Some(e) = self
            .keys
            .iter_mut()
            .find(|k| k.enabled && digest(&k.key) == pd)
        else {
            return KeyCheck::Invalid;
        };
        if let Err(limit) = quota_left(e, today) {
            return KeyCheck::QuotaExceeded { limit };
        }
        e.used_today += 1;
        bump_daily_stats(e, today);
        KeyCheck::Ok(ResolvedKey::from_entry(e))
    }

    /// 是否存在启用的子 Key（用于判断是否需要鉴权）
    pub fn has_enabled(&self) -> bool {
        self.keys.iter().any(|k| k.enabled)
    }
}

/// 按 Key 条目 id 解析约束快照（WB 路由层每流程调用一次；Key 不存在返回 None）。
/// 锁内直查内存权威副本，仅克隆命中的约束字段（避免整表 clone 的锁持有与内存开销）；
/// 组/标签维度在**锁外**经 org_index 展开（D4）：缓存 miss 的 SQLite 读不得持有
/// KEYS_STATE 全局锁执行（否则阻塞所有并发鉴权与记账）
pub fn constraints_for(data_dir: &Path, key_id: &str) -> Option<ResolvedKey> {
    let mut rk = {
        let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        entry_or_load(&mut reg, data_dir)
            .file
            .keys
            .iter()
            .find(|k| k.id == key_id)
            .map(ResolvedKey::from_entry)
    }?;
    if !rk.allowed_groups.is_empty() || !rk.allowed_tags.is_empty() {
        let idx = super::org_index::get(data_dir);
        rk.apply_org_expansion(&idx);
    }
    Some(rk)
}

/// 按 Key 条目 id 取展示名（请求日志用）：走同一内存权威副本，零磁盘 IO；
/// Key 不存在或匿名返回空串（日志侧显示 "-"）
pub fn key_name_for(data_dir: &Path, key_id: &str) -> String {
    let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
    entry_or_load(&mut reg, data_dir)
        .file
        .keys
        .iter()
        .find(|k| k.id == key_id)
        .map(|e| e.name.clone())
        .unwrap_or_default()
}

/// 按 Key 条目 id 一次性取（展示名, 约束快照）：单锁单遍历合并查询，
/// 供诊断路径（no_healthy_detail）替代 constraints_for + key_name_for 的两次加锁；
/// Key 不存在返回 None（匿名/未知 Key 由调用方兜底仅报池健康数）。
/// 组/标签维度经 org_index 展开（D4）：诊断文案展示的是展开后的生效白名单，
/// 否则组/标签 Key 的 no_healthy 详情会失真为「未约束」状态
pub fn key_snapshot_for(data_dir: &Path, key_id: &str) -> Option<(String, ResolvedKey)> {
    let (name, mut rk) = {
        let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        entry_or_load(&mut reg, data_dir)
            .file
            .keys
            .iter()
            .find(|k| k.id == key_id)
            .map(|e| (e.name.clone(), ResolvedKey::from_entry(e)))
    }?;
    if !rk.allowed_groups.is_empty() || !rk.allowed_tags.is_empty() {
        let idx = super::org_index::get(data_dir);
        rk.apply_org_expansion(&idx);
    }
    Some((name, rk))
}

/// 进程级状态锁 + 内存权威副本（批次 E）：api_keys 的「读-改-写」（verify 记账 +
/// save + flush）全部在同一把锁内完成，保证并发请求计数原子，且替代原
/// 「每请求 load 全表 + 整表替换事务落盘」的写放大（P1-2 / 批次 E）。
static KEYS_STATE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, KeysEntry>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 单个 data_dir 的缓存条目：内存权威副本 + 待落盘脏标记
struct KeysEntry {
    file: ApiKeysFile,
    dirty: bool,
    /// fail-closed 标记：vault 记录存在但反序列化失败时为 true（file 为空表）。
    /// 置位期间 save/modify/flush 一律拒绝落盘——空表是防御性占位而非权威副本，
    /// 整表写回会把 vault 原始记录（虽不可解析但可人工取证修复）销毁
    fail_closed: bool,
}

/// 从 vault 加载 Key 注册表：vault 有记录 → 反序列化返回（加密权威存储）。
/// vault 无记录/不可用 → 读遗留明文存储（SQLite api_keys 表）并尝试一次性迁移
/// 入 vault；迁移失败以遗留库为当前数据源（下次加载重试）。注意（审查 G7）：
/// 迁移成功后遗留库仅为**迁移时点的快照**且不再写入——vault 异常时只能恢复
/// 迁移时点的 Key，迁移后在 vault 中新增/编辑的内容不可从遗留库恢复。
/// 日志只记条数，不落 Key 值。
/// 读失败 fail-closed（docker 批审查修复）：registry_load 原用宽松 ns_get，
/// vault 读失败被折成「无记录」→ 落入下方 legacy 迁移把迁移时点快照写回
/// vault → 迁移后被删 Key 复活、编辑回滚（鉴权面回退）。三态口径：
/// Err → fail-closed 空表（save/modify/flush 三写点拒绝），仅 Ok(None) 走迁移；
/// Ok(Some) 反序列化失败维持既有 fail-closed（M4）。
fn registry_load(data_dir: &Path) -> (ApiKeysFile, bool) {
    // 严格三态（2026-12 合并审查 M1）：vault 读失败 ≠ 无记录——宽松 ns_get 内部
    // .ok().flatten() 把读失败折成 None 后会走下方 legacy 迁移写回，若 vault 写
    // 通道随即恢复，迁移时点快照会覆盖回 vault（迁移后新增/编辑/删除的注册表被
    // 回滚，被删 Key 复活 = 鉴权面回退）。读失败与解析失败同路径 fail-closed：
    // 空表 + fail_closed 标记（save/flush 拒绝落盘），vault 原记录原样保留待人工排查
    match crate::vault::ns_get_checked(data_dir, VAULT_NS, VAULT_KEY) {
        Err(e) => {
            eprintln!(
                "[api_keys] vault 注册表读取失败（fail-closed 返回空表，不触发 legacy 迁移写回，vault 原记录原样保留）: {e}"
            );
            return (ApiKeysFile::default(), true);
        }
        Ok(Some(v)) => {
            match serde_json::from_value::<ApiKeysFile>(v) {
                Ok(f) => return (f, false),
                // 审查修复（M4/H2，对齐 store/migrate.rs）：vault 有记录但解析失败 =
                // 权威存储「状态未知而非不存在」——不得走 legacy 迁移路径把迁移时点
                // 快照覆盖写回 vault（vault 中新增/编辑/删除的 Key 全部回滚，被删 Key
                // 复活属鉴权面回退）。fail-closed 返回空表：无启用 Key 时按缺省
                // auth_disabled=false 拒绝请求（放行仅在显式 auth_disabled 时生效），
                // 服务可经 UI 重建注册表；vault 原记录原样保留待人工排查。
                Err(e) => {
                    eprintln!(
                        "[api_keys] vault 注册表反序列化失败（fail-closed 返回空表，不覆盖 vault 原记录）: {e}"
                    );
                    return (ApiKeysFile::default(), true);
                }
            }
        },
        // vault 确无记录：走下方 legacy 一次性迁移
        Ok(None) => {}
    }
    let legacy = crate::store::docs::api_keys_load(&crate::store::db(data_dir));
    match registry_save(data_dir, &legacy) {
        Ok(()) => {
            if !legacy.keys.is_empty() || legacy.auth_disabled {
                eprintln!(
                    "[api_keys] 已将 {} 个 Key 的注册表从明文存储一次性迁移至 vault（遗留库仅为迁移时快照且不再写入；vault 异常时只能恢复迁移时点的 Key，迁移后在 vault 中新增/编辑的内容不可从遗留库恢复）",
                    legacy.keys.len()
                );
            }
        }
        Err(e) => eprintln!(
            "[api_keys] 迁移至 vault 失败（迁移未完成，遗留明文存储仍为当前数据源，下次加载重试）: {e}"
        ),
    }
    (legacy, false)
}

/// 持久化 Key 注册表到 vault（加密整表单条记录）；SQLite/JSON 明文遗留存储不再写入
fn registry_save(data_dir: &Path, f: &ApiKeysFile) -> Result<(), String> {
    let v = serde_json::to_value(f).map_err(|e| format!("Key 注册表序列化失败: {e}"))?;
    crate::vault::ns_set(data_dir, VAULT_NS, VAULT_KEY, &v)
}

/// fail-closed 条目自愈（第4轮审查 M2 修复）：vault 读失败置 fail_closed=true 后
/// 被 KEYS_STATE 缓存且此前无任何恢复路径——进程启动后首次加载恰逢 vault 瞬时
/// 故障（Windows 文件锁/磁盘抖动）即整进程生命周期注册表恒空表、全部 Key 鉴权
/// 拒绝，vault 恢复也无法自愈（save/modify/flush 三写点全拒），只能重启。改为：
/// fail-closed 条目在访问时重探 vault（全局 5s 节流：vault 持续故障时每次重探
/// 付一次文件打开 IO，鉴权每请求热路径不逐请求排队），成功即替换条目清除标记，
/// 失败维持 fail-closed 待下个窗口重试
static FAIL_CLOSED_LAST_RETRY_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
const FAIL_CLOSED_RETRY_MIN_INTERVAL_SECS: u64 = 5;

/// 节流窗口判定（纯函数，便于确定性单测）：距上次重探不足最小间隔 = 窗口内；
/// 时钟回拨（last > now，checked_sub 为 None）视为满窗口允许重探——saturating_sub
/// 会把回拨钳到 0 变成长期锁死，恰是本修复要消灭的「无法自愈」形态
fn fail_closed_retry_due(now_secs: u64, last_secs: u64) -> bool {
    match now_secs.checked_sub(last_secs) {
        None => true,
        Some(diff) => diff >= FAIL_CLOSED_RETRY_MIN_INTERVAL_SECS,
    }
}

fn retry_fail_closed_entry(
    reg: &mut std::collections::HashMap<std::path::PathBuf, KeysEntry>,
    data_dir: &Path,
) {
    let needs_retry = reg
        .get(&data_dir.to_path_buf())
        .is_some_and(|e| e.fail_closed);
    if !needs_retry {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let prev = FAIL_CLOSED_LAST_RETRY_SECS.load(std::sync::atomic::Ordering::Relaxed);
    if !fail_closed_retry_due(now, prev) {
        return;
    }
    if FAIL_CLOSED_LAST_RETRY_SECS
        .compare_exchange(
            prev,
            now,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return; // 并发线程已抢先发起本轮重探
    }
    let (file, fail_closed) = registry_load(data_dir);
    if let Some(e) = reg.get_mut(&data_dir.to_path_buf()) {
        let recovered = e.fail_closed && !fail_closed;
        e.file = file;
        e.fail_closed = fail_closed;
        if recovered {
            eprintln!("[api_keys] fail-closed 自愈成功：vault 注册表已重新加载，保存/鉴权恢复");
        }
    }
}

/// 锁内取条目：缓存未命中时加载（vault 优先 + 遗留迁移）并插入（首读即缓存）；
/// 已缓存的 fail-closed 条目先经节流重探自愈（retry_fail_closed_entry）
fn entry_or_load<'a>(
    reg: &'a mut std::collections::HashMap<std::path::PathBuf, KeysEntry>,
    data_dir: &'a Path,
) -> &'a mut KeysEntry {
    retry_fail_closed_entry(reg, data_dir);
    reg.entry(data_dir.to_path_buf()).or_insert_with(|| {
        let (file, fail_closed) = registry_load(data_dir);
        KeysEntry {
            file,
            dirty: false,
            fail_closed,
        }
    })
}

/// 读（缓存优先；命令层展示与 constraints_for 均走此处，不再每调用一次 SQLite 读）
pub fn load(data_dir: &Path) -> ApiKeysFile {
    let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
    entry_or_load(&mut reg, data_dir).file.clone()
}

/// 持久化并同步刷新内存权威副本（UI 编辑路径：改动即时生效）。
/// 计数字段（used_today/used_date/daily_stats）以内存权威副本为准合并——前端快照
/// 常携带打开设置页时的旧计数，直接覆盖会系统性回退当日记账（R2；同时消除
/// save 与 flusher 锁外写库交错的窄竞态）。合并后标脏，flusher 兜底再落一次盘
/// 收敛交错窗口；入 vault 失败保留脏标记由 flusher 重试（不静默丢编辑）。
/// fail-closed 拒绝时返回 Err——此前仅 eprintln 静默吞掉，调用方（UI/ccswitch）
/// 收到「保存成功」假象，重启后编辑全部丢失。
pub fn save(data_dir: &Path, f: &ApiKeysFile) -> Result<(), String> {
    let merged = {
        let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_or_load(&mut reg, data_dir);
        // fail-closed：vault 记录不可解析（或读取失败，2026-12 复审 Low-2 注释
        // 收口——两种形态进 KEYS_STATE 后进程内同等粘滞、无缓存失效重探路径）
        // 时空表不是权威副本，整表写回会销毁 vault 原始记录——拒绝本次保存
        //（内存也不更新，避免「看似保存成功、重启后全丢」），等人工修复 vault
        // 后重启进程自愈。瞬时读故障同口径属 fail-closed 有意取舍（宁可 UI
        // 持续报错也不拿空表冒充权威副本）
        if entry.fail_closed {
            eprintln!(
                "[api_keys] save 被拒绝：vault 注册表反序列化失败处于 fail-closed 状态，禁止空表写回覆盖原始记录（请人工修复 vault 后重启）: {}",
                data_dir.display()
            );
            return Err(
                "API Key 注册表处于保护状态（vault 记录不可解析），本次保存未生效；\
                 请人工修复 vault 后重启应用再试"
                    .to_string(),
            );
        }
        let mut nf = f.clone();
        for k in &mut nf.keys {
            if let Some(cur) = entry.file.keys.iter().find(|c| c.id == k.id) {
                k.used_today = cur.used_today;
                k.used_date = cur.used_date.clone();
                k.daily_stats = cur.daily_stats.clone();
            }
        }
        entry.file = nf.clone();
        entry.dirty = true;
        nf
    };
    if let Err(e) = registry_save(data_dir, &merged) {
        // 内存已生效且已标脏，flusher 将重试落盘——非致命，不阻断调用方
        eprintln!("[api_keys] save 入 vault 失败（内存已生效，flusher 将重试）: {e}");
    }
    Ok(())
}

/// 原子修改（命令层引用清理路径用）：全程持 KEYS_STATE 锁，对内存权威副本执行
/// f（返回是否变更），变更则标脏并锁外落盘。替代「load → 改 → save」的
/// 读-改-写窗口——save 合并仅保护计数字段，约束字段（allowed_groups/
/// allowed_tags 等）与并发 UI 编辑互为 last-writer-wins；本方法与 UI save /
/// 鉴权记账在同一把锁内串行化，无互覆。返回是否发生了变更。
pub fn modify<F: FnOnce(&mut ApiKeysFile) -> bool>(data_dir: &Path, f: F) -> bool {
    let snapshot = {
        let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_or_load(&mut reg, data_dir);
        // fail-closed：同 save，拒绝把空表当权威副本写回 vault
        if entry.fail_closed {
            eprintln!(
                "[api_keys] modify 被拒绝：vault 注册表反序列化失败处于 fail-closed 状态，禁止空表写回覆盖原始记录（请人工修复 vault 后重启）: {}",
                data_dir.display()
            );
            return false;
        }
        if !f(&mut entry.file) {
            return false;
        }
        entry.dirty = true;
        entry.file.clone()
    };
    if let Err(e) = registry_save(data_dir, &snapshot) {
        eprintln!("[api_keys] modify 入 vault 失败（内存已生效，flusher 将重试）: {e}");
    }
    true
}

/// 鉴权记账原子操作：锁内 verify_and_consume（内存副本），命中即标脏；
/// SQLite 落盘由 flusher（2s）/ stop 时 flush_dirty 统一执行。
/// auth 中间件每请求调用本函数，禁止绕开 KEYS_STATE 直接 load+save。
/// 组/标签展开在**锁外**进行：org_index 缓存 miss 的 SQLite 读不占 KEYS_STATE 锁
/// （锁内展开会阻塞所有并发鉴权；锁外对 OrgIndex 快照展开与锁内语义一致——
/// 展开源是同一份缓存快照，不存在锁保护的状态）。
pub fn verify_and_consume_locked(data_dir: &Path, presented: &str, today: &str) -> KeyCheck {
    let (mut r, needs_expand) = {
        let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_or_load(&mut reg, data_dir);
        let r = entry.file.verify_and_consume(presented, today);
        let needs_expand = match &r {
            KeyCheck::Ok(rk) => !rk.allowed_groups.is_empty() || !rk.allowed_tags.is_empty(),
            _ => false,
        };
        // 仅记账命中（Ok）产生持久化需求；Invalid / QuotaExceeded（提前返回不改计数）无写盘
        if matches!(r, KeyCheck::Ok(_)) {
            entry.dirty = true;
        }
        (r, needs_expand)
    };
    // 组/标签维度实时展开（D4）：org_index 缓存读（TTL 5s + 写路径失效），
    // 展开并入 ResolvedKey 后随请求扩展下发，下游 pool_constraints 无感知
    if needs_expand {
        if let KeyCheck::Ok(ref mut rk) = r {
            let idx = super::org_index::get(data_dir);
            rk.apply_org_expansion(&idx);
        }
    }
    r
}

/// 落盘脏副本（flusher 线程 2s 一次 + stop / 退出时调用）；成功入 vault 返回 true，
/// 无脏副本或写入失败返回 false。锁内只取快照，vault 写入在锁外执行；
/// 写失败恢复脏标记由 flusher 下轮重试（R3，不静默丢当批计数）
pub fn flush_dirty(data_dir: &Path) -> bool {
    let snapshot = {
        let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        match reg.get_mut(&data_dir.to_path_buf()) {
            Some(e) if e.dirty => {
                // fail-closed：空表不是权威副本，拒绝落盘且保留脏标记，
                // 防空表整表写回销毁 vault 原始记录
                if e.fail_closed {
                    // 日志节流（60s 一次）：flusher 2s 一轮，不节流会在 fail-closed
                    // 期间只要有人触发记账就每 2 秒刷一条 stderr
                    const THROTTLE_SECS: u64 = 60;
                    static LAST_LOG: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let prev = LAST_LOG.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(prev) >= THROTTLE_SECS
                        && LAST_LOG
                            .compare_exchange(
                                prev,
                                now,
                                std::sync::atomic::Ordering::Relaxed,
                                std::sync::atomic::Ordering::Relaxed,
                            )
                            .is_ok()
                    {
                        eprintln!(
                            "[api_keys] flush 被拒绝：fail-closed 状态禁止空表写回（60s 节流）: {}",
                            data_dir.display()
                        );
                    }
                    return false;
                }
                e.dirty = false;
                Some(e.file.clone())
            }
            _ => None,
        }
    };
    match snapshot {
        Some(f) => {
            let ok = registry_save(data_dir, &f).is_ok();
            if !ok {
                let mut reg = KEYS_STATE.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(e) = reg.get_mut(&data_dir.to_path_buf()) {
                    e.dirty = true;
                }
                eprintln!("[api_keys] flush 入 vault 失败（已恢复脏标记待重试）: {}", data_dir.display());
            }
            ok
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 从 vault 直接读注册表（验证加密持久层可见性；KEYS_STATE 缓存绕开）
    fn vault_file(dir: &Path) -> ApiKeysFile {
        let v = crate::vault::ns_get(dir, VAULT_NS, VAULT_KEY).expect("vault 应有注册表记录");
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn legacy_sqlite_one_time_migration_to_vault() {
        // 遗留明文存储（SQLite api_keys 表）有数据、vault 为空 → 首次 load 迁移入 vault
        let dir = std::env::temp_dir().join(format!("twa_keys_migrate_{}", std::process::id()));
        let mut f = ApiKeysFile::default();
        f.keys.push(entry("k1", "ck-legacy", true, 3));
        crate::store::docs::api_keys_save(&crate::store::db(&dir), &f).unwrap();
        let loaded = load(&dir); // 触发迁移（KEYS_STATE 缓存未预热）
        assert_eq!(loaded.keys[0].key, "ck-legacy");
        // vault 已有迁移记录；遗留库保留兜底（不再写入但不删除）
        let vaulted = vault_file(&dir);
        assert_eq!(vaulted.keys[0].key, "ck-legacy");
        assert_eq!(
            crate::store::docs::api_keys_load(&crate::store::db(&dir)).keys.len(),
            1,
            "遗留库保留兜底，防 vault 异常丢 Key"
        );
        // 迁移后的编辑走 vault，遗留库不再写入（旧值保持不变）
        let mut f2 = load(&dir);
        f2.keys[0].name = "renamed-in-vault".into();
        let _ = save(&dir, &f2);
        let _ = flush_dirty(&dir);
        assert_eq!(vault_file(&dir).keys[0].name, "renamed-in-vault");
        assert_eq!(
            crate::store::docs::api_keys_load(&crate::store::db(&dir)).keys[0].name,
            "k1",
            "遗留库为迁移时快照，不再被后续编辑覆盖"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fail_closed_entry_recovers_after_vault_restored() {
        // 第4轮审查 M2 回归：fail-closed 缓存条目必须在 vault 恢复后自愈——
        // 原实现无任何重探路径，首读撞上 vault 瞬时故障即整进程生命周期
        // 注册表恒空表、全部 Key 鉴权拒绝，只能重启
        let dir = std::env::temp_dir().join(format!("twa_keys_fc_rec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // 种一个「vault 记录存在但不可解析」的形态（数组 ≠ 注册表结构）
        crate::vault::ns_set(&dir, VAULT_NS, VAULT_KEY, &serde_json::json!([1, 2, 3])).unwrap();
        // 清掉本 dir 的既有缓存并重置全局节流时间戳（防同进程其他测试/运行残留）
        KEYS_STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&dir);
        FAIL_CLOSED_LAST_RETRY_SECS.store(0, std::sync::atomic::Ordering::Relaxed);

        // 首次 load：fail-closed 空表
        let f1 = load(&dir);
        assert!(f1.keys.is_empty(), "vault 记录不可解析时必须返回空表");

        // fail-closed 期间保存被拒绝（空表不得整表写回销毁 vault 原始记录）
        let mut blocked = ApiKeysFile::default();
        blocked.keys.push(entry("k1", "ck-x", true, 0));
        assert!(save(&dir, &blocked).is_err(), "fail-closed 期间保存必须被拒绝");
        // 此调用内部已发起一次重探（vault 仍坏，维持 fail-closed）

        // 修复 vault：写入可解析注册表
        let mut good = ApiKeysFile::default();
        good.keys.push(entry("k2", "ck-good", true, 0));
        registry_save(&dir, &good).unwrap();

        // 窗口重置后 load 重探自愈（节流窗口判定不在此测——真实时钟在并行测试
        // 负载下两次调用间隔可超 5s 致断言不稳定，窗口语义由
        // fail_closed_retry_due 纯函数单测锚定）
        FAIL_CLOSED_LAST_RETRY_SECS.store(0, std::sync::atomic::Ordering::Relaxed);
        let f3 = load(&dir);
        assert_eq!(f3.keys.len(), 1, "vault 修复后 fail-closed 条目必须自愈");
        assert_eq!(f3.keys[0].key, "ck-good");

        // 自愈后保存链路恢复
        let mut f4 = load(&dir);
        f4.keys[0].name = "renamed".into();
        assert!(save(&dir, &f4).is_ok(), "自愈后保存应恢复");
        let _ = flush_dirty(&dir);
        assert_eq!(vault_file(&dir).keys[0].name, "renamed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fail_closed_retry_due_throttle_window() {
        // 节流窗口纯函数语义（确定性，无时钟依赖）：间隔 <5s 拦截，≥5s 放行
        assert!(!fail_closed_retry_due(1000, 999), "1s 前刚重探不得重探");
        assert!(!fail_closed_retry_due(1000, 996), "4s 窗口内不得重探");
        assert!(fail_closed_retry_due(1000, 0), "从未重探（0）允许重探");
        assert!(fail_closed_retry_due(1000, 995), "恰好满 5s 允许重探");
        assert!(fail_closed_retry_due(1000, 900), "超窗口允许重探");
        // 时钟回拨（last > now）：saturating_sub 防下溢，按满窗口处理允许重探
        assert!(fail_closed_retry_due(100, 900), "时钟回拨时允许重探");
    }

    fn entry(id: &str, key: &str, enabled: bool, limit: u64) -> ApiKeyEntry {
        ApiKeyEntry {
            id: id.into(),
            name: id.into(),
            key: key.into(),
            enabled,
            daily_limit: limit,
            created_at: 0,
            used_date: String::new(),
            used_today: 0,
            allowed_accounts: vec![],
            schedule_mode: String::new(),
            dedicated_account: String::new(),
            bind_pool: String::new(),
            bind_pool_strict: false,
            daily_stats: vec![],
            allowed_groups: vec![],
            allowed_tags: vec![],
        }
    }

    #[test]
    fn verify_matches_enabled_key_and_counts() {
        let mut f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", true, 0)],
            auth_disabled: false,
        };
        assert!(matches!(f.verify_and_consume("ck-a", "2026-09-09"), KeyCheck::Ok(r) if r.id == "k1"));
        assert_eq!(f.keys[0].used_today, 1);
        assert_eq!(f.keys[0].used_date, "2026-09-09");
        assert_eq!(f.keys[0].daily_stats.len(), 1);
        assert_eq!(f.keys[0].daily_stats[0].requests, 1);
    }

    #[test]
    fn verify_rejects_disabled_or_unknown() {
        let mut f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", false, 0), entry("k2", "ck-b", true, 0)],
            auth_disabled: false,
        };
        assert!(matches!(f.verify_and_consume("ck-a", "d"), KeyCheck::Invalid));
        assert!(matches!(f.verify_and_consume("ck-c", "d"), KeyCheck::Invalid));
    }

    #[test]
    fn quota_blocks_at_limit_and_resets_next_day() {
        let mut f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", true, 2)],
            auth_disabled: false,
        };
        assert!(matches!(f.verify_and_consume("ck-a", "d1"), KeyCheck::Ok(_)));
        assert!(matches!(f.verify_and_consume("ck-a", "d1"), KeyCheck::Ok(_)));
        assert!(matches!(
            f.verify_and_consume("ck-a", "d1"),
            KeyCheck::QuotaExceeded { limit: 2 }
        ));
        // 跨天重置
        assert!(matches!(f.verify_and_consume("ck-a", "d2"), KeyCheck::Ok(_)));
        assert_eq!(f.keys[0].used_today, 1);
        // 按日统计：两天各一项
        assert_eq!(f.keys[0].daily_stats.len(), 2);
        assert_eq!(f.keys[0].daily_stats[1].requests, 1);
    }

    #[test]
    fn daily_stats_capped_at_90() {
        let mut f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", true, 0)],
            auth_disabled: false,
        };
        for i in 0..120 {
            let date = format!("d{i}");
            let _ = f.verify_and_consume("ck-a", &date);
        }
        assert_eq!(f.keys[0].daily_stats.len(), 90);
        assert_eq!(f.keys[0].daily_stats[0].date, "d30");
    }

    #[test]
    fn resolved_key_defaults_and_constraints() {
        let mut e = entry("k1", "ck-a", true, 0);
        assert_eq!(e.schedule_mode(), MODE_EXPIRE_FIRST);
        e.schedule_mode = MODE_DEDICATED.into();
        e.allowed_accounts = vec!["wb-1".into()];
        assert_eq!(e.schedule_mode(), MODE_DEDICATED);
    }

    #[test]
    fn bind_pool_parse_and_pool_scope() {
        // 未绑定：跟随全局调度，F-35 约束仅作用于 buddy 池（旧语义兼容）
        let mut e = entry("k1", "ck-a", true, 0);
        assert_eq!(parse_bind_pool(&e.bind_pool), None);
        let mut rk = constraints_of(&e);
        assert_eq!(rk.bind_pool(), None);
        assert!(rk.constrains_pool("buddy"), "旧 Key 白名单仍仅作用 buddy");
        assert!(!rk.constrains_pool("trae"), "旧 Key 白名单绝不能波及 trae");

        // 绑定 trae：约束切换到 trae 池
        e.bind_pool = "Trae".into(); // 大小写归一
        rk = constraints_of(&e);
        assert_eq!(rk.bind_pool(), Some("trae"));
        assert!(rk.constrains_pool("trae"));
        assert!(!rk.constrains_pool("buddy"));

        // 绑定 buddy
        e.bind_pool = "buddy".into();
        rk = constraints_of(&e);
        assert_eq!(rk.bind_pool(), Some("buddy"));
        assert!(rk.constrains_pool("buddy"));
        assert!(!rk.constrains_pool("trae"));

        // 绑定 qoder：约束仅作用 qoder 池（qoder_route 以 pool_constraints("qoder") 取约束）
        e.bind_pool = "Qoder".into();
        rk = constraints_of(&e);
        assert_eq!(rk.bind_pool(), Some("qoder"));
        assert!(rk.constrains_pool("qoder"));
        assert!(!rk.constrains_pool("trae"));
        assert!(!rk.constrains_pool("buddy"));

        // 非法值视为未绑定
        e.bind_pool = "openai".into();
        assert_eq!(parse_bind_pool(&e.bind_pool), None);
    }

    /// 从条目构造约束快照（模拟 verify_and_consume / constraints_for 的字段拷贝）
    fn constraints_of(e: &ApiKeyEntry) -> ResolvedKey {
        ResolvedKey::from_entry(e)
    }

    #[test]
    fn roundtrip_preserves_bind_pool() {
        let dir = std::env::temp_dir().join(format!("twa_keys_bind_{}", std::process::id()));
        let mut f = ApiKeysFile::default();
        let mut e = entry("k1", "ck-x", true, 0);
        e.bind_pool = "trae".into();
        f.keys.push(e);
        let _ = save(&dir, &f);
        let loaded = load(&dir);
        assert_eq!(loaded.keys[0].bind_pool, "trae");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serde_compat_old_entry_without_bind_pool() {
        // 旧版本落盘 JSON 无 bind_pool 字段：serde default 反序列化为空串（跟随全局调度）
        let old = r#"{"id":"k1","name":"旧 Key","key":"ck-x","enabled":true,
                      "daily_limit":5,"created_at":1,"used_date":"2026-01-01","used_today":2}"#;
        let e: ApiKeyEntry = serde_json::from_str(old).unwrap();
        assert_eq!(e.bind_pool, "");
        assert_eq!(parse_bind_pool(&e.bind_pool), None);
        assert_eq!(e.schedule_mode(), MODE_EXPIRE_FIRST);
        // 未来版本新增未知字段：serde 默认忽略，不报错
        let fut = r#"{"id":"k2","name":"n","key":"ck-y","enabled":true,"future_field":1}"#;
        let e2: ApiKeyEntry = serde_json::from_str(fut).unwrap();
        assert_eq!(e2.bind_pool, "");

        // bind_pool_strict 缺字段（旧数据）：反序列化为 false = 优先走所选池 + 回退，
        // 存量 Key 行为不变；显式 true 时快照携带（供 dispatch 读）
        let e3: ApiKeyEntry = serde_json::from_str(old).unwrap();
        assert!(!e3.bind_pool_strict);
        let strict_json = r#"{"id":"k3","name":"n","key":"ck-z","enabled":true,
                      "bind_pool":"trae","bind_pool_strict":true}"#;
        let e4: ApiKeyEntry = serde_json::from_str(strict_json).unwrap();
        assert!(e4.bind_pool_strict);
        assert_eq!(ResolvedKey::from_entry(&e4).bind_pool_strict, true);
        assert!(!ResolvedKey::from_entry(&e3).bind_pool_strict);
    }

    #[test]
    fn verify_and_consume_returns_bind_pool() {
        // 鉴权记账返回的约束快照必须携带 bind_pool（供 dispatch/wb_route 读取）
        let mut f = ApiKeysFile::default();
        let mut e = entry("k1", "ck-a", true, 0);
        e.bind_pool = "buddy".into();
        e.allowed_accounts = vec!["b1".into()];
        f.keys.push(e);
        match f.verify_and_consume("ck-a", "2026-09-22") {
            KeyCheck::Ok(rk) => {
                assert_eq!(rk.bind_pool(), Some("buddy"));
                assert!(rk.constrains_pool("buddy"));
                assert!(!rk.constrains_pool("trae"));
            }
            _ => panic!("命中 Key 应返回 Ok"),
        }
        // 未绑定 Key：快照 bind_pool 为空串，constrains_pool 维持旧语义（仅 WB 池）
        let mut f2 = ApiKeysFile::default();
        f2.keys.push(entry("k2", "ck-b", true, 0));
        match f2.verify_and_consume("ck-b", "2026-09-22") {
            KeyCheck::Ok(rk) => {
                assert_eq!(rk.bind_pool(), None);
                assert!(rk.constrains_pool("buddy"));
                assert!(!rk.constrains_pool("trae"));
            }
            _ => panic!("命中 Key 应返回 Ok"),
        }
    }

    #[test]
    fn roundtrip_with_defaults() {
        let dir = std::env::temp_dir().join(format!("twa_keys_test_{}", std::process::id()));
        let mut f = ApiKeysFile::default();
        let mut e = entry("k1", "ck-x", true, 5);
        e.allowed_accounts = vec!["wb-9".into()];
        e.schedule_mode = MODE_DEDICATED.into();
        e.dedicated_account = "wb-9".into();
        f.keys.push(e);
        let _ = save(&dir, &f);
        let loaded = load(&dir);
        // 非空文件原样读盘
        assert_eq!(loaded.keys.len(), 1);
        assert_eq!(loaded.keys[0].daily_limit, 5);
        assert_eq!(loaded.keys[0].allowed_accounts, vec!["wb-9"]);
        assert_eq!(loaded.keys[0].schedule_mode(), MODE_DEDICATED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ==================== 批次 E：内存权威副本 + 延迟落盘 ====================

    #[test]
    fn flush_persists_only_after_consume() {
        // Invalid 路径不标脏；命中记账标脏，flush_dirty 落库后存储可见
        let dir = std::env::temp_dir().join(format!("twa_keys_flush_{}", std::process::id()));
        let f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", true, 0)],
            auth_disabled: false,
        };
        let _ = save(&dir, &f);
        // R2：save 合并后标脏，由 flusher 兜底收敛一次
        assert!(flush_dirty(&dir), "save 标脏由 flusher 收敛");
        assert!(!flush_dirty(&dir), "收敛后无脏标记不应落盘");
        assert!(matches!(
            verify_and_consume_locked(&dir, "ck-wrong", "d1"),
            KeyCheck::Invalid
        ));
        assert!(!flush_dirty(&dir), "Invalid 路径不应标脏");
        assert!(matches!(
            verify_and_consume_locked(&dir, "ck-a", "d1"),
            KeyCheck::Ok(_)
        ));
        // 落盘前 vault 仍是旧值、内存副本已是新值（缓存权威语义）；
        // 直接调 vault_file（从 vault 记录读）验证持久层是否可见
        let mid_store = vault_file(&dir);
        assert_eq!(mid_store.keys[0].used_today, 0, "flush 前不应写库");
        assert_eq!(load(&dir).keys[0].used_today, 1, "内存副本已记账");
        // flush 后持久层与内存一致
        assert!(flush_dirty(&dir), "记账后应标脏并落盘");
        let updated = vault_file(&dir);
        assert_eq!(updated.keys[0].used_today, 1, "flush 后应写库");
        assert!(!flush_dirty(&dir), "flush 后脏标记清除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refreshes_cache_immediately() {
        // UI 编辑路径：save 持久化 + 缓存同步刷新，load 立即读到新值
        let dir = std::env::temp_dir().join(format!("twa_keys_save_cache_{}", std::process::id()));
        let mut f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", true, 0)],
            auth_disabled: false,
        };
        let _ = save(&dir, &f);
        assert_eq!(load(&dir).keys.len(), 1);
        // R2 计数合并：save 携带旧快照（used_today=0）不得回退内存已记账的计数
        let _ = verify_and_consume_locked(&dir, "ck-a", "d1");
        f.keys[0].name = "renamed".into();
        let _ = save(&dir, &f);
        let loaded = load(&dir);
        assert_eq!(loaded.keys[0].name, "renamed", "编辑字段生效");
        assert_eq!(loaded.keys[0].used_today, 1, "旧快照不得回退内存计数");
        assert_eq!(loaded.keys[0].used_date, "d1");
        // save 合并后标脏 → flusher 兜底落一次盘收敛（再 flush 应无脏）
        assert!(flush_dirty(&dir), "save 后应标脏由 flusher 收敛");
        let stored = vault_file(&dir);
        assert_eq!(stored.keys[0].name, "renamed");
        assert_eq!(stored.keys[0].used_today, 1, "落盘含合并后的计数");
        assert!(!flush_dirty(&dir), "收敛后脏标记清除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ==================== issue #30 混合白名单 ====================

    #[test]
    fn split_pool_tagged_parses_prefix() {
        assert_eq!(split_pool_tagged("trae:t1"), (Some("trae"), "t1"));
        assert_eq!(split_pool_tagged("Trae:t1"), (Some("trae"), "t1"));
        assert_eq!(split_pool_tagged("buddy:b1"), (Some("buddy"), "b1"));
        assert_eq!(split_pool_tagged("qoder:q1"), (Some("qoder"), "q1"));
        // 裸 uid / 非法前缀（"openai:x" 中 openai 非法 → 整串视为裸 uid）
        assert_eq!(split_pool_tagged("t1"), (None, "t1"));
        assert_eq!(split_pool_tagged("openai:x"), (None, "openai:x"));
    }

    #[test]
    fn pool_constraints_empty_whitelist_is_none() {
        let mut e = entry("k1", "ck-a", true, 0);
        e.allowed_accounts = vec![];
        e.dedicated_account = String::new();
        let rk = constraints_of(&e);
        assert!(rk.pool_constraints("trae").is_none());
        assert!(rk.pool_constraints("buddy").is_none());
    }

    /// D4/D5 验收：组/标签展开并入白名单——交集语义、池前缀作用域、
    /// 空展开 = 排除该池（非「不限」）
    #[test]
    fn pool_constraints_org_expansion_intersection_and_empty_excludes() {
        use super::super::org_index::OrgIndex;
        let mut e = entry("k1", "ck-a", true, 0);
        e.allowed_groups = vec!["shg_a".into()];
        e.allowed_tags = vec!["tag_1".into()];

        let idx = OrgIndex {
            group_members: [(
                "shg_a".to_string(),
                vec!["u1".to_string(), "wb-2".to_string()],
            )]
            .into_iter()
            .collect(),
            account_tags: [("u1".to_string(), vec!["tag_1".to_string()])]
                .into_iter()
                .collect(),
        };
        let mut rk = constraints_of(&e);
        rk.apply_org_expansion(&idx);
        // 交集：仅 u1 同时满足（trae: 前缀）
        let trae = rk.pool_constraints("trae").unwrap();
        let allowed = trae.allowed.unwrap();
        assert!(allowed.contains("u1"), "交集命中: {allowed:?}");
        // wb-2 无标签 → 交集排除 → buddy 池空集（排除而非不限）
        let buddy = rk.pool_constraints("buddy").unwrap();
        assert!(buddy.allowed.unwrap().is_empty(), "无交集成员的池应被排除");

        // 空展开（组内无人带标签）：仍受约束 → 全池空集，走 no_healthy_account
        let idx_empty = OrgIndex {
            group_members: [("shg_a".to_string(), vec!["u9".to_string()])]
                .into_iter()
                .collect(),
            account_tags: Default::default(),
        };
        let mut rk2 = constraints_of(&e);
        rk2.apply_org_expansion(&idx_empty);
        let c2 = rk2.pool_constraints("trae").unwrap();
        assert!(c2.allowed.unwrap().is_empty(), "空展开 = 排除，非不限");

        // 无组/标签配置：org 维度不参与约束（回归既有语义）
        let mut e3 = entry("k3", "ck-c", true, 0);
        e3.allowed_accounts = vec!["b1".into()];
        let rk3 = constraints_of(&e3);
        assert!(rk3.pool_constraints("trae").is_none());
    }

    #[test]
    fn pool_constraints_empty_whitelist_keeps_dedicated() {
        // 回归修复（审查 #1）：空白名单 + 专一 → allowed=None 不限、dedicated 仍锁定
        // （旧 wb_route/trae_pool_constraints 独立提取语义），不得被「白名单空 → None」吞掉
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.allowed_accounts = vec![];
        e.dedicated_account = "b9".into();
        let rk = constraints_of(&e);
        // bind=""：白名单仅作用 buddy 池（F-35），buddy=(不限, b9)、trae 不受限
        let c = rk.pool_constraints("buddy").expect("buddy 专一约束应保留");
        assert!(c.allowed.is_none(), "空白名单 = 不限，不得变成空集排除");
        assert_eq!(c.dedicated.as_deref(), Some("b9"));
        assert!(rk.pool_constraints("trae").is_none());

        // bind="trae"：约束转到 trae 池
        e.bind_pool = "trae".into();
        e.dedicated_account = "t9".into();
        let rk = constraints_of(&e);
        let c = rk.pool_constraints("trae").expect("trae 专一约束应保留");
        assert!(c.allowed.is_none());
        assert_eq!(c.dedicated.as_deref(), Some("t9"));
        assert!(rk.pool_constraints("buddy").is_none());
    }

    /// 2026-12 审查 H-1 回归：混合白名单（组/标签已配置）下裸条目归属 = 绑定池，
    /// 不再硬编码 buddy——bind=custom 时裸 cm.id 必须进 custom 池 scoped 集
    /// （否则 scoped 恒空 → custom 被整体排除 → 取号必失败）；
    /// bind=trae 的裸账号 uid 同口径；未绑定时保持旧兜底 buddy。
    #[test]
    fn pool_constraints_mixed_naked_entries_scope_to_bind_pool() {
        use super::super::org_index::OrgIndex;
        // bind=custom：裸 cm.id 条目 + 组标签（org 展开置 org_constrained → 混合分支）
        let mut e = entry("k1", "ck-a", true, 0);
        e.bind_pool = "custom".into();
        e.allowed_accounts = vec!["cm-abc123".into()];
        e.allowed_groups = vec!["shg_x".into()];
        let idx = OrgIndex {
            group_members: [("shg_x".to_string(), vec!["cm-abc123".to_string()])]
                .into_iter()
                .collect(),
            account_tags: Default::default(),
        };
        let mut rk = constraints_of(&e);
        rk.apply_org_expansion(&idx);
        let c = rk.pool_constraints("custom").expect("custom 约束应存在");
        let allowed = c.allowed.expect("混合白名单 → Some");
        assert!(
            allowed.contains("cm-abc123"),
            "裸 cm.id 应归绑定池 custom: {allowed:?}"
        );
        // buddy 池：scoped 空 = 排除（裸条目不再错归 buddy）
        let b = rk.pool_constraints("buddy").unwrap();
        assert!(b.allowed.unwrap().is_empty());

        // bind=trae：裸 uid 归 trae（同款错配修复）
        let mut e2 = entry("k2", "ck-b", true, 0);
        e2.bind_pool = "trae".into();
        e2.allowed_accounts = vec!["t1".into()];
        e2.allowed_groups = vec!["shg_x".into()];
        let mut rk2 = constraints_of(&e2);
        rk2.apply_org_expansion(&idx);
        let c2 = rk2.pool_constraints("trae").unwrap();
        assert!(c2.allowed.expect("非空").contains("t1"));

        // bind=""：裸条目保持旧兜底 buddy（防御旧数据语义不变）
        let mut e3 = entry("k3", "ck-c", true, 0);
        e3.allowed_accounts = vec!["b1".into()];
        e3.allowed_groups = vec!["shg_x".into()];
        let mut rk3 = constraints_of(&e3);
        rk3.apply_org_expansion(&idx);
        let c3 = rk3.pool_constraints("buddy").unwrap();
        assert!(c3.allowed.expect("非空").contains("b1"));

        // bind=custom + 专一模式：裸 dedicated uid 归属池 = custom（非归属池整体排除）
        let mut e4 = entry("k4", "ck-d", true, 0);
        e4.bind_pool = "custom".into();
        e4.schedule_mode = MODE_DEDICATED.into();
        e4.allowed_accounts = vec!["cm-abc123".into()];
        e4.dedicated_account = "cm-def456".into();
        e4.allowed_groups = vec!["shg_x".into()];
        let mut rk4 = constraints_of(&e4);
        rk4.apply_org_expansion(&idx);
        let c4 = rk4.pool_constraints("custom").unwrap();
        assert_eq!(c4.dedicated.as_deref(), Some("cm-def456"));
        assert!(c4.allowed.expect("归属池并入专一").contains("cm-def456"));
        // 非 custom 池整体排除
        let t4 = rk4.pool_constraints("trae").unwrap();
        assert!(t4.allowed.unwrap().is_empty());
    }

    #[test]
    fn pool_constraints_prefixed_dedicated_without_whitelist_prefixes() {
        // bind="" + 带池前缀专一账号 + 白名单无前缀条目：此前 is_mixed_whitelist
        // 仅看白名单条目，落入 legacy 分支后 dpool 被丢弃——trae 池锁定静默丢失
        //（constrains_pool=false 返回 None）、buddy 池拿到错池 uid 必然 no healthy
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.dedicated_account = "trae:t1".into();
        let rk = constraints_of(&e);
        // 归属池 trae：白名单空（scoped 零条目）+ 专一并入 → 可取号且锁定
        let t = rk.pool_constraints("trae").expect("trae 池应有专一约束");
        assert_eq!(t.dedicated.as_deref(), Some("t1"));
        assert!(t.allowed.expect("归属池白名单并入专一").contains("t1"));
        // buddy 池：非归属池整体排除（不得拿到错池 uid）
        let b = rk.pool_constraints("buddy").unwrap();
        assert!(b.allowed.unwrap().is_empty());
        assert!(b.dedicated.is_none(), "buddy 池不得继承错池专一");
    }

    #[test]
    fn pool_constraints_legacy_dedicated_unchanged() {
        // 旧数据全裸 uid + 专一：不进混合分支，legacy 语义保持（白名单+专一锁定）
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.dedicated_account = "b1".into();
        let rk = constraints_of(&e);
        let b = rk.pool_constraints("buddy").expect("buddy 应被约束");
        assert_eq!(b.dedicated.as_deref(), Some("b1"));
        assert!(rk.pool_constraints("trae").is_none(), "旧 Key 专一不得波及 trae");
    }

    #[test]
    fn pool_constraints_legacy_unbound_only_buddy() {
        // 旧数据全裸 uid + bind=""：仅约束 buddy 池，trae 不受限（F-35 红线）
        let mut e = entry("k1", "ck-a", true, 0);
        e.allowed_accounts = vec!["b1".into()];
        let rk = constraints_of(&e);
        let c = rk.pool_constraints("buddy").expect("buddy 应被约束");
        assert!(c.allowed.is_some_and(|a| a.contains("b1") && a.len() == 1));
        assert!(c.dedicated.is_none());
        assert!(rk.pool_constraints("trae").is_none(), "旧 Key 白名单不得波及 trae");
    }

    #[test]
    fn pool_constraints_bound_pools_unchanged() {
        // 绑定 trae：裸 uid 约束 trae；buddy 不受限
        let mut e = entry("k1", "ck-a", true, 0);
        e.bind_pool = "trae".into();
        e.allowed_accounts = vec!["t1".into(), "t2".into()];
        e.schedule_mode = MODE_DEDICATED.into();
        e.dedicated_account = "t2".into();
        let rk = constraints_of(&e);
        let c = rk.pool_constraints("trae").expect("trae 应被约束");
        let a = c.allowed.expect("白名单应为 Some");
        assert!(a.contains("t1") && a.contains("t2"));
        assert_eq!(c.dedicated.as_deref(), Some("t2"));
        assert!(rk.pool_constraints("buddy").is_none());

        // 绑定 buddy：对称
        e.bind_pool = "buddy".into();
        e.allowed_accounts = vec!["b1".into()];
        e.dedicated_account = String::new();
        let rk = constraints_of(&e);
        let c = rk.pool_constraints("buddy").expect("buddy 应被约束");
        assert!(c.allowed.is_some_and(|a| a.contains("b1")));
        assert_eq!(c.dedicated.as_deref(), Some("b1"), "专一空 dedicated 回退 allowed 首个");
        assert!(rk.pool_constraints("trae").is_none());
    }

    #[test]
    fn pool_constraints_mixed_scopes_per_pool() {
        // 混合白名单：trae/buddy 前缀条目各自作用域
        let mut e = entry("k1", "ck-a", true, 0);
        e.allowed_accounts = vec!["trae:t1".into(), "buddy:b1".into(), "buddy:b2".into()];
        let rk = constraints_of(&e);
        assert!(rk.is_mixed_whitelist());

        let ct = rk.pool_constraints("trae").expect("trae 应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1") && a.len() == 1));
        assert!(ct.dedicated.is_none());

        let cb = rk.pool_constraints("buddy").expect("buddy 应被约束");
        assert!(cb.allowed.is_some_and(|a| a.contains("b1") && a.contains("b2") && a.len() == 2));
        assert!(cb.dedicated.is_none());
    }

    #[test]
    fn pool_constraints_mixed_missing_pool_excluded() {
        // 混合白名单只勾 trae：buddy 零条目 = 排除（Some(空集)，非 None 不限）
        let mut e = entry("k1", "ck-a", true, 0);
        e.allowed_accounts = vec!["trae:t1".into()];
        let rk = constraints_of(&e);
        let ct = rk.pool_constraints("trae").expect("trae 应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1")));
        let cb = rk.pool_constraints("buddy").expect("buddy 应返回空集排除");
        assert!(cb.allowed.is_some_and(|a| a.is_empty()), "零条目池应为空集（排除），而非不限");

        // 对称：只勾 buddy
        e.allowed_accounts = vec!["buddy:b1".into()];
        let rk = constraints_of(&e);
        let cb = rk.pool_constraints("buddy").expect("buddy 应被约束");
        assert!(cb.allowed.is_some_and(|a| a.contains("b1")));
        let ct = rk.pool_constraints("trae").expect("trae 应返回空集排除");
        assert!(ct.allowed.is_some_and(|a| a.is_empty()));
    }

    /// 2026-12 审查问题3 回归：bind="" + 专一账号带池前缀（"trae:t1"）——
    /// is_mixed_whitelist 必须识别专一账号前缀走混合分支，否则落入 legacy 分支
    /// 后专一的归属池锁定被丢弃：buddy 池拿 trae uid 必然 no healthy、trae 池
    /// 专一锁定失效
    #[test]
    fn pool_constraints_dedicated_prefixed_unbound_uses_mixed_branch() {
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.dedicated_account = "trae:t1".into();
        let rk = constraints_of(&e);
        assert!(
            rk.is_mixed_whitelist(),
            "专一账号带池前缀应判为混合白名单（走前缀象限）"
        );
        // 归属池 trae：白名单并入专一账号（裸 uid 去前缀），dedicated 锁定保留
        let ct = rk.pool_constraints("trae").expect("trae 应被约束（归属池）");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1") && a.len() == 1));
        assert_eq!(ct.dedicated.as_deref(), Some("t1"));
        // buddy 池：非归属池整体排除（Some(空集)），而非 legacy 分支的「拿错池 uid」
        let cb = rk.pool_constraints("buddy").expect("buddy 应返回排除约束");
        assert!(cb.allowed.is_some_and(|a| a.is_empty()));
        assert!(cb.dedicated.is_none());
    }

    /// 2026-12 审查问题3 对称回归：混合白名单 + 前缀专一账号组合（前端
    /// dedicated + 勾选列表共存形态）——两者前缀语义统一按混合象限处理
    #[test]
    fn pool_constraints_mixed_whitelist_with_prefixed_dedicated() {
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.allowed_accounts = vec!["buddy:b1".into()];
        e.dedicated_account = "trae:t1".into();
        let rk = constraints_of(&e);
        assert!(rk.is_mixed_whitelist());
        // trae：白名单并入前缀专一账号
        let ct = rk.pool_constraints("trae").expect("trae 应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1")));
        assert_eq!(ct.dedicated.as_deref(), Some("t1"));
        // buddy：条目作用域 + 专一在另一池 → 整体排除
        let cb = rk.pool_constraints("buddy").expect("buddy 应返回排除约束");
        assert!(cb.allowed.is_some_and(|a| a.is_empty()));
    }

    #[test]
    fn pool_constraints_mixed_legacy_uid_falls_back_to_buddy() {
        // 防御：混合列表中混入裸 uid → 归属 buddy（F-35 旧语义兜底）
        let mut e = entry("k1", "ck-a", true, 0);
        e.allowed_accounts = vec!["trae:t1".into(), "b9".into()];
        let rk = constraints_of(&e);
        let cb = rk.pool_constraints("buddy").expect("buddy 应被约束");
        assert!(cb.allowed.is_some_and(|a| a.contains("b9")));
        let ct = rk.pool_constraints("trae").expect("trae 应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1") && a.len() == 1));
    }

    #[test]
    fn pool_constraints_mixed_dedicated_pins_pool() {
        // 混合 + 专一（trae:t1）：归属池 trae 提取 dedicated 并入白名单；buddy 排除（锁池）
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.allowed_accounts = vec!["trae:t1".into(), "buddy:b1".into()];
        e.dedicated_account = "trae:t1".into();
        let rk = constraints_of(&e);
        let ct = rk.pool_constraints("trae").expect("归属池应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1")));
        assert_eq!(ct.dedicated.as_deref(), Some("t1"), "dedicated 应去前缀");
        let cb = rk.pool_constraints("buddy").expect("非归属池应返回空集排除");
        assert!(cb.allowed.is_some_and(|a| a.is_empty()));
        assert!(cb.dedicated.is_none());

        // 专一空 dedicated 回退 allowed 首个（trae:t1）→ 仍锁 trae 排除 buddy
        e.dedicated_account = String::new();
        let rk = constraints_of(&e);
        let ct = rk.pool_constraints("trae").expect("归属池应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t1")));
        assert_eq!(ct.dedicated.as_deref(), Some("t1"));
        let cb = rk.pool_constraints("buddy").expect("非归属池应返回空集排除");
        assert!(cb.allowed.is_some_and(|a| a.is_empty()));
    }

    #[test]
    fn pool_constraints_mixed_dedicated_outside_whitelist() {
        // 审查 #2 修复：专一账号不在勾选集 → 归属池白名单并入专一账号（预检不误杀）；
        // 另一池锁池排除。场景：只勾 buddy:b1，专一手选 trae:t9
        let mut e = entry("k1", "ck-a", true, 0);
        e.schedule_mode = MODE_DEDICATED.into();
        e.allowed_accounts = vec!["buddy:b1".into()];
        e.dedicated_account = "trae:t9".into();
        let rk = constraints_of(&e);
        let ct = rk.pool_constraints("trae").expect("归属池应被约束");
        assert!(ct.allowed.is_some_and(|a| a.contains("t9") && !a.contains("b1")));
        assert_eq!(ct.dedicated.as_deref(), Some("t9"));
        let cb = rk.pool_constraints("buddy").expect("非归属池应返回空集排除");
        assert!(cb.allowed.is_some_and(|a| a.is_empty()), "专一锁池：勾选集 b1 也不得放行");
    }

    /// 2026-12 合并审查 M 回归：expire_first（非专一模式）+ 残留带前缀
    /// dedicated_account（旧版前端数据/手工改文件形态）不得误判混合白名单——
    /// 否则裸 uid 白名单归 buddy 兜底、trae 池 scoped 空集整体排除 → no healthy。
    /// 对齐 pool_constraints 的 dedicated 解析：仅 dedicated 模式看专一前缀
    #[test]
    fn pool_constraints_residual_prefixed_dedicated_non_dedicated_mode_is_legacy() {
        let mut e = entry("k1", "ck-a", true, 0);
        // expire_first（空串归一化同口径）+ 残留前缀专一 + 裸 uid 白名单
        e.schedule_mode = MODE_EXPIRE_FIRST.into();
        e.allowed_accounts = vec!["t1".into(), "t2".into()];
        e.dedicated_account = "trae:t9".into();
        let rk = constraints_of(&e);
        assert!(
            !rk.is_mixed_whitelist(),
            "非专一模式的残留前缀专一不得判混合白名单"
        );
        // 走 legacy 分支：裸 uid 白名单按绑定池语义（bind="" 仅约束 buddy、trae 不限）
        assert!(rk.pool_constraints("trae").is_none(), "trae 不得被空集排除");
        let cb = rk.pool_constraints("buddy").expect("buddy 应按 legacy 白名单约束");
        assert!(cb.allowed.is_some_and(|a| a.contains("t1") && a.contains("t2")));
        assert!(cb.dedicated.is_none(), "非专一模式不得产出 dedicated 锁定");

        // dedicated 模式同数据形态仍走混合分支（2026-12 审查问题3 语义保持）
        e.schedule_mode = MODE_DEDICATED.into();
        let rk = constraints_of(&e);
        assert!(rk.is_mixed_whitelist());
        let ct = rk.pool_constraints("trae").expect("归属池应有专一约束");
        assert_eq!(ct.dedicated.as_deref(), Some("t9"));
        assert!(ct.allowed.expect("白名单并入专一").contains("t9"));
    }

    /// 2026-12 合并审查 Low 回归：vault 注册表反序列化失败（fail-closed）时
    /// save 必须拒绝落盘且不覆盖 vault 原始记录。全新 data_dir（KEYS_STATE 无
    /// 缓存条目）→ 首次 save 触发 registry_load 读到坏值 → fail-closed 拒绝
    #[test]
    fn save_rejected_when_fail_closed() {
        // vault 测试守卫（2026-12 复审 Low-4）：对齐 vault.rs:34-42 约定——凡触碰
        // vault 的测试须持 vault_test_guard，防未来 vault 全局共享态引入竞态
        let _guard = crate::vault::vault_test_guard();
        let dir =
            std::env::temp_dir().join(format!("twa_keys_failclosed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // 直接向 vault 写入非法 JSON（非注册表形态）制造 fail-closed 源
        crate::vault::ns_set(
            &dir,
            VAULT_NS,
            VAULT_KEY,
            &serde_json::Value::String("not-a-registry".into()),
        )
        .unwrap();
        let f = ApiKeysFile {
            keys: vec![entry("k1", "ck-a", true, 0)],
            auth_disabled: false,
        };
        // 首次 save：entry_or_load 读到坏值进入 fail-closed → 拒绝保存
        assert!(
            save(&dir, &f).is_err(),
            "fail-closed 态下 save 必须返回 Err（不得谎报保存成功）"
        );
        // vault 原始坏值原样保留（空表未写回覆盖，可人工取证修复）
        let raw = crate::vault::ns_get(&dir, VAULT_NS, VAULT_KEY).unwrap();
        assert_eq!(raw, serde_json::Value::String("not-a-registry".into()));
        // flusher 路径同样被拒：无缓存脏标记（save 在内存更新前就拒绝），仅验证
        // flush 不 panic 且返回 false
        assert!(!flush_dirty(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
