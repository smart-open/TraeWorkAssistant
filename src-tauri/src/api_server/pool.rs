use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Sha256, Digest};

use crate::models::{CooldownEntry, DeviceMap, ModelCooldownView, PoolStatus};

use super::ErrKind;

/// 账号池调度策略（T10 + T2.2 扩展）
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum PoolStrategy {
    /// 积分先过期优先（默认，保持既有行为）
    #[default]
    ExpireFirst,
    /// 剩余通用积分多优先
    CreditFirst,
    /// 随机取号
    Random,
    /// 三因子加权随机（T2.2/F-29 v1.2）：积分占比×10 + 闲置补偿（每小时+0.5
    /// 封顶 5.0）+ 成功率×3 → Top5 短名单内二次加权随机——防热点 + 防惊群
    Weighted,
    /// P2C（Power-of-Two-Choices，T2.2 v1.2）：随机选二取优——antigravity-tools
    /// 实证延迟优于轮询/加权随机；与三因子加权并存，实测对比后取默认
    P2C,
    /// 加权公平轮转（WorkBuddy 池默认，2026-11 修复，PR #187 移植）：
    /// 以「实际积分消耗 / 权重」为公平份额（7 天内到期权重 2，其余 1），
    /// 同份额用单调取号序号严格轮转。修复 expire_first 的确定性硬排序缺陷：
    /// 有到期时间的账号恒排在无到期账号之前 → 单账号连吃上千请求、
    /// `credits_expire_at = None` 的账号永久排队（macOS 实测 3017:87:2:0）
    FairRotation,
}

impl PoolStrategy {
    /// 解析配置字符串（空/未知值回退 expire_first）
    pub fn parse(s: &str) -> Self {
        match s {
            "credit_first" => Self::CreditFirst,
            "random" => Self::Random,
            "weighted" => Self::Weighted,
            "p2c" => Self::P2C,
            "fair_rotation" | "fair" => Self::FairRotation,
            _ => Self::ExpireFirst,
        }
    }

    /// WorkBuddy（CN）池生效策略：`wb_strategy` 显式配置优先；
    /// **空 = 加权公平轮转**（WB 专属默认，2026-11 修复）。
    ///
    /// 改前语义为「空 = 跟随 Trae 池」，而 Trae 池默认 expire_first（确定性
    /// 硬排序）→ WB 池同样出现单账号独占。现改为 WB 专属默认：Trae / Qoder /
    /// buddy-ai 三池除显式配置为 fair_rotation 外行为完全不变。
    pub fn resolve_wb(_strategy: &str, wb_strategy: &str) -> Self {
        if wb_strategy.is_empty() {
            Self::FairRotation
        } else {
            Self::parse(wb_strategy)
        }
    }

    /// Qoder 池生效策略：qoder_strategy 独立配置优先；空 = 跟随 Trae 池策略。
    /// 不再复用 resolve_wb——后者已改为 WB 专属默认（公平轮转），
    /// 若继续委托会把 Qoder 池一并改道，违反「只改 WB 池」的隔离要求
    pub fn resolve_qoder(strategy: &str, qoder_strategy: &str) -> Self {
        Self::parse(if qoder_strategy.is_empty() {
            strategy
        } else {
            qoder_strategy
        })
    }

    /// Buddy 国际版（buddy-ai）池生效策略：独立配置优先；空 = 跟随 Trae 池。
    /// 隔离理由同 resolve_qoder
    pub fn resolve_buddy_ai(strategy: &str, buddy_ai_strategy: &str) -> Self {
        Self::parse(if buddy_ai_strategy.is_empty() {
            strategy
        } else {
            buddy_ai_strategy
        })
    }

    /// CodeArts 池生效策略：codearts_strategy 独立配置优先；空 = 跟随 Trae 池。
    /// 隔离理由同 resolve_qoder
    pub fn resolve_codearts(strategy: &str, codearts_strategy: &str) -> Self {
        Self::parse(if codearts_strategy.is_empty() {
            strategy
        } else {
            codearts_strategy
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExpireFirst => "expire_first",
            Self::CreditFirst => "credit_first",
            Self::Random => "random",
            Self::Weighted => "weighted",
            Self::P2C => "p2c",
            Self::FairRotation => "fair_rotation",
        }
    }
}

/// reserve 过滤新鲜度门槛（issue #91 缓存问题）：积分快照采集时间距今超过
/// 该值视为陈旧，reserve 过滤失效（fail-open）——陈旧「高积分」快照照样会
/// 调度秃号，fail-closed 反而额外误杀；恢复靠启动保鲜（do_start 后台刷新）
/// 与运行期 update_credits 拨新。24h 与 trae-credits-snapshot daily 模式对齐
const RESERVE_STALE_SECS: i64 = 24 * 3600;

/// 预估逼近保留阈值 → 主动余额刷新的池级节流窗口（秒）：
/// 「短频率」主动查询的上限——两次触发至少间隔该值，防高频请求风暴打爆
/// 上游余额接口；窗口内仍按预估值过滤调度
const CREDIT_REFRESH_THROTTLE_SECS: i64 = 120;

/// 按请求数兜底的主动刷新门槛（issue #245）：账号自上次快照起服务满该数即触发
/// 一次余额刷新（均耗未知或被低估时预估失灵的兜底，顺带校准 cost_per_req）；
/// 仍受 CREDIT_REFRESH_THROTTLE_SECS 池级节流
const REFRESH_EVERY_REQS: u32 = 20;

/// 公平轮转：即将到期判定窗口（7 天）与相对权重（2:1）。
/// 权重只改变份额，不构成硬门槛——无到期时间的账号仍按 1 份持续参与
const URGENT_WINDOW_SECS: i64 = 7 * 24 * 3600;
const EXPIRING_WEIGHT: f64 = 2.0;
/// 公平轮转：饥饿保护阈值（闲置 ≥ 该秒数进入优先组，防低权重账号被长期饿死）
const STARVATION_SECS: i64 = 300;

/// 公平轮转运行态（仅 FairRotation 策略使用）。
/// 按 uid 记账，独立于 entries：sync_from_* 全量重建池条目时不丢历史份额与序号
#[derive(Default)]
struct FairState {
    /// 单调取号序号（每次选中 +1）：同一秒/同一毫秒内的并发请求也能严格轮转
    seq: u64,
    /// 加权虚拟时间（份额账本，越小越优先）：
    /// - 每次选中按 `1 / 权重` 递增（基准单位成本，保证零消耗快照下仍按权重轮转）；
    /// - 观察到余额下降时按 `实际消耗 / 权重` 递增（按真实积分消耗衡量公平）。
    /// 权重 2 的账号递增更慢 → 约 2 倍份额；高消耗账号递增更快 → 自动降权
    score: HashMap<String, f64>,
    /// 上次观察到的余额（差分基线）
    last_balance: HashMap<String, f64>,
    /// 账号最近一次被选中的序号（同份额时序号最小者优先 = 轮转）
    last_seq: HashMap<String, u64>,
}

/// 公平轮转排序键比较（纯函数，便于单测）：
/// 依次比较 是否饥饿(0 优先) → 加权消耗份额(小优先) → 在途数(小优先) → 取号序号(小优先)
fn cmp_fair_key(a: &(u8, f64, u32, u64), b: &(u8, f64, u32, u64)) -> std::cmp::Ordering {
    a.0.cmp(&b.0)
        .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .then_with(|| a.2.cmp(&b.2))
        .then_with(|| a.3.cmp(&b.3))
}

/// 公平权重：7 天内到期 → 2.0，其余（含无到期时间/已过期判定在 selectable 拦下）→ 1.0
fn fair_weight(e: &PoolEntry, now: i64) -> f64 {
    match e.credits_expire_at {
        Some(exp) if exp > now && exp - now <= URGENT_WINDOW_SECS => EXPIRING_WEIGHT,
        _ => 1.0,
    }
}

/// 热重载全量重建时的预估记账续存（issue #245 保留线盲窗修复）：sync_from_*
/// 重建条目会把 cost_per_req 归零，校准要等下一次快照观察到余额下降才恢复，
/// 期间预估过滤与主动刷新都不生效。均耗按 uid 原样续存；请求计数只在积分快照
/// （时间戳与余额）未变时续存——快照已换新则计数基线失效，沿用会把旧请求
/// 摊进新差分（均耗被低估）。
/// 四元组：uid → (cost_per_req, reqs_since_snapshot, credits_fetched_at, credits)
type EstimateCarry = HashMap<String, (f64, u32, Option<i64>, Option<f64>)>;

fn take_estimates(entries: &HashMap<String, PoolEntry>) -> EstimateCarry {
    entries
        .iter()
        .map(|(uid, e)| {
            let carry = (
                e.cost_per_req,
                e.reqs_since_snapshot,
                e.credits_fetched_at,
                e.credits,
            );
            (uid.clone(), carry)
        })
        .collect()
}

fn restore_estimates(entries: &mut HashMap<String, PoolEntry>, prev: &EstimateCarry) {
    for (uid, e) in entries.iter_mut() {
        if let Some(&(cost, reqs, fetched_at, credits)) = prev.get(uid) {
            e.cost_per_req = cost;
            if fetched_at.is_some() && fetched_at == e.credits_fetched_at && credits == e.credits {
                e.reqs_since_snapshot = reqs;
            }
        }
    }
}

/// 池中单个账号的运行时状态
pub struct PoolEntry {
    pub uid: String,
    pub name: String,
    pub jwt: String,
    pub credits: Option<f64>,
    pub credits_expire_at: Option<i64>,
    /// 积分快照采集时间（Unix 秒，issue #91 缓存保鲜）：
    /// None = 无时间信息（升级前旧数据/无快照），reserve 过滤同样不生效
    pub credits_fetched_at: Option<i64>,
    /// 预估记账（reserve 盲窗修复 2026-11-22）：自上次积分快照拨新以来已服务
    /// 请求数（touch_last_used / 主取号路径服务点 +1；拨新时归零）
    pub reqs_since_snapshot: u32,
    /// 校准均耗（credits/请求）：update_credits_snapshot 以「余额差分 / 请求数」
    /// 平滑更新；0 = 未知（无消耗历史）→ 预估不生效（fail-open 不误杀）
    pub cost_per_req: f64,
    pub disabled: bool,
    /// 禁用来源区分（issue #278 P0-1）：true = DB 同步侧禁用（SessionDead 冷却 /
    /// refresh_token 失效 / needs_relogin，随 sync_* 装配写入），参与
    /// config_fingerprint 编码；false = 仅运行期禁用（网关 note_error 纯内存置位），
    /// 不参与指纹——否则巡检把「运行期禁用」误判为配置漂移，60s 内整池热重载
    /// 清空禁用态，单账号池立即恢复派单 → 再 401 → 循环（issue #278 根因）
    pub sync_disabled: bool,
    pub err_count: i32,
    /// 冷却截止时间（Unix 秒），0 表示无冷却
    pub until: i64,
    pub reason: String,
    pub device_id: String,
    pub machine_id: String,
    // ── T2.2 五态机与调度因子 ──
    /// hard_credit（积分耗尽）冷却截止：次日 04:00 自动恢复探测（F-29 v1.2）
    pub hard_until: i64,
    /// 最近一次被选中时间（Unix 秒；三因子加权闲置补偿因子）
    pub last_used: i64,
    /// 成功/失败计数（三因子加权成功率因子）
    pub successes: u64,
    pub failures: u64,
    /// 连续熔断次数（Server 错误 30m 起指数递增至 6h）
    pub cb_trips: u32,
    // ── WorkBuddy 上游凭证头字段（T2.1；SOLO 账号为空串/false）──
    pub domain: String,
    pub enterprise_id: String,
    pub global_region: bool,
    /// refresh_token 已判定失效（F-78 批次 3）：同步自 RawAccount.refresh_token_invalid，
    /// 与 disabled 联动（重新 OAuth 登录后 sync 自动恢复）
    pub refresh_invalid: bool,
    /// 账号级独立出站代理（11140 事故批 P0）：随 WB 形态装配（sync_from_wb），
    /// 对话/生图经 PickedAccount 透传至 wb_upstream；None/空 = 直连。
    /// SOLO（Trae）/Qoder/CodeArts 形态恒 None（各自代理机制不在此覆盖）
    pub proxy_url: Option<String>,
}

impl PoolEntry {
    fn healthy(&self, now_ts: i64) -> bool {
        if self.disabled {
            return false;
        }
        if self.until > 0 && now_ts < self.until {
            return false;
        }
        // hard_credit 冷却：次日 04:00 前不参与（04:00 恢复探测由到期自然放开）
        if self.hard_until > 0 && now_ts < self.hard_until {
            return false;
        }
        true
    }

    /// reserve 过滤是否生效（issue #91 缓存问题）：积分快照存在且新鲜
    /// （≤ RESERVE_STALE_SECS）才生效；缺失（None）/陈旧/未来时间戳均视为
    /// 陈旧 → fail-open。零积分（c<=0）过滤不经过此门槛，保持既有无条件行为
    fn reserve_filter_active(&self, now: i64) -> bool {
        match self.credits_fetched_at {
            Some(t) => t <= now && now - t <= RESERVE_STALE_SECS,
            None => false,
        }
    }

    /// 账号五态机（F-29 v1.2）：Available / QuotaProtection / RateLimited /
    /// Forbidden / ProxyDisabled（供 /status 画像与状态迁移观测）
    pub fn state_str(&self, now_ts: i64) -> &'static str {
        if self.disabled {
            "Forbidden"
        } else if self.hard_until > 0 && now_ts < self.hard_until {
            "QuotaProtection"
        } else if self.until > 0 && now_ts < self.until {
            "RateLimited"
        } else {
            "Available"
        }
    }

    /// 三因子得分（T2.2）：积分占比×10 + 闲置补偿×0.5/h（封顶 5.0）+ 成功率×3
    /// 纯函数；`total_credits` 为候选集积分总和（0 时积分因子取 0）
    fn weighted_score(&self, total_credits: f64, now_ts: i64) -> f64 {
        let credit_factor = if total_credits > 0.0 {
            (self.credits.unwrap_or(0.0).max(0.0) / total_credits) * 10.0
        } else {
            0.0
        };
        let idle_hours = if self.last_used > 0 {
            ((now_ts - self.last_used).max(0) as f64) / 3600.0
        } else {
            // 从未被选用：按满闲置补偿（鼓励冷启动账号）
            10.0
        };
        let idle_factor = (idle_hours * 0.5).min(5.0);
        let total = self.successes + self.failures;
        let success_rate = if total == 0 { 0.5 } else { self.successes as f64 / total as f64 };
        credit_factor + idle_factor + success_rate * 3.0
    }
}

/// 账号×模型冷却条目（429/模型限流专用）。
/// 与整池 `model_cooldowns` 严格分离：后者由 Server/NotFound/Client 写入，
/// 本表只由 429（ErrKind::SoftRate）写入，禁止把单账号限额窗口写进整池表
/// （issue #159 根因）。
#[derive(Clone, Debug)]
pub struct ModelCooldown {
    /// 解冻时刻（Unix 秒）
    pub until: i64,
    /// 与 ErrKind::as_str 同口径，便于 UI/日志选文案
    pub kind: String,
    /// 写入时刻（Unix 秒，排查“何时被限”）
    pub set_at: i64,
}

impl ModelCooldown {
    fn remaining(&self, now: i64) -> Option<i64> {
        if self.until > now {
            Some(self.until - now)
        } else {
            None
        }
    }
}

/// 账号池：内存索引 + 冷却/禁用状态机
pub struct ApiPool {
    entries: Mutex<HashMap<String, PoolEntry>>,
    strategy: Mutex<PoolStrategy>,
    /// 防惊群（T2.2）：100ms 内重复选中同一 uid 且存在其他候选时让位
    recent_pick: Mutex<(String, i64)>, // (uid, 毫秒时间戳)
    /// 账号级在途并发计数（F-77）：uid → 计数器共享句柄；
    /// InflightGuard 取号后 bind，Drop（流结束/断连/panic 展开）时 -1。
    /// 计数器经 Arc 与 guard 共享，池重建（sync_*）不中断在途请求的配对释放
    inflight: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicU32>>>,
    /// 账号并发上限（F-77，api_pool.json 热应用）：0 = 不限；默认 1。
    /// inflight ≥ 上限的账号视为 busy 不参与候选；全部 busy 时降级取
    /// inflight 最小者（不过载拒绝，保证请求不失败）
    concurrency_limit: std::sync::atomic::AtomicU32,
    /// 账号保留剩余积分阈值（issue #91，dispatch_policy_set 热应用）：
    /// f64 bits 存储；剩余积分 ≤ 阈值的账号不参与调度（0 = 不过滤）。
    /// 防止账号积分被调度耗尽后连免费模型也不可用
    reserve_credits: std::sync::atomic::AtomicU64,
    /// 冷却/禁用标记的 app.log 观测上下文：(data_dir, 池标签)。
    /// do_start 装配三池（trae/buddy/qoder）时注入；None（测试/未启动）不落日志
    log_ctx: Mutex<Option<(std::path::PathBuf, String)>>,
    /// 公平轮转运行态（PR #187）：仅 FairRotation 策略读写；
    /// 其余策略不触碰（零开销）
    fair: Mutex<FairState>,
    /// 账号×模型冷却（429/模型限流）：uid → model → 条目。
    /// 放池级而非 `PoolEntry`：`sync_from_wb` 每次热重载都会用 `until: 0`
    /// 重建条目、`sync_from_qoder` 直接 clear，放条目里会被热重载冲掉。
    /// 内存 + 独立表 `account_model_cooldowns` 双写；启动/热重载恢复。
    account_model_cooldowns: Mutex<HashMap<String, HashMap<String, ModelCooldown>>>,
    /// 上次“过期行物理清理”的 Unix 秒（0 = 未清理）；429 落库时最多每 5 分钟扫一次
    last_model_cleanup: std::sync::atomic::AtomicI64,
    /// 预估逼近保留阈值时的主动余额刷新钩子（do_start 按池注册对应刷新 impl，
    /// 体内自行异步执行）；None = 未注册（测试/未启动），maybe_trigger 不触发
    credit_refresh_hook: Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// 上次主动余额刷新触发时刻（Unix 秒，池级节流，0 = 从未触发）
    last_credit_refresh_at: std::sync::atomic::AtomicI64,
}

/// 安全获取 Mutex 锁：若锁被毒化（panic 导致），仍恢复内部数据继续运行
fn safe_lock<'a, T>(m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ApiPool {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            strategy: Mutex::new(PoolStrategy::ExpireFirst),
            recent_pick: Mutex::new((String::new(), 0)),
            inflight: Mutex::new(HashMap::new()),
            concurrency_limit: std::sync::atomic::AtomicU32::new(1),
            reserve_credits: std::sync::atomic::AtomicU64::new(0.0f64.to_bits()),
            log_ctx: Mutex::new(None),
            fair: Mutex::new(FairState::default()),
            account_model_cooldowns: Mutex::new(HashMap::new()),
            last_model_cleanup: std::sync::atomic::AtomicI64::new(0),
            credit_refresh_hook: Mutex::new(None),
            last_credit_refresh_at: std::sync::atomic::AtomicI64::new(0),
        }
    }

    /// 装配冷却/禁用标记的日志上下文：池标签 + 数据目录（do_start 启动时调用）；
    /// 未装配（测试/未启动网关）时 note_error 不落 app.log，无副作用
    pub fn set_log_ctx(&self, data_dir: &std::path::Path, label: &str) {
        *safe_lock(&self.log_ctx) = Some((data_dir.to_path_buf(), label.to_string()));
    }

    /// 注册主动余额刷新钩子（do_start 按池装配）：预估逼近保留阈值时由取号
    /// 路径节流触发；钩子体内自行开线程异步执行（不得阻塞取号）
    pub fn set_credit_refresh_hook(&self, hook: std::sync::Arc<dyn Fn() + Send + Sync>) {
        *safe_lock(&self.credit_refresh_hook) = Some(hook);
    }

    /// 读取刷新钩子（克隆 Arc，锁即取即放，不与 entries 锁嵌套）
    fn credit_refresh_hook(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        safe_lock(&self.credit_refresh_hook).clone()
    }

    /// 预估逼近保留阈值 → 节流触发主动余额刷新（2026-11-22 用户需求：先用
    /// 预估值，差不多到保留线时按短频率主动异步实时查询剩余积分）。
    /// 触发条件：任一非 disabled 且快照新鲜的账号满足「预估余额 − 均耗 ≤
    /// reserve」——下一次请求可能跌破保留线（含已被预估过滤暂停者，需尽快
    /// 核实真实余额拨新恢复）；或自快照起攒满 REFRESH_EVERY_REQS 个请求
    /// （issue #245 兜底：均耗未知/被低估时预估失灵）。防御：reserve=0（过滤
    /// 关闭）/ 未注册钩子 / 无请求记账不触发；池级 CREDIT_REFRESH_THROTTLE_SECS
    /// 节流。钩子异步执行，本方法不阻塞取号。
    /// 在未持有 entries 锁时调用（内部自取锁；取号路径入口统一调用，
    /// 取号失败路径同样覆盖——全池被预估暂停时也能触发刷新自愈）
    pub fn maybe_trigger_credit_refresh(&self) {
        if self.reserve_credits() <= 0.0 {
            return;
        }
        let Some(hook) = self.credit_refresh_hook() else {
            return;
        };
        let now = now_ts();
        let last = self
            .last_credit_refresh_at
            .load(std::sync::atomic::Ordering::Relaxed);
        if last > 0 && now - last < CREDIT_REFRESH_THROTTLE_SECS {
            return;
        }
        let reserve = self.reserve_credits();
        let near = {
            let entries = safe_lock(&self.entries);
            entries.values().any(|e| {
                if e.disabled || !e.reserve_filter_active(now) {
                    return false;
                }
                let Some(c) = e.credits else { return false };
                if e.reqs_since_snapshot == 0 {
                    return false;
                }
                // 按请求数兜底（issue #245）：均耗未知（0）或被低估时预估永远
                // 逼近不了阈值，一个快照窗口内可把余额打穿保留线——攒满
                // REFRESH_EVERY_REQS 个请求就刷新一次，同时拿新差分样本校准均耗。
                // 仅限健康账号：冷却中/刷新失败的号计数不归零，放行会让整池
                // 每 120s 空刷
                if c > reserve && e.reqs_since_snapshot >= REFRESH_EVERY_REQS && e.healthy(now) {
                    return true;
                }
                if e.cost_per_req <= 0.0 {
                    return false;
                }
                let est = c - e.reqs_since_snapshot as f64 * e.cost_per_req;
                est - e.cost_per_req <= reserve
            })
        };
        if near {
            // CAS 抢占节流窗口（并发竞态修复）：load 与 store 非原子，并发取号
            // 突发下多线程可同时通过节流检查、各自 spawn 全池刷新——恰与
            // 「防高频请求风暴」目标相悖。CAS 失败 = 他线程已在窗口内触发，
            // 本次放弃；expected 用先前 load 值，窗口内新值必然不等 → 仅一者胜出
            if self
                .last_credit_refresh_at
                .compare_exchange(
                    last,
                    now,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                hook();
            }
        }
    }

    /// 观察账号余额（公平轮转「实际消耗」记账，PR #187）：
    /// 余额下降 → 记入加权虚拟时间 `消耗 / 权重`（权重高 → 递增慢 → 份额大）。
    /// 余额上升/相等/账号不在账本中仅刷新基线。
    /// 锁序与全文件一致：先取 entries 权重再锁 fair（entries → fair，不得反转）
    fn observe_balance(&self, uid: &str, balance: f64, now: i64) {
        let in_pool = {
            let entries = safe_lock(&self.entries);
            let present = entries.contains_key(uid);
            let weight = entries.get(uid).map(|e| fair_weight(e, now)).unwrap_or(1.0);
            (present, weight)
        };
        let mut fair = safe_lock(&self.fair);
        let prev = fair.last_balance.insert(uid.to_string(), balance);
        // 账号已不在池内（sync_from_* 全量重建后被移除）：余额差分可能来自
        // 池外使用/其他工具，记入 score 属幽灵消耗——只刷新基线不入账
        //（审查 F-2 修复）
        if in_pool.0 {
            if let Some(old) = prev {
                if balance < old {
                    let consumed = old - balance;
                    *fair.score.entry(uid.to_string()).or_insert(0.0) += consumed / in_pool.1;
                }
            }
        }
    }

    /// 公平轮转取号（PR #187）：
    /// 键 = (饥饿(0优先), 加权消耗份额, 在途数, 取号序号) 取最小者。
    /// - 饥饿组：闲置 ≥ 5 分钟的账号无条件排最前（防低权重账号被长期饿死）；
    /// - 同份额按取号序号严格轮转；权重只影响份额增速，不构成硬门槛；
    /// - 选中后按 `1 / 权重` 记基准成本——零消耗快照下也按权重比例轮转。
    /// 锁序与全文件一致：entries → inflight → fair（不得反转，防死锁）。
    /// inflight 以裸锁读句柄再解引用（不取 inflight_snapshot 快照——它也是加
    /// inflight 锁，与外层已持 entries 锁的调用方同序无害，但裸锁避免重复加锁）
    fn pick_fair<'e>(&self, candidates: &[&'e PoolEntry], now: i64) -> Option<&'e PoolEntry> {
        if candidates.is_empty() {
            return None;
        }
        let inflight_m = safe_lock(&self.inflight);
        let inflight = |uid: &str| {
            inflight_m
                .get(uid)
                .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                .unwrap_or(0)
        };
        let fair = safe_lock(&self.fair);
        let mut best: Option<(&PoolEntry, (u8, f64, u32, u64))> = None;
        for e in candidates {
            let idle_secs = (now - e.last_used).max(0);
            let starving = (e.last_used <= 0 && !fair.last_seq.contains_key(e.uid.as_str()))
                || idle_secs >= STARVATION_SECS;
            let key = (
                if starving { 0u8 } else { 1u8 },
                *fair.score.get(e.uid.as_str()).unwrap_or(&0.0),
                inflight(e.uid.as_str()),
                *fair.last_seq.get(e.uid.as_str()).unwrap_or(&0),
            );
            let take = match &best {
                None => true,
                Some((_, bk)) => cmp_fair_key(&key, bk) == std::cmp::Ordering::Less,
            };
            if take {
                best = Some((e, key));
            }
        }
        let (picked, _) = best?;
        // 注意：此处不记账——防惊群让位路径（T2.2）可能在返回后改选他人，
        // 若在此记 seq/score，会让位双方双记/虚记份额，把加权轮转拉平成
        // 均分（实测 2:1 被抹成 1:1）。记账统一后置到最终确定服务处：
        // record_fair_pick（pick_excluding_constrained_ev / pick_sticky_yield 调用）
        Some(picked)
    }

    /// 公平轮转记账（PR #187 审查修复）：仅对**最终确定服务**的账号调用——
    /// 记取号序号（同份额轮转依据）并按 `1 / 权重` 递增加权虚拟时间
    ///（零消耗快照下也按权重比例轮转）。防惊群让位路径下 pick_fair 的中间
    /// 选中不是最终服务者，若在其内部记账会双记/虚记（见 pick_fair 注释）。
    /// 锁序与全文件一致：entries → fair（不得反转，防死锁）
    fn record_fair_pick(&self, uid: &str, now: i64) {
        let weight = {
            let entries = safe_lock(&self.entries);
            entries.get(uid).map(|e| fair_weight(e, now)).unwrap_or(1.0)
        };
        let mut fair = safe_lock(&self.fair);
        let seq = fair.seq + 1;
        fair.seq = seq;
        fair.last_seq.insert(uid.to_string(), seq);
        *fair.score.entry(uid.to_string()).or_insert(0.0) += 1.0 / weight;
    }

    /// 更新账号 last_used（PR #187 审查修复）：粘性直连/专一锁定等服务路径
    /// 不经过主取号流程的 last_used 更新点，需单独记录；缺失会导致活跃粘性
    /// 账号 last_used 恒为 0 → pick_fair 饥饿首键恒判 starving，
    /// 非粘性流量持续抢占粘性账号（粘性 KV cache 收益被破坏）。
    /// 仅在未持有 entries 锁时调用（内部自取锁，std Mutex 不可重入）。
    /// 尾部附带预估逼近触发检查（2026-11-23 覆盖缺口修复）：本方法覆盖粘性
    /// 直连/专一锁定/回退粘性等全部非主路径服务点——纯粘性负载（agent CLI
    /// 会话均带指纹）此前永不主动刷新，预估值逼近保留线直至跌破、账号被暂停
    /// 请求失败才由主取号失败路径兜底，违背「跌破前主动核实」设计意图
    fn touch_last_used(&self, uid: &str) {
        {
            let mut entries = safe_lock(&self.entries);
            if let Some(e) = entries.get_mut(uid) {
                e.last_used = now_ts();
                // 预估记账（2026-11-22）：服务一次 → 未记账请求数 +1（拨新时归零校准）
                e.reqs_since_snapshot = e.reqs_since_snapshot.saturating_add(1);
            }
        }
        // 预估逼近触发检查：锁外调用（maybe_trigger 自取 entries 锁；
        // 本方法前置条件即「调用方未持 entries 锁」，无重入风险）
        self.maybe_trigger_credit_refresh();
    }

    /// 按当前策略取候选（pick_by_strategy 的方法封装）：
    /// FairRotation 走实例方法（需要 fair/inflight 状态），其余委托纯函数。
    /// 三处主取号路径统一经此入口，保证策略分发与防御性回退单点收口。
    /// 返回值生命周期绑定元素借用而非切片借用：调用方在 if 表达式内联传
    /// 临时 Vec（防惊群让位路径）时切片本身语句末即释放，元素借用仍有效
    fn pick_candidates<'e>(
        &self,
        idle: &[&'e PoolEntry],
        strategy: PoolStrategy,
        rand_seed: u64,
        now: i64,
        inflight: &HashMap<String, u32>,
    ) -> Option<&'e PoolEntry> {
        match strategy {
            PoolStrategy::FairRotation => self.pick_fair(idle, now),
            _ => pick_by_strategy(idle, strategy, rand_seed, now, inflight),
        }
    }

    /// WB 池配置指纹（PR #187 一致性巡检）：入池账号 uid 集（enabled 优先、
    /// 排序稳定）+ 有效策略；**不含积分/时间戳**——余额波动不应触发整池重载。
    /// 条目态 = `!sync_disabled`（issue #278 P0-1）：只编码 DB 同步侧禁用（与
    /// sync_from_wb 的 `disabled: needs_relogin` 口径一致），**排除运行期禁用**——
    /// 网关 note_error(SessionDead/Forbidden) 只置 disabled 不动 sync_disabled，
    /// 指纹保持不变 → 巡检不误判失配、不触发热重载清空禁用态（issue #278 根因：
    /// 单账号池 401→禁用→指纹失配→23s 内热重载清空禁用→立即恢复派单→循环）。
    /// DB 侧指纹（wb_pool_fingerprint）以 needs_relogin 取反编码，两侧口径恒一致
    pub(crate) fn config_fingerprint(&self) -> String {
        let entries = safe_lock(&self.entries);
        let mut enabled: Vec<(&str, bool)> = entries
            .values()
            .map(|e| (e.uid.as_str(), !e.sync_disabled))
            .collect();
        enabled.sort_unstable();
        let mut h = Sha256::new();
        for (uid, en) in &enabled {
            h.update(uid.as_bytes());
            h.update([if *en { 1 } else { 0 }]);
        }
        let strategy = safe_lock(&self.strategy);
        h.update(strategy.as_str().as_bytes());
        let digest = h.finalize();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 设置账号并发上限（F-77，pool_set 热应用；0 = 不限）
    pub fn set_concurrency_limit(&self, limit: u32) {
        self.concurrency_limit
            .store(limit, std::sync::atomic::Ordering::Relaxed);
    }

    /// 账号并发上限当前值
    pub fn concurrency_limit(&self) -> u32 {
        self.concurrency_limit.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 设置账号保留剩余积分阈值（issue #91，dispatch_policy_set 热应用）：
    /// 负值防御归零（0 = 关闭过滤）
    pub fn set_reserve_credits(&self, v: f64) {
        self.reserve_credits
            .store(v.max(0.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    /// 账号保留剩余积分阈值当前值
    pub fn reserve_credits(&self) -> f64 {
        f64::from_bits(self.reserve_credits.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// 是否存在积分快照陈旧/缺时间戳/缺余额的账号（issue #91 启动保鲜判定）：
    /// 此类账号 reserve 过滤 fail-open 不生效，由 do_start 后台刷新拨新恢复。
    /// credits=None（从未同步过余额，如新导入账号）同样计入——selectable 对
    /// 无余额账号不做任何积分过滤，保留阈值对它恒失效，须触发刷新补齐快照
    /// （reserve 失效修复 2026-11-22：此前仅 credits.is_some() 参与判定，
    /// 新导入账号漏网，保留阈值形同虚设）。
    /// disabled 账号排除——刷新注定 401 永久失败，计入只会让每次启动都触发
    /// 注定失败的全池刷新（对齐 has_zero_or_expired_credits 口径）。
    /// reserve 阈值关闭（0）时新鲜度判定无意义（reserve 过滤恒不生效），短路返回
    /// false——避免每次启动都触发全量余额刷新的网络副作用（B2，审查 2026-10-13）
    pub fn has_stale_credits(&self) -> bool {
        if self.reserve_credits() <= 0.0 {
            return false;
        }
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        entries.values().any(|e| {
            !e.disabled && (e.credits.is_none() || !e.reserve_filter_active(now))
        })
    }

    /// 启动保鲜判定：是否存在会被 selectable 持续排除的钉死快照——零/负余额
    /// （零积分过滤无新鲜度门槛，充值后不拨新不恢复）或积分已到期（续期后同理）。
    /// 与 has_stale_credits 的 reserve 新鲜度口径互补：后者只看快照时间新鲜度，
    /// 对「新鲜但已过期」恒 false，覆盖不到本判定的两种场景。
    /// Qoder 池（issue #102）与 buddy-ai 国际池共用：后者旧到期值若为过去时刻，
    /// 账号被 selectable 到期过滤无条件排除，仅靠 reserve 新鲜度判定不会触发
    /// 刷新，脏值永久卡死整池。
    /// disabled（needs_relogin）账号不参与判定——刷新注定 401 永久失败，
    /// 计入只会让每次启动都触发注定失败的全池刷新（噪音 + 无谓网络请求）
    pub fn has_zero_or_expired_credits(&self) -> bool {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        entries.values().any(|e| {
            !e.disabled
                && (e.credits.is_some_and(|c| c <= 0.0)
                    || e.credits_expire_at.is_some_and(|exp| exp > 0 && exp < now))
        })
    }

    /// 账号在途计数共享句柄（F-77）：InflightGuard 取号后 bind_account 使用；
    /// 不存在则创建（计数从 0 开始，bind 时 +1）
    pub fn inflight_handle(&self, uid: &str) -> Arc<std::sync::atomic::AtomicU32> {
        let mut m = safe_lock(&self.inflight);
        m.entry(uid.to_string())
            .or_default()
            .clone()
    }

    /// 在途计数快照（调度 busy 过滤与 P2C/Weighted 负载因子数据源）
    fn inflight_snapshot(&self) -> HashMap<String, u32> {
        let m = safe_lock(&self.inflight);
        m.iter()
            .map(|(uid, c)| (uid.clone(), c.load(std::sync::atomic::Ordering::Relaxed)))
            .collect()
    }

    /// 设置调度策略（启动时由 api_pool.json 决定）
    pub fn set_strategy(&self, s: PoolStrategy) {
        *safe_lock(&self.strategy) = s;
    }

    /// 健康账号池画像（智能调度因子，dispatch::smart_pool_order 数据源）：
    /// (最早积分到期时间, 健康账号剩余积分总和)；无到期数据 → None。
    /// 积分总和不计「新鲜快照且低于保留阈值」的账号（issue #91）——被 reserve
    /// 过滤的账号实际不可调度；陈旧快照 fail-open 与 selectable 口径一致（计入）
    pub fn stats(&self) -> (Option<i64>, f64) {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let reserve = self.reserve_credits();
        let mut earliest: Option<i64> = None;
        let mut total = 0.0;
        for e in entries.values() {
            if !e.healthy(now) {
                continue;
            }
            if let Some(c) = e.credits {
                if c > reserve || !e.reserve_filter_active(now) {
                    // max(0)：负积分（对账异常快照）不应拉低/拉负总分影响 smart 排序
                    total += c.max(0.0);
                }
            }
            if let Some(exp) = e.credits_expire_at {
                if exp > 0 && earliest.map_or(true, |cur| exp < cur) {
                    earliest = Some(exp);
                }
            }
        }
        (earliest, total)
    }

    /// 从已有账号文件同步池：只加入 enabled_uids 中的账号；
    /// group_ids 非空时仅纳入所选分组的账号（未分组账号不参与，T10）
    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_accounts(
        &self,
        accounts: &[crate::models::RawAccount],
        enabled_uids: &[String],
        group_ids: &[String],
        membership: &HashMap<String, String>,
        cooldowns: &HashMap<String, CooldownEntry>,
        remaining_credits: &HashMap<String, f64>,
        credits_fetched_at: Option<i64>,
        expire_times: &HashMap<String, i64>,
        device_map: &DeviceMap,
    ) {
        let mut entries = safe_lock(&self.entries);
        // 预估记账续存（issue #245）：重建前收走 cost_per_req/reqs_since_snapshot，
        // 重建后按 uid 回填（快照换新只续均耗不续计数）——热重载不再丢校准
        let prev_estimates = take_estimates(&entries);
        entries.clear();
        let enabled: HashSet<&str> = enabled_uids.iter().map(|s| s.as_str()).collect();
        let group_filter: Option<HashSet<&str>> = if group_ids.is_empty() {
            None
        } else {
            Some(group_ids.iter().map(|s| s.as_str()).collect())
        };
        for a in accounts {
            if let Some(uid) = &a.user_id {
                if !enabled.contains(uid.as_str()) {
                    continue;
                }
                if let Some(filter) = &group_filter {
                    let in_group = membership
                        .get(uid)
                        .map_or(false, |g| filter.contains(g.as_str()));
                    if !in_group {
                        continue;
                    }
                }
                let cd = cooldowns.get(uid).cloned().unwrap_or_default();
                // F-78 批次 3：refresh_token 判定失效的账号同步禁用（需重新 OAuth 登录后恢复）
                let refresh_invalid = a.refresh_token_invalid;
                let disabled = cd.error_type == "SessionDead" || refresh_invalid;
                // 聊天设备身份策略：
                // - machine_id 始终按 uid 确定性派生（seeded_hex(64, uid, "mach")），跨机器一致，
                //   天然满足"一账号一设备指纹"，不与 OAuth 登录层的机器级共享身份（icube 凭证）混用。
                // - device_id 优先取 device_map 中用户显式登记的设备；缺条目时回落 derive_device(uid)
                //   按 uid 派生（与签到伪设备同一派生体系）。绝不发送空 device_id：
                //   "x-device-id: ''" 是显性指纹异常，容易在上游形成聚集特征触发影子风控。
                let (device_id, machine_id) = match device_map.get(uid) {
                    Some(d) => (d.device_id.clone(), seeded_hex(64, uid, "mach")),
                    None => (
                        crate::commands::accounts::derive_device(uid).device_id,
                        seeded_hex(64, uid, "mach"),
                    ),
                };
                let jwt_raw = a.jwt.clone();
                let jwt_clean = jwt_raw
                    .strip_prefix("Cloud-IDE-JWT ")
                    .unwrap_or(&jwt_raw)
                    .trim()
                    .to_string();
                entries.insert(
                    uid.clone(),
                    PoolEntry {
                        uid: uid.clone(),
                        name: a.name.clone(),
                        jwt: jwt_clean,
                        credits: remaining_credits.get(uid).copied(),
                        credits_expire_at: expire_times.get(uid).copied(),
                        // 快照文件级采集时间（issue #91 缓存保鲜）：一次刷新
                        // 全量写入 credits 与 updated_at，时间戳对全体条目生效
                        credits_fetched_at,
                        reqs_since_snapshot: 0,
                        cost_per_req: 0.0,
                        disabled,
                        // 同步侧禁用（SessionDead 冷却 / refresh_token 失效），参与指纹编码
                        sync_disabled: disabled,
                        err_count: cd.error_count,
                        until: cd.until,
                        reason: cd.reason,
                        device_id,
                        machine_id,
                        hard_until: 0,
                        last_used: 0,
                        successes: 0,
                        failures: 0,
                        cb_trips: 0,
                        domain: String::new(),
                        enterprise_id: String::new(),
                        global_region: false,
                        refresh_invalid,
                        // SOLO（Trae）形态无账号级出站代理（wb 独有字段）
                        proxy_url: None,
                    },
                );
            }
        }
        restore_estimates(&mut entries, &prev_estimates);
        // F-77：清理已不在池内的在途计数条目（在途请求经 Arc 独立释放，不受影响）
        {
            let mut inflight = safe_lock(&self.inflight);
            inflight.retain(|uid, _| entries.contains_key(uid));
        }
        // 账号×模型冷却只回收过期条目：取消勾选 / 分组过滤 / 停池都不删除
        // 有效冷却（重新启用后仍在窗口内的限流应继续生效）。空集 purge 语义
        // 即「只清过期」，先释放 entries 锁再扫库，避免持池锁做 IO。
        drop(entries);
        self.purge_model_cooldowns(&HashSet::new());
    }

    /// 池运行期三键拨新（issue #67 运行期回写 + issue #102 Qoder / issue #109
    /// Trae/WB 运行期保鲜）：credits + credits_expire_at + credits_fetched_at 一并回写。
    /// selectable 到期过滤与 expire_first/smart「先到期先消耗」排序依赖
    /// credits_expire_at——旧值钉死会让充值/续期后的账号持续被排除、新登录账号
    /// expire=None 被「有过期时间者优先」恒压，直到网关重启；快照时间戳同步拨新
    /// （issue #91 缓存保鲜），reserve 过滤自动恢复生效。
    /// 未提及的账号保持原值，不触碰冷却/inflight/禁用等运行态（与 sync_from_accounts
    /// 全量重建互补——后者会重置 hard_until/last_used 等运行状态）
    pub fn update_credits_snapshot(&self, snapshot: &HashMap<String, (f64, Option<i64>)>) {
        {
            let mut entries = safe_lock(&self.entries);
            let now = now_ts();
            for (uid, (c, expire)) in snapshot {
                if let Some(e) = entries.get_mut(uid) {
                    // 预估均耗校准（2026-11-22）：余额差分 / 请求数 → 指数平滑
                    //（α=0.5，新样本权重高、单次噪声不翻盘；首样本直接采纳）。
                    // reqs=0（无消耗）不更新均耗，差分为负（外部充值/赠送）同样
                    // 不采样——负均耗会让预估值反向膨胀。计数归零开启新一轮窗口
                    if e.reqs_since_snapshot > 0 {
                        let base = e.credits.unwrap_or(*c);
                        let delta = base - *c;
                        if delta > 0.0 {
                            let sample = delta / e.reqs_since_snapshot as f64;
                            e.cost_per_req = if e.cost_per_req > 0.0 {
                                e.cost_per_req * 0.5 + sample * 0.5
                            } else {
                                sample
                            };
                        }
                        e.reqs_since_snapshot = 0;
                    }
                    e.credits = Some(*c);
                    e.credits_fetched_at = Some(now);
                    e.credits_expire_at = *expire;
                }
            }
        }
        // 公平轮转记账（PR #187）：余额下降视为实际消耗 → 记入加权虚拟时间
        //（observe_balance 内部以 last_balance 差分基线判断，余额上升仅刷新
        // 基线不回扣账本——公平以「消耗」为唯一口径）。entries 锁已随块结束
        // 释放，observe_balance 内部先 entries 后 fair，维持锁序不嵌套
        let now = now_ts();
        for (uid, (c, _)) in snapshot {
            self.observe_balance(uid, *c, now);
        }
    }

    /// Qoder 签到奖励运行期增量回写：credits += delta 并拨新 fetched_at，
    /// expire 以快照为准不动，不触碰冷却/inflight/禁用等运行态（对齐
    /// update_credits_snapshot 的拨新纪律）。修复「签到充值成功后账号仍被
    /// 零积分过滤持续排除到下次快照」（every_hours 2h / daily 档最长约 13.5h
    /// 的排除窗口）；池内不存在的账号静默跳过（与两回写方法同口径）
    pub fn apply_credits_delta(&self, uid: &str, delta: f64) {
        if delta == 0.0 {
            return;
        }
        let mut entries = safe_lock(&self.entries);
        if let Some(e) = entries.get_mut(uid) {
            let base = e.credits.unwrap_or(0.0).max(0.0);
            e.credits = Some((base + delta).max(0.0));
            e.credits_fetched_at = Some(now_ts());
            // 签到充值同属一次余额观察：归零计数开启新窗口（旧窗口的预估
            // 基线已失效），避免旧请求数在新余额上继续折算
            e.reqs_since_snapshot = 0;
        }
    }

    /// 从 WorkBuddy 账号同步池（T2.1/F-28）：WB 上游账号进同一调度引擎，
    /// 携带区域/企业域信息供上游 headers 使用
    pub fn sync_from_wb(&self, accounts: &[WbSyncAccount], enabled: &[String]) {
        let mut entries = safe_lock(&self.entries);
        // 预估记账续存（issue #245）：retain 保留的非 WB 条目同样续存均耗；
        // WB 条目全量重建后按 uid 回填（快照换新只续均耗不续计数）
        let prev_estimates = take_estimates(&entries);
        // 仅替换 WB 形态的条目：以 domain/global_region 任一非空/true 识别。
        // 实际部署中 SOLO 与 WB 不同时入池（api 服务单实例二选一上游），
        // 但这里保持防御性：不清空非 WB 条目。
        entries.retain(|_, e| e.domain.is_empty() && !e.global_region);
        let enabled_set: HashSet<&str> = enabled.iter().map(|s| s.as_str()).collect();
        for a in accounts {
            if !enabled_set.contains(a.uid.as_str()) || a.token.is_empty() {
                continue;
            }
            entries.insert(
                a.uid.clone(),
                PoolEntry {
                    uid: a.uid.clone(),
                    name: a.name.clone(),
                    jwt: a.token.clone(),
                    credits: a.credits,
                    credits_expire_at: a.credits_expire_at,
                    credits_fetched_at: a.credits_fetched_at,
                    reqs_since_snapshot: 0,
                    cost_per_req: 0.0,
                    disabled: a.needs_relogin,
                    sync_disabled: a.needs_relogin,
                    err_count: 0,
                    until: 0,
                    reason: String::new(),
                    device_id: String::new(),
                    machine_id: String::new(),
                    hard_until: 0,
                    last_used: 0,
                    successes: 0,
                    failures: 0,
                    cb_trips: 0,
                    domain: a.domain.clone(),
                    enterprise_id: a.enterprise_id.clone(),
                    global_region: a.global_region,
                    refresh_invalid: false,
                    // 11140 事故批 P0：账号出站代理随装配入池
                    proxy_url: a.proxy_url.clone(),
                },
            );
        }
        restore_estimates(&mut entries, &prev_estimates);
        // F-77：清理已不在池内的在途计数条目（在途请求经 Arc 独立释放，不受影响）
        {
            let mut inflight = safe_lock(&self.inflight);
            inflight.retain(|uid, _| entries.contains_key(uid));
        }
        // 账号×模型冷却只回收过期条目：取消勾选 / 分组过滤 / 停池都不删除
        // 有效冷却（重新启用后仍在窗口内的限流应继续生效）。空集 purge 语义
        // 即「只清过期」，先释放 entries 锁再扫库，避免持池锁做 IO。
        drop(entries);
        self.purge_model_cooldowns(&HashSet::new());
    }

    /// 从 Qoder 账号同步池（p3-3）：Qoder 专用池实例（`ApiSharedState.qoder_pool`），
    /// 全量重建语义同 sync_from_wb。积分/到期快照随 QoderSyncAccount 装配
    ///（issue #102 智能调度三键生效 + issue #91 reserve 保留额过滤）；
    /// machine_id 透传账号记录值（可能为空——请求时由 identity 回调解析
    /// effective 凭证补齐）
    pub fn sync_from_qoder(&self, accounts: &[QoderSyncAccount], enabled: &[String]) {
        let mut entries = safe_lock(&self.entries);
        // 预估记账续存（issue #245）：重建前收走、重建后按 uid 回填
        //（快照换新只续均耗不续计数）
        let prev_estimates = take_estimates(&entries);
        entries.clear();
        let enabled_set: HashSet<&str> = enabled.iter().map(|s| s.as_str()).collect();
        for a in accounts {
            if !enabled_set.contains(a.uid.as_str()) || a.access_token.is_empty() {
                continue;
            }
            entries.insert(
                a.uid.clone(),
                PoolEntry {
                    uid: a.uid.clone(),
                    name: a.name.clone(),
                    jwt: a.access_token.clone(),
                    credits: a.credits,
                    credits_expire_at: a.credits_expire_at,
                    credits_fetched_at: a.credits_fetched_at,
                    reqs_since_snapshot: 0,
                    cost_per_req: 0.0,
                    disabled: a.needs_relogin,
                    sync_disabled: a.needs_relogin,
                    err_count: 0,
                    until: 0,
                    reason: String::new(),
                    device_id: String::new(),
                    machine_id: a.machine_id.clone(),
                    hard_until: 0,
                    last_used: 0,
                    successes: 0,
                    failures: 0,
                    cb_trips: 0,
                    domain: String::new(),
                    enterprise_id: String::new(),
                    global_region: false,
                    refresh_invalid: false,
                    // Qoder 形态无账号级出站代理（wb 独有字段）
                    proxy_url: None,
                },
            );
        }
        restore_estimates(&mut entries, &prev_estimates);
        // F-77：清理已不在池内的在途计数条目（在途请求经 Arc 独立释放，不受影响）
        {
            let mut inflight = safe_lock(&self.inflight);
            inflight.retain(|uid, _| entries.contains_key(uid));
        }
        // 账号×模型冷却只回收过期条目：取消勾选 / 分组过滤 / 停池都不删除
        // 有效冷却（重新启用后仍在窗口内的限流应继续生效）。空集 purge 语义
        // 即「只清过期」，先释放 entries 锁再扫库，避免持池锁做 IO。
        drop(entries);
        self.purge_model_cooldowns(&HashSet::new());
    }

    /// 从 CodeArts 账号同步池（阶段2）：专用池实例，全量重建语义同 sync_from_wb。
    /// AK/SK 明文不入池（jwt 槽位留空），请求期真凭证由 codearts_identity 回调
    /// 按次解析；enabled 列表即生效入池白名单，空令牌账号（无 AK/SK）跳过。
    pub fn sync_from_codearts(&self, accounts: &[CodeartsSyncAccount], enabled: &[String]) {
        let mut entries = safe_lock(&self.entries);
        // 预估记账续存（issue #245）：重建前收走、重建后按 uid 回填
        //（快照换新只续均耗不续计数）
        let prev_estimates = take_estimates(&entries);
        entries.clear();
        let enabled_set: HashSet<&str> = enabled.iter().map(|s| s.as_str()).collect();
        for a in accounts {
            if !enabled_set.contains(a.uid.as_str()) || !a.enabled {
                continue;
            }
            entries.insert(
                a.uid.clone(),
                PoolEntry {
                    uid: a.uid.clone(),
                    name: a.name.clone(),
                    // AK/SK 零明文：池内凭证槽位恒空
                    jwt: String::new(),
                    credits: a.credits,
                    credits_expire_at: a.credits_expire_at,
                    credits_fetched_at: a.credits_fetched_at,
                    disabled: false,
                    sync_disabled: false,
                    err_count: 0,
                    until: 0,
                    reason: String::new(),
                    device_id: String::new(),
                    machine_id: String::new(),
                    hard_until: 0,
                    last_used: 0,
                    successes: 0,
                    failures: 0,
                    cb_trips: 0,
                    domain: String::new(),
                    enterprise_id: String::new(),
                    global_region: false,
                    refresh_invalid: false,
                    // CodeArts 形态无账号级出站代理（wb 独有字段）
                    proxy_url: None,
                    reqs_since_snapshot: 0,
                    cost_per_req: 0.0,
                },
            );
        }
        restore_estimates(&mut entries, &prev_estimates);
        {
            let mut inflight = safe_lock(&self.inflight);
            inflight.retain(|uid, _| entries.contains_key(uid));
        }
        // 公平轮转差分基线 rebase（2026-12-01 审查修复）：全量重建把 entries.credits
        // 回填为账号库快照值，last_balance 若仍持重建前基线，下一次 observe_balance
        // 会把「重建回填差」误记消耗（score 虚增）。重建后把基线拨到回填值，差分
        // 从回填点起算。锁序 entries → fair：先收基线数据再放 entries 锁
        let baselines: Vec<(String, f64)> = entries
            .values()
            .filter_map(|e| e.credits.map(|c| (e.uid.clone(), c)))
            .collect();
        drop(entries);
        {
            let mut fair = safe_lock(&self.fair);
            for (uid, c) in baselines {
                fair.last_balance.insert(uid, c);
            }
        }
    }

    /// 指定 uid 取号（T2.4 会话粘性）：账号 healthy 时返回其凭证，否则 None。
    /// `skip_credit_filters`：跳过积分维度过滤（issue #111 免费模型豁免，
    /// 仅 Qoder 免费模型取号路径传 true），见 [`selectable`]
    pub fn pick_by_uid(&self, uid: &str, skip_credit_filters: bool) -> Option<PickedAccount> {
        self.pick_by_uid_for_model(uid, skip_credit_filters, None)
    }

    /// 同 [pick_by_uid]，附加模型维度过滤：`model = Some(m)` 时该账号的 m
    /// 处于 429 账号×模型冷却中则返回 None（粘性/专一随之失效并回落）。
    pub fn pick_by_uid_for_model(
        &self,
        uid: &str,
        skip_credit_filters: bool,
        model: Option<&str>,
    ) -> Option<PickedAccount> {
        // 注意：本方法在 sticky0 探测路径被高频调用（仅校验不服务），不得在此
        // 记预估/last_used——实际服务点由 pick_excluding_constrained_ev_matching
        // （dedicated 分支 + 主路径直写）与 pick_sticky_yield（三分支）记账，
        // 避免探测/二次取号双计数
        let entries = safe_lock(&self.entries);
        let cooldowns = safe_lock(&self.account_model_cooldowns);
        let now = now_ts();
        let tried = HashSet::new();
        let reserve = self.reserve_credits();
        entries
            .get(uid)
            .filter(|e| {
                selectable_for_model(
                    e,
                    model,
                    &tried,
                    now,
                    reserve,
                    skip_credit_filters,
                    Some(&cooldowns),
                )
            })
            .map(|e| PickedAccount {
                uid: e.uid.clone(),
                jwt: e.jwt.clone(),
                device_id: e.device_id.clone(),
                machine_id: e.machine_id.clone(),
                domain: e.domain.clone(),
                enterprise_id: e.enterprise_id.clone(),
                global_region: e.global_region,
                proxy_url: e.proxy_url.clone(),
                // 专一/粘性锁定：忽略 busy 过滤（语义即「锁定即用」），无条件绑定
                over_limit: true,
            })
    }

    /// 带 Key 约束取号（F-35 子 Key 体系，批次3）：
    /// - `dedicated`：专一模式绑定 uid（healthy 即直接锁定，绕过策略）
    /// - `allowed`：上游白名单过滤（None = 不限；`Some(空集)` = 过滤全部——
    ///   issue #30 混合白名单借空集表达「该池被此 Key 排除」，调用方可有意传入）
    /// - 调度策略沿用池当前策略（子 Key「临期优先」= 池默认 expire_first，
    ///   池策略本身即用户可选的临期/积分/加权等模式；约束仅做过滤与锁定）
    pub fn pick_excluding_constrained(
        &self,
        tried: &HashSet<String>,
        allowed: Option<&HashSet<String>>,
        dedicated: Option<&str>,
    ) -> Option<PickedAccount> {
        // 积分维度过滤无豁免（false）：免费模型豁免仅 Qoder 走 ev 版本
        self.pick_excluding_constrained_ev(tried, allowed, dedicated, false)
            .map(|(p, _)| p)
    }

    /// 同 [pick_excluding_constrained]，附带 F-77 调度事件（[SCHED] 日志用），
    /// 并内置防惊群让位（T2.2：100ms 内重复选中同一 uid 且有其他候选时让位）：
    /// - `busy_yield`：候选中存在被并发上限过滤的 busy 账号（让位给空闲账号）
    /// - `busy_fallback`：全部候选 busy，降级取 inflight 最小者（不过载拒绝）
    pub fn pick_excluding_constrained_ev(
        &self,
        tried: &HashSet<String>,
        allowed: Option<&HashSet<String>>,
        dedicated: Option<&str>,
        skip_credit_filters: bool,
    ) -> Option<(PickedAccount, Option<String>)> {
        // 无模型上下文（健康检查/目录抓取等诊断路径）沿用账号级口径。
        self.pick_excluding_constrained_core(
            tried,
            allowed,
            dedicated,
            skip_credit_filters,
            None,
            None,
        )
    }

    /// 同 [pick_excluding_constrained_ev]，附加账号×模型冷却谓词过滤（issue #206）：
    /// `model_filter(uid)` 返回 false = 该账号对此模型不可用（(uid, model) 冷却中，
    /// 上游 429 为模型维度限流）。谓词在池锁内调用，须只读外部状态、不得回调池方法
    #[allow(dead_code)]
    pub fn pick_excluding_constrained_ev_matching(
        &self,
        tried: &HashSet<String>,
        allowed: Option<&HashSet<String>>,
        dedicated: Option<&str>,
        skip_credit_filters: bool,
        model_filter: &dyn Fn(&str) -> bool,
    ) -> Option<(PickedAccount, Option<String>)> {
        self.pick_excluding_constrained_core(
            tried,
            allowed,
            dedicated,
            skip_credit_filters,
            None,
            Some(model_filter),
        )
    }

    /// 同 [pick_excluding_constrained_ev]，附加模型维度过滤：`model = Some(m)`
    /// 时跳过该账号上 m 处于 429 冷却的候选（账号级状态仍按原规则判定）。
    pub fn pick_excluding_constrained_for_model(
        &self,
        tried: &HashSet<String>,
        allowed: Option<&HashSet<String>>,
        dedicated: Option<&str>,
        skip_credit_filters: bool,
        model: Option<&str>,
    ) -> Option<(PickedAccount, Option<String>)> {
        self.pick_excluding_constrained_core(
            tried,
            allowed,
            dedicated,
            skip_credit_filters,
            model,
            None,
        )
    }

    /// [pick_excluding_constrained_ev] 的统一实现。模型维度冷却有两条来源：
    /// 池内 `account_model_cooldowns`（`model`，本地持久化冷却）与外部谓词
    /// （`model_filter`，兼容既有路由级调用，issue #206）；两者可同时生效。
    fn pick_excluding_constrained_core(
        &self,
        tried: &HashSet<String>,
        allowed: Option<&HashSet<String>>,
        dedicated: Option<&str>,
        skip_credit_filters: bool,
        model: Option<&str>,
        model_filter: Option<&dyn Fn(&str) -> bool>,
    ) -> Option<(PickedAccount, Option<String>)> {
        // 专一模式：绑定账号 healthy 且未试错过 → 直接锁定（专一绑定不让位）；
        // 绑定账号同样过模型过滤——冷却中则视为不可用，由调用方走无健康收尾
        if let Some(uid) = dedicated {
            if !tried.contains(uid) && model_filter.map_or(true, |f| f(uid)) {
                if let Some(p) = self.pick_by_uid_for_model(uid, skip_credit_filters, model) {
                    self.touch_last_used(uid);
                    return Some((p, None));
                }
            }
        }
        let mut entries = safe_lock(&self.entries);
        let strategy = *safe_lock(&self.strategy);
        let now = now_ts();
        let reserve = self.reserve_credits();
        let all_cands: Vec<&PoolEntry> = {
            let cooldowns = safe_lock(&self.account_model_cooldowns);
            entries
                .values()
                .filter(|e| {
                    selectable_for_model(
                        e,
                        model,
                        tried,
                        now,
                        reserve,
                        skip_credit_filters,
                        Some(&cooldowns),
                    )
                })
                .filter(|e| allowed.map_or(true, |a| a.contains(&e.uid)))
                .filter(|e| model_filter.map_or(true, |f| f(&e.uid)))
                .collect()
        };

        // F-77 busy 过滤 + 全 busy 降级
        let inflight = self.inflight_snapshot();
        let limit = self.concurrency_limit();
        let (cands, busy_fallback) = busy_filter(&all_cands, &inflight, limit);
        let rand_seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() ^ (d.subsec_nanos() as u64).wrapping_mul(0x9e3779b97f4a7c15))
            .unwrap_or(0);
        let picked = if busy_fallback {
            all_cands
                .iter()
                .copied()
                .min_by_key(|e| inflight_of(e, &inflight))
        } else {
            self.pick_candidates(&cands, strategy, rand_seed, now, &inflight)
        };
        if picked.is_none() {
            // 全池不可取（含预估暂停/零积分/冷却）：锁外触发预估逼近检查——
            // 全部候选被预估过滤暂停时同样需要尽快核实真实余额（拨新恢复调度）
            drop(entries);
            self.maybe_trigger_credit_refresh();
            return None;
        }
        let mut picked = picked.unwrap();

        // 防惊群：100ms 内重复选中同一 uid 且还有其他候选 → 让位（T2.2）；
        // 全 busy 降级路径不参与——min(inflight) 本身即负载分散，策略让位反而
        // 会破坏「取在途最小者」语义（F-77）。
        // FairRotation 也不参与（PR #187 移植审查修复）：严格轮转/加权份额本身
        // 就是防热点的，连选是权重份额的正常表现；若参与让位，权重 2 的账号
        // 每次连选都被改派 → 实际服务比被拉回 1:1，加权公平完全失效
        if !busy_fallback && cands.len() > 1 && strategy != PoolStrategy::FairRotation {
            let mut recent = safe_lock(&self.recent_pick);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if recent.0 == picked.uid && now_ms - recent.1 < 100 {
                // 临时 Vec 提升为 let 绑定（E0716）：内联临时值在语句末即释放，
                // 而其元素借用（&PoolEntry）被 pick_candidates 返回值延续到 alt 使用
                let alts: Vec<&PoolEntry> = cands
                    .iter()
                    .copied()
                    .filter(|e| e.uid != picked.uid)
                    .collect();
                if let Some(alt) = self.pick_candidates(
                    &alts,
                    strategy,
                    rand_seed.wrapping_add(1),
                    now,
                    &inflight,
                ) {
                    picked = alt;
                }
            }
            *recent = (picked.uid.clone(), now_ms);
        }
        let account = PickedAccount {
            uid: picked.uid.clone(),
            jwt: picked.jwt.clone(),
            device_id: picked.device_id.clone(),
            machine_id: picked.machine_id.clone(),
            domain: picked.domain.clone(),
            enterprise_id: picked.enterprise_id.clone(),
            global_region: picked.global_region,
            proxy_url: picked.proxy_url.clone(),
            // busy_fallback 降级（全候选 busy 取 in-flight 最小者）保留「不过载拒绝」
            // 既有语义 → 无条件绑定；正常路径交由路由侧 CAS 复核
            over_limit: busy_fallback,
        };
        // F-77⑤ 可观测：busy 让位/降级事件（无 busy 过滤发生则 None）
        let event = if limit > 0 && busy_fallback {
            Some(format!(
                "busy_fallback picked={} inflight={} limit={}",
                picked.uid,
                inflight_of(picked, &inflight),
                limit
            ))
        } else if limit > 0 && cands.len() < all_cands.len() {
            Some(format!(
                "busy_yield filtered={} picked={}",
                all_cands.len() - cands.len(),
                picked.uid
            ))
        } else {
            None
        };
        drop(cands); // 释放 entries 不可变借用后再更新 last_used
        if let Some(e) = entries.get_mut(&account.uid) {
            e.last_used = now;
            // 预估记账（2026-11-22）：主取号路径直写点同步 +1（持锁内联，
            // 不能走 touch_last_used——std Mutex 不可重入）
            e.reqs_since_snapshot = e.reqs_since_snapshot.saturating_add(1);
        }
        drop(entries); // 先释放 entries 锁：record_fair_pick 内部按 entries→fair 取锁，
        // std Mutex 不可重入，持锁重入会死锁
        // 公平轮转记账后置（PR #187 审查修复）：防惊群让位/busy_fallback 降级
        // 都可能改选——仅对最终确定服务的账号记 `1/权重` 基准成本与取号序号
        if strategy == PoolStrategy::FairRotation {
            self.record_fair_pick(&account.uid, now);
        }
        // 预估逼近触发检查（2026-11-22）：取号成功同样可能正逼近保留线（预估
        // 已低于但未跌破 reserve 的窗口），节流触发主动余额刷新；锁外调用
        //（maybe_trigger 自取锁）
        self.maybe_trigger_credit_refresh();
        Some((account, event))
    }

    /// F-77④ 粘性让位取号：粘性账号 busy（inflight ≥ 并发上限）且池内存在其他
    /// 空闲健康候选时让位改走调度策略（并发健康优先于上游 KV cache 复用）；
    /// 全候选 busy / 未启用并发上限（limit=0）/ 无其他候选时保持粘性锁定。
    /// 返回 (账号, 调度事件)：事件非 None 时由调用方记 [SCHED] 日志
    /// （sticky_yield=让位改选 / sticky_fallback=全 busy 保持粘性 / 
    /// sticky_expire_yield=到期让位改选）。
    /// 2026-11-23 新增「到期让位」（sticky_expire_yield）：ExpireFirst 策略下，
    /// 指纹绑定 60s 滚动续期令活跃会话可全天粘住晚到期账号——先到期账号闲置到
    /// 过期（实测单账号日吞 250 请求、其余账号 0 请求）。粘住账号空闲但存在
    /// 「更早到期 ≥12h」的空闲候选时让位改选；路由侧 clean success 后按实际
    /// 服务者回绑（bind 覆盖旧绑定），后续请求自愈迁移到临期账号。
    /// `explicit`（显式 conversationId 绑定，用户手动固定 + 30m TTL）不让位：
    /// 用户意图优先于策略收益。
    pub fn pick_sticky_yield(
        &self,
        sticky_uid: &str,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
        explicit: bool,
    ) -> Option<(PickedAccount, Option<String>)> {
        self.pick_sticky_yield_for_model(sticky_uid, allowed, skip_credit_filters, None, explicit)
    }

    /// 同 [pick_sticky_yield]，附加模型维度过滤：粘性账号在 m 上处于 429
    /// 冷却时不命中（回落到普通选号），其他模型不受影响。
    pub fn pick_sticky_yield_for_model(
        &self,
        sticky_uid: &str,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
        model: Option<&str>,
        explicit: bool,
    ) -> Option<(PickedAccount, Option<String>)> {
        let sticky = self.pick_by_uid_for_model(sticky_uid, skip_credit_filters, model)?;
        let limit = self.concurrency_limit();
        let inflight = self.inflight_snapshot();
        let sticky_inflight = inflight.get(sticky_uid).copied().unwrap_or(0);
        if limit == 0 || sticky_inflight < limit {
            // 到期让位（ExpireFirst 专属，2026-11-23）：粘住账号空闲也可能压着
            // 临期账号不放——判定存在更早到期的空闲候选时让位一次。让位失败
            // （无更早候选/间隙消失）保持粘性，与 busy 让位回退口径一致；
            // 显式绑定不让位（用户固定意图优先）
            if !explicit {
                if let Some((yielded, event)) =
                    self.sticky_expire_yield(sticky_uid, allowed, skip_credit_filters)
                {
                    return Some((yielded, Some(event)));
                }
            }
            // 快照判定空闲：绑定语义交路由侧 CAS 复核（TOCTOU 收紧）；
            // limit=0 未启用上限，CAS 侧按无条件绑定处理
            let mut sticky = sticky;
            sticky.over_limit = false;
            // 直连服务路径同样更新 last_used（审查修复）：否则活跃粘性账号
            // 恒判 starving，非粘性流量持续抢占粘性账号
            self.touch_last_used(sticky_uid);
            return Some((sticky, None));
        }
        // 粘性账号 busy：判定其他健康候选（同 allowed 约束；首轮无 tried）是否存在空闲
        let reserve = self.reserve_credits();
        let (has_other, has_idle) = {
            let entries = safe_lock(&self.entries);
            let cooldowns = safe_lock(&self.account_model_cooldowns);
            let now = now_ts();
            let tried = HashSet::new();
            // has_other：fold 只遍历已通过 selectable/allowed 过滤的条目，
            // 能进到闭包即说明存在其他健康候选
            entries
                .values()
                .filter(|e| {
                    e.uid != sticky_uid
                        && selectable_for_model(
                            e,
                            model,
                            &tried,
                            now,
                            reserve,
                            skip_credit_filters,
                            Some(&cooldowns),
                        )
                })
                .filter(|e| allowed.is_none_or(|a| a.contains(&e.uid)))
                .fold((false, false), |(_any, idle), e| {
                    (true, idle || inflight_of(e, &inflight) < limit)
                })
        };
        if !has_other {
            self.touch_last_used(sticky_uid);
            return Some((sticky, None));
        }
        if !has_idle {
            // 全 busy：保持粘性（粘性缓存收益 > 换一个同样 busy 的账号）
            self.touch_last_used(sticky_uid);
            return Some((
                sticky,
                Some(format!(
                    "sticky_fallback uid={sticky_uid} inflight={} limit={limit} all_busy=1",
                    sticky_inflight
                )),
            ));
        }
        // 让位：空闲候选中走调度策略（重取锁；候选在间隙被移除则回退保持粘性）
        let mut entries = safe_lock(&self.entries);
        let now = now_ts();
        let tried = HashSet::new();
        let idle: Vec<&PoolEntry> = {
            let cooldowns = safe_lock(&self.account_model_cooldowns);
            entries
                .values()
                .filter(|e| {
                    e.uid != sticky_uid
                        && selectable_for_model(
                            e,
                            model,
                            &tried,
                            now,
                            reserve,
                            skip_credit_filters,
                            Some(&cooldowns),
                        )
                })
                .filter(|e| allowed.map_or(true, |a| a.contains(&e.uid)))
                .filter(|e| inflight_of(e, &inflight) < limit)
                .collect()
        };
        let strategy = *safe_lock(&self.strategy);
        let rand_seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() ^ (d.subsec_nanos() as u64).wrapping_mul(0x9e3779b97f4a7c15))
            .unwrap_or(0);
        let Some(picked) = self.pick_candidates(&idle, strategy, rand_seed, now, &inflight) else {
            // 回退保持粘性（让位候选在间隙消失）：持 entries 锁内直改 last_used——
            // touch_last_used 会二次取 entries 锁死锁（std Mutex 不可重入）；与
            // 全 busy/无其他候选回退分支同口径，粘性账号持续服务须记账，否则
            // 加权策略的闲置补偿因子失真（持续服务却像闲置）
            if let Some(e) = entries.get_mut(sticky_uid) {
                e.last_used = now;
                // 预估记账（2026-11-22）：让位回退粘性直写点同步 +1（持锁内联）
                e.reqs_since_snapshot = e.reqs_since_snapshot.saturating_add(1);
            }
            // 预估逼近触发检查：先放 entries 锁再调（maybe_trigger 自取锁，不可重入）
            drop(entries);
            self.maybe_trigger_credit_refresh();
            return Some((sticky, None));
        };
        let account = PickedAccount {
            uid: picked.uid.clone(),
            jwt: picked.jwt.clone(),
            device_id: picked.device_id.clone(),
            machine_id: picked.machine_id.clone(),
            domain: picked.domain.clone(),
            enterprise_id: picked.enterprise_id.clone(),
            global_region: picked.global_region,
            proxy_url: picked.proxy_url.clone(),
            // 让位候选取自快照空闲集：绑定语义交路由侧 CAS 复核（TOCTOU 收紧）
            over_limit: false,
        };
        let event = Some(format!(
            "sticky_yield from={sticky_uid} to={} inflight={} limit={}",
            picked.uid, sticky_inflight, limit
        ));
        if let Some(e) = entries.get_mut(&account.uid) {
            e.last_used = now;
            // 预估记账（2026-11-22）：让位改选直写点同步 +1（持锁内联）
            e.reqs_since_snapshot = e.reqs_since_snapshot.saturating_add(1);
        }
        drop(entries); // 先释放 entries 锁：record_fair_pick 内部按 entries→fair 取锁
        // 公平轮转记账后置（PR #187 审查修复）：仅对最终确定服务的账号记账，
        // 口径与主取号路径一致（见 pick_excluding_constrained_ev 同名注释）
        if strategy == PoolStrategy::FairRotation {
            self.record_fair_pick(&account.uid, now);
        }
        // 预估逼近触发检查（2026-11-23 覆盖缺口修复）：busy 让位改选同样可能
        // 逼近保留线，与主取号路径成功口径一致；锁外调用
        self.maybe_trigger_credit_refresh();
        Some((account, event))
    }

    /// 到期让位判定（2026-11-23，expire_first 穿透粘性层）：
    /// 仅 `ExpireFirst` 策略生效；粘住账号空闲时，若存在「到期更早 ≥12h」的
    /// 空闲健康候选则让位改选之（沿用 busy 让位的候选口径：selectable +
    /// allowed 约束 + inflight < limit）。12h 迟滞防抖动：临期窗口内双方到期
    /// 相近时保持粘性（KV cache 收益 > 顺序收益）；让位后路由侧 clean success
    /// 回绑，绑定迁移到临期账号，下一请求直接粘住新账号（自愈闭环）。
    /// 返回 None = 不让位（非 ExpireFirst / 无更早候选 / 候选间隙消失）
    const STICKY_EXPIRE_YIELD_MARGIN_SECS: i64 = 12 * 3600;

    fn sticky_expire_yield(
        &self,
        sticky_uid: &str,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
    ) -> Option<(PickedAccount, String)> {
        let strategy = *safe_lock(&self.strategy);
        if strategy != PoolStrategy::ExpireFirst {
            return None;
        }
        let inflight = self.inflight_snapshot();
        let limit = self.concurrency_limit();
        let reserve = self.reserve_credits();
        let mut entries = safe_lock(&self.entries);
        let now = now_ts();
        // 粘住账号自身到期（None/0 = 无到期时间 → 排在一切有到期账号之后，
        // 不构成让位基准——与 ExpireFirst 排序「有到期优先于无到期」同口径）
        let sticky_exp = entries.get(sticky_uid).and_then(|e| e.credits_expire_at).filter(|t| *t > 0);
        // 空闲候选中找「比粘住账号早到期 ≥12h」者（ExpireFirst 最优者）。
        // limit=0（未启用并发上限）时无 busy 概念，不过滤在途数——`x < 0` 恒假
        // 曾把到期让位通道整体堵死（审查修复）
        let tried = HashSet::new();
        let target = entries
            .values()
            .filter(|e| e.uid != sticky_uid && selectable(e, &tried, now, reserve, skip_credit_filters))
            .filter(|e| allowed.map_or(true, |a| a.contains(&e.uid)))
            .filter(|e| limit == 0 || inflight_of(e, &inflight) < limit)
            .filter(|e| {
                e.credits_expire_at
                    .map_or(false, |t| {
                        t > 0
                            && sticky_exp
                                .map_or(true, |s| s - t >= Self::STICKY_EXPIRE_YIELD_MARGIN_SECS)
                    })
            })
            .min_by_key(|e| e.credits_expire_at.unwrap_or(i64::MAX))
            .map(|e| {
                (
                    e.uid.clone(),
                    e.jwt.clone(),
                    e.device_id.clone(),
                    e.machine_id.clone(),
                    e.domain.clone(),
                    e.enterprise_id.clone(),
                    e.global_region,
                    e.proxy_url.clone(),
                )
            })?;
        // 让位成功 → 粘住账号本次不服务请求，不记账：与 busy 让位成功路径
        // 口径一致（仅对最终确定服务的账号 last_used/reqs +1，L1201 注释）。
        // 若对 sticky 也 +1，其预估消耗被虚增 → reserve 过滤与主动余额刷新
        // 被提前触发；last_used 虚新则让加权策略闲置补偿失真
        if let Some(e) = entries.get_mut(&target.0) {
            e.last_used = now;
            e.reqs_since_snapshot = e.reqs_since_snapshot.saturating_add(1);
        }
        let event = format!("sticky_expire_yield from={sticky_uid} to={}", target.0);
        let account = PickedAccount {
            uid: target.0,
            jwt: target.1,
            device_id: target.2,
            machine_id: target.3,
            domain: target.4,
            enterprise_id: target.5,
            global_region: target.6,
            proxy_url: target.7,
            // 候选取自快照空闲集：绑定语义交路由侧 CAS 复核（TOCTOU 收紧）
            over_limit: false,
        };
        drop(entries); // 释放 entries 锁：maybe_trigger 内部自取锁（不可重入）
        self.maybe_trigger_credit_refresh();
        Some((account, event))
    }

    /// 更新账号凭证（T2.6：网关 401 刷新后回填，后续取号即用新 token）
    pub fn update_jwt(&self, uid: &str, jwt: &str) {
        let mut entries = safe_lock(&self.entries);
        if let Some(e) = entries.get_mut(uid) {
            e.jwt = jwt.to_string();
        }
    }

    /// 按 uid 取账号展示名（请求日志用）；不在池中返回空串（日志侧显示 "-"）
    pub fn name_of(&self, uid: &str) -> String {
        safe_lock(&self.entries)
            .get(uid)
            .map(|e| e.name.clone())
            .unwrap_or_default()
    }

    /// 按 uid 取回查凭证（issue #251：get_session_usage 账单挂上游真实 session，
    /// 必须用服务该 session 的账号）；不在池中返回 None（调用方按失败计数留痕）
    pub fn creds_of(&self, uid: &str) -> Option<(String, String, String)> {
        safe_lock(&self.entries)
            .get(uid)
            .map(|e| (e.jwt.clone(), e.device_id.clone(), e.machine_id.clone()))
    }

    /// F-78 批次 3：refresh_token 判定失效 → 运行时禁用（前端 refresh_jwt 失败联动；
    /// 持久化标记由 record_refresh_failure 写 accounts 文件，重启后经 sync_from_accounts 同步）
    pub fn note_refresh_invalid(&self, uid: &str) {
        let mut entries = safe_lock(&self.entries);
        if let Some(e) = entries.get_mut(uid) {
            e.refresh_invalid = true;
            e.disabled = true;
            e.reason = "refresh_token_invalid".to_string();
        }
    }

    /// 记录错误并冷却（T2.2 错误三态 + 分级冷却）——无上游解冻信息的便捷入口，
    /// 委托 [`Self::note_error_until`]（unfreeze=None 维持既有固定时长口径）
    pub fn note_error(&self, uid: &str, kind: ErrKind) {
        self.note_error_until(uid, kind, None);
    }

    /// 短让位冷却通道（2026-12-01 审查修复）：绕过 [`clamp_unfreeze`] 的 60s 下限。
    /// 并发名额满（码道 TM.00001041）等**容量信号**的可恢复尺度是秒级——会话一
    /// 结束名额立刻回吐；60s 下限会把调用方的 3s 让位意图静默钳成 60s，多账号池
    /// 十几秒内被同一条 1041 逐个打冷、换号路失效（老事故复发）。上限仍钳 7d
    /// 防调用侧异常把账号钉死过久。
    pub fn note_error_short(&self, uid: &str, kind: ErrKind, secs: i64) {
        let now = now_ts();
        self.note_error_until_inner(uid, kind, Some(now + secs.clamp(1, 7 * 24 * 3600)), false);
    }

    /// 记录上游 429/SoftRate 限流（issue #178）：上游下发 Retry-After（秒）时以
    /// now+Retry-After 为解冻时刻（走 [`Self::note_error_until`] 统一钳制
    /// [now+60s, now+7d]，下限兜底防短退避解冻后立刻重试）；未下发时维持
    /// SoftRate 默认 60s。其余 ErrKind 原样委托（各分类固定时长口径不变）。
    pub fn note_error_retry_after(&self, uid: &str, kind: ErrKind, retry_after: Option<u64>) {
        if kind == ErrKind::SoftRate {
            if let Some(secs) = retry_after {
                // 源头钳制 + saturating_add（2026-12 审查，防畸形超大 Retry-After）：
                // 裸加法 debug 下 overflow panic（请求线程死亡）、release 回绕负值
                // 语义反转；上限对齐 note_error_short/clamp_unfreeze 的 7d 口径，
                // 正常值行为不变（[now+60s, now+7d] 钳制仍由 note_error_until 兜底）
                self.note_error_until(
                    uid,
                    kind,
                    Some(now_ts().saturating_add(secs.max(1).min(7 * 24 * 3600) as i64)),
                );
                return;
            }
        }
        self.note_error(uid, kind);
    }

    /// 记录错误并冷却，可携带上游文案解析出的**账号级**精确解冻时刻（issue #159）。
    /// 根因背景：单账号限额（6004/429 带解冻话术）此前会连带把模型级冷却表写至
    /// 解冻时刻 → 整池同名模型被 pool_health 跳过（无视其余健康账号）→ 回退池
    /// 无账号 → 503 no healthy。解耦后：账号级冷却精确到该账号的解冻时刻，
    /// 模型级冷却由调用方按错误类别另行判定。
    /// unfreeze 仅对账号级冷却类生效：
    /// - HardCredit → hard_until = unfreeze（缺省回退下个 04:00）；
    /// - PlanLimit/SoftRate/NotFound → until = unfreeze（缺省回退固定时长）；
    /// - SessionDead/Forbidden（禁用）与 Server/Client/None（熔断/计数）忽略该值，
    ///   维持既有行为。
    /// unfreeze 有效性钳制（防调用侧解析异常）：[now+60s, now+7d]；
    /// 秒级短让位走 [`Self::note_error_short`]（绕过 60s 下限）。
    /// 冷却/禁用标记发生时同步落一条 app.log（F-80 可观测）：
    /// `account cooldown: pool=<池> acct=<名称> uid=<uid> kind=<错误分类> action=<处置>`，
    /// 排查「账号何时、为何被打冷却→选池 no_healthy_account→跨池回退」链路时可直接定位
    pub fn note_error_until(&self, uid: &str, kind: ErrKind, unfreeze: Option<i64>) {
        self.note_error_until_inner(uid, kind, unfreeze, true);
    }

    /// [`Self::note_error_until`] 内核：`clamp=false` 时 unfreeze 原样生效
    /// （秒级短让位通道，见 [`Self::note_error_short`]）
    fn note_error_until_inner(&self, uid: &str, kind: ErrKind, unfreeze: Option<i64>, clamp: bool) {
        let now = now_ts();
        let mut entries = safe_lock(&self.entries);
        let mut cooldown_ev: Option<(String, String)> = None;
        let mut state_ev: Option<String> = None; // issue #220 P3：状态跃迁告警文案
        if let Some(e) = entries.get_mut(uid) {
            e.failures = e.failures.saturating_add(1);
            let mut action: Option<String> = None;
            match kind {
                ErrKind::SessionDead | ErrKind::Forbidden => {
                    let fresh = !e.disabled;
                    e.disabled = true;
                    e.reason = kind.as_str().to_string();
                    action = Some("action=disabled".to_string());
                    // issue #220 P3：Forbidden 首次禁用跃迁才告警（SessionDead 可由
                    // 凭证轮换自愈不推；重复 11140 由跃迁判定 + 24h 冷却双重防刷屏）
                    if kind == ErrKind::Forbidden && fresh {
                        state_ev = Some(format!(
                            "账号「{}」被上游限制（Forbidden），已临时停用",
                            e.name
                        ));
                    }
                }
                ErrKind::HardCredit => {
                    // 积分耗尽：优先上游解冻时刻（issue #159），缺省冷却到下个
                    // 04:00（凌晨 00:00–04:00 窗口内为当天，next_0400 语义），
                    // 到期自动恢复探测（F-29 v1.2）
                    let fresh_hard = e.hard_until <= now; // 原无活跃硬冷却 = 本次跃迁
                    let until = match unfreeze {
                        Some(u) => clamp_unfreeze(u, now),
                        None => next_0400(now),
                    };
                    e.hard_until = until;
                    e.reason = "hard_credit".to_string();
                    e.err_count = 0;
                    // issue #220 P3：积分耗尽跃迁告警（重复命中不刷屏）
                    if fresh_hard {
                        state_ev = Some(format!("账号「{}」积分耗尽，已进入保护冷却", e.name));
                    }
                    action = Some(format!(
                        "action=hard_cooldown until={} ({})",
                        fmt_local_ts(until),
                        if unfreeze.is_some() { "上游解冻时刻" } else { "下个04:00" }
                    ));
                }
                ErrKind::PlanLimit => {
                    // 套餐额度按自然日重置（Free 档每日额度）：缺省冷却取「固定 12h」
                    // 与「次日 04:00」的较早者——额度次日恢复时账号不必空等满 12h
                    // （22:39 命中 → 原口径锁到次日 10:39，白锁约 6.5h），同时
                    // 12h 上限兜底（10:00 命中时 12h 更早，仍取 12h）。
                    // unfreeze 分支（2026-12 审查问题4 语义裁决，方案 b）：上游明示
                    // 解冻时刻（付费档月度重置等）优先尊重、不叠加 04:00 封顶——
                    // clamp_unfreeze 的 [now+60s, now+7d] 钳制已防解析异常钉死，
                    // 「永不比缺省口径更长」的不变量仅对缺省分支成立，明示解冻
                    // 时刻可能晚于次日 04:00 属预期行为。只影响命中账号本身，
                    // 其余账号照常参与调度。
                    let until = match unfreeze {
                        Some(u) => {
                            if clamp {
                                clamp_unfreeze(u, now)
                            } else {
                                u
                            }
                        }
                        None => (now + kind.cooldown_duration().as_secs() as i64).min(next_0400(now)),
                    };
                    e.until = until;
                    e.reason = kind.as_str().to_string();
                    e.err_count = 0;
                    action = Some(format!(
                        "action=cooldown secs={} until={} ({})",
                        until - now,
                        fmt_local_ts(until),
                        if unfreeze.is_some() { "上游解冻时刻" } else { "固定时长与次日重置取早" }
                    ));
                    // P2 修复10：不重置 cb_trips——熔断记忆只应在 note_success 重置，
                    // 否则 Server 熔断记忆被非 Server 错误意外清零
                }
                ErrKind::SoftRate | ErrKind::NotFound => {
                    let until = match unfreeze {
                        Some(u) => {
                            if clamp {
                                clamp_unfreeze(u, now)
                            } else {
                                u
                            }
                        }
                        None => now + kind.cooldown_duration().as_secs() as i64,
                    };
                    e.until = until;
                    e.reason = kind.as_str().to_string();
                    e.err_count = 0;
                    action = Some(format!(
                        "action=cooldown secs={} until={} ({})",
                        until - now,
                        fmt_local_ts(until),
                        if unfreeze.is_some() { "上游解冻时刻" } else { "固定时长" }
                    ));
                    // P2 修复10：不重置 cb_trips——熔断记忆只应在 note_success 重置，
                    // 否则 Server 熔断记忆被非 Server 错误意外清零
                }
                ErrKind::PaidRestricted => {
                    // issue #145：付费受限（模型仅付费账号可用）是账号订阅档位与
                    // 模型的固有不匹配，非瞬时故障——不冷却不禁用不熔断（防止
                    // 免费账号被 403/400 兜底误冷却缩减可用池）。failures 计数
                    // 照加：不触发任何账号级处置，但会参与 weighted_score 成功率
                    // （×3.0 权重）软性拉低评分——有意取舍，保留调度侧「该账号
                    // 近期尝试受限模型」的可观测信号。换号重试仅覆盖 403/Solo
                    // 形态（400 形态经 retry_plan 判 Fatal 直接透传——多账号
                    // 同败时换号无意义，fail-fast）；根治靠单模型开关
                }
                _ => {
                    e.err_count += 1;
                    if e.err_count >= 3 {
                        // 熔断器：30m 起指数递增（×2/次），封顶 6h
                        let exp = 30 * 60u64 << e.cb_trips.min(4);
                        let capped = exp.min(6 * 3600);
                        let until = now + capped as i64;
                        e.until = until;
                        e.reason = "consecutive_errors".to_string();
                        e.err_count = 0;
                        e.cb_trips = e.cb_trips.saturating_add(1);
                        action = Some(format!(
                            "action=circuit_breaker secs={capped} until={}",
                            fmt_local_ts(until)
                        ));
                    }
                }
            }
            if let Some(a) = action {
                cooldown_ev = Some((e.name.clone(), a));
            }
        }
        drop(entries);
        // F-80：log_ctx 未装配（测试/未启动）时静默跳过，不产生日志副作用
        if let Some((name, ev)) = cooldown_ev {
            let ctx = safe_lock(&self.log_ctx).clone();
            if let Some((dir, label)) = ctx {
                crate::fs_utils::app_log(
                    &dir,
                    &format!(
                        "account cooldown: pool={label} acct={name} uid={uid} kind={} {ev}",
                        kind.as_str(),
                    ),
                );
            }
        }
        // issue #220 P3：状态跃迁主动告警（per-account × per-event 24h 冷却防重；
        // log_ctx 未装配（测试/未启动）静默跳过；经全局句柄弹桌面通知 + 渠道（审查修复 #2）
        if let Some(body) = state_ev {
            let ctx = safe_lock(&self.log_ctx).clone();
            if let Some((dir, label)) = ctx {
                crate::notify::notify_account_state(
                    crate::notify::global_app(),
                    &dir,
                    uid,
                    kind.as_str(),
                    &format!("账号状态告警（{label}）"),
                    &body,
                );
            }
        }
    }

    /// 记录成功（重置熔断与错误计数）
    pub fn note_success(&self, uid: &str) {
        let mut entries = safe_lock(&self.entries);
        if let Some(e) = entries.get_mut(uid) {
            e.err_count = 0;
            e.cb_trips = 0;
            e.successes = e.successes.saturating_add(1);
        }
    }

    /// 记录一次账号×模型冷却（429/模型限流专用）。
    ///
    /// 与 [`Self::note_error_until`] 的区别：
    /// - 只写 `(uid, model)`，不写 `PoolEntry.until`，因此同账号其他模型仍可选；
    /// - 不计入账号级 `failures`（模型维度信号不污染账号评分，口径同 PaidRestricted）；
    /// - 不启用/禁用账号，不碰 `hard_until` / `cb_trips`。
    ///
    /// `unfreeze`：上游文案解析出的解冻时刻；None 时按 `kind` 的默认时长
    /// （SoftRate=60s）。有效区间钳制到 `[now+1s, now+7d]`。
    /// PlanLimit 缺省口径与账号级 `note_error_until` 一致：取「固定 12h」与
    /// 「次日 04:00」的较早者——套餐额度按自然日重置，04:00 恢复后不必空等满 12h
    /// （冷却期选不到号 → 成功清冷却永不触发，平铺 12h 会跨过重置点）。
    pub fn note_model_error(&self, uid: &str, model: &str, kind: ErrKind, unfreeze: Option<i64>) {
        let now = now_ts();
        // 审查护栏（L）：下限 now+1s 与账号级 note_error_until 的 now+60s 口径不同
        // 为有意差异——模型级冷却窗口直接来自上游 Retry-After，上游明确给短窗口
        // （如 5s）应如实尊重新；账号级 60s 下限是防解析异常把账号级冷却钉成秒级
        let until = match unfreeze {
            Some(u) => u.clamp(now + 1, now + 7 * 24 * 3600),
            None => {
                let fixed = now + kind.cooldown_duration().as_secs().max(1) as i64;
                if kind == ErrKind::PlanLimit {
                    fixed.min(next_0400(now))
                } else {
                    fixed
                }
            }
        };
        // 只对已存在账号生效（与 note_error 口径一致），顺带取展示名
        let name = {
            let entries = safe_lock(&self.entries);
            let Some(e) = entries.get(uid) else { return };
            e.name.clone()
        };
        let ctx = safe_lock(&self.log_ctx).clone();
        // 内存与持久化在同一把表锁内完成，且落库用「最终窗口」（max 后的 until）：
        // ① 顺序/并发重复记账时，库里不会留下比内存更短的窗口（重启后窗口被缩短
        //    → 账号在额度未恢复时被重新选中，再次 429）；
        // ② 与 clear_model_error 互斥，杜绝「成功清内存并删库 → 晚到的 429 再落库」
        //    导致旧冷却在重启后复活。
        // 单行 UPSERT 是毫秒级本地写，持锁代价远低于窗口失真的排查成本。
        let mut persist_err = None;
        let final_until = {
            let mut map = safe_lock(&self.account_model_cooldowns);
            let inner = map.entry(uid.to_string()).or_default();
            // 写入时顺带回收本账号已过期条目
            inner.retain(|_, cd| cd.until > now);
            // 同一账号×模型可能被并发/后续请求重复记账：只延后不缩短。
            // 例：先解析到日额度 13:14:38，后一次只有通用 Retry-After 60s——
            // 若直接覆盖，账号会在额度未恢复时被重新选中并再次 429。
            let till = inner
                .get(model)
                .map(|cd| cd.until)
                .unwrap_or(0)
                .max(until);
            // 审查修复：窗口未变化（重复记账）时保留原 kind/set_at——「何时被限/
            // 错误类别」展示面不被后续（可能更轻的）记账漂移
            let (kind_str, set_at) = match inner.get(model) {
                Some(cd) if cd.until == till => (cd.kind.clone(), cd.set_at),
                _ => (kind.as_str().to_string(), now),
            };
            inner.insert(
                model.to_string(),
                ModelCooldown {
                    until: till,
                    kind: kind_str.clone(),
                    set_at,
                },
            );
            // 落库必须用上面 max 后的 till（不是本次计算值）：否则「先长后短」的
            // 顺序调用即可让库行短于内存窗口，重启后冷却提前失效。
            if let Some((dir, label)) = &ctx {
                let row = crate::store::docs::ModelCooldownRow {
                    pool: label.clone(),
                    uid: uid.to_string(),
                    model: model.to_string(),
                    until: till,
                    kind: kind_str,
                    set_at,
                };
                if let Err(e) =
                    crate::store::docs::account_model_cooldown_upsert(&crate::store::db(dir), &row)
                {
                    persist_err = Some(format!(
                        "account model cooldown persist failed: pool={label} uid={uid} model={model} err={e}"
                    ));
                }
            }
            till
        };
        let Some((dir, label)) = ctx else { return };
        if let Some(msg) = persist_err {
            // 写失败只记日志，不影响内存态调度——重启后才会有一次重撞。
            crate::fs_utils::app_log(&dir, &msg);
        }
        {
            let until = final_until;
            // 物理清理已解冻行：最多每 5 分钟扫一次，避免 429 风暴下反复全表扫。
            let last = self
                .last_model_cleanup
                .load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(last) >= 300
                && self
                    .last_model_cleanup
                    .compare_exchange(
                        last,
                        now,
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                    )
                    .is_ok()
            {
                let _ = crate::store::docs::account_model_cooldowns_delete_expired(
                    &crate::store::db(&dir),
                    now,
                );
            }
            crate::fs_utils::app_log(
                &dir,
                &format!(
                    "account model cooldown: pool={label} acct={name} uid={uid} model={model} kind={} secs={} until={} ({})",
                    kind.as_str(),
                    until - now,
                    fmt_local_ts(until),
                    if unfreeze.is_some() {
                        "上游解冻时刻"
                    } else if kind == ErrKind::PlanLimit {
                        "固定时长与次日重置取早"
                    } else {
                        "固定时长"
                    }
                ),
            );
        }
    }

    /// 清除账号×模型冷却（成功请求提前恢复用）；同时删持久化行。
    ///
    /// 快速路径：本账号在内存中**无任何条目**时跳过删库——本方法在每次成功请求
    /// 上都会走到，无条件 DELETE 会造成成功热路径写放大。安全性依据：启动/热重载
    /// `restore_model_cooldowns` 会把库中全部未过期行注入内存，内存无条目即库中
    /// 不存在未过期行（过期行由 `delete_expired`/purge 回收，本就不阻塞选号）。
    /// 保留「uid 有条目但无该 model」时的删库：覆盖过期行尚未回收的窗口，
    /// 保证重启后不复活。
    pub fn clear_model_error(&self, uid: &str, model: &str) {
        let ctx = safe_lock(&self.log_ctx).clone();
        let removed = {
            let mut map = safe_lock(&self.account_model_cooldowns);
            let had_uid_entry = map.contains_key(uid);
            let removed = map
                .get_mut(uid)
                .and_then(|inner| inner.remove(model))
                .is_some();
            if map.get(uid).map_or(false, |inner| inner.is_empty()) {
                map.remove(uid);
            }
            // uid 有条目时仍删一次（与 note_model_error 同锁：删库与 UPSERT 严格
            // 互斥，晚到的 429 不会在删库之后落下旧行导致重启后复活）。
            if had_uid_entry {
                if let Some((dir, label)) = &ctx {
                    let _ = crate::store::docs::account_model_cooldown_delete(
                        &crate::store::db(dir),
                        label,
                        uid,
                        model,
                    );
                }
            }
            removed
        };
        if !removed {
            return;
        }
        if let Some((dir, label)) = ctx {
            crate::fs_utils::app_log(
                &dir,
                &format!(
                    "account model cooldown cleared: pool={label} uid={uid} model={model} reason=success"
                ),
            );
        }
    }

    /// 清除指定账号的全部账号×模型冷却（账号级禁用/凭证失效等场景调用）：
    /// 内存与持久化行一并删除，避免账号已不可用时残留的 `(uid, model)` 行
    /// 继续污染账号页展示。
    pub fn clear_model_errors_for(&self, uid: &str) {
        let ctx = safe_lock(&self.log_ctx).clone();
        let removed: Vec<String> = {
            let mut map = safe_lock(&self.account_model_cooldowns);
            map.remove(uid)
                .map(|inner| inner.keys().cloned().collect())
                .unwrap_or_default()
        };
        if removed.is_empty() {
            return;
        }
        if let Some((dir, label)) = ctx {
            let store = crate::store::db(&dir);
            for model in &removed {
                let _ = crate::store::docs::account_model_cooldown_delete(
                    &store, &label, uid, model,
                );
            }
            crate::fs_utils::app_log(
                &dir,
                &format!(
                    "account model cooldown cleared: pool={label} uid={uid} models={} reason=account_unavailable",
                    removed.join(",")
                ),
            );
        }
    }

    /// 启动/热重载恢复：只接收本池标签、未过期且账号仍在池内的行；
    /// 与内存已有值取 max（热重载不缩短窗口）。
    pub fn restore_model_cooldowns(&self, pool: &str, rows: &[crate::store::docs::ModelCooldownRow]) {
        let now = now_ts();
        let entries = safe_lock(&self.entries);
        let mut map = safe_lock(&self.account_model_cooldowns);
        for row in rows {
            if row.pool != pool || row.until <= now || !entries.contains_key(&row.uid) {
                continue;
            }
            let inner = map.entry(row.uid.clone()).or_default();
            inner.retain(|_, cd| cd.until > now);
            let until = inner
                .get(&row.model)
                .map(|cd| cd.until)
                .unwrap_or(0)
                .max(row.until);
            inner.insert(
                row.model.clone(),
                ModelCooldown {
                    until,
                    kind: row.kind.clone(),
                    set_at: row.set_at,
                },
            );
        }
    }

    /// 账号在指定模型上的剩余冷却秒数；None = 未冷却/已过期。
    /// 选号热路径用 [`selectable_for_model`] 的批量判定，本方法供单测/诊断。
    #[allow(dead_code)]
    pub fn model_cooldown_remaining(&self, uid: &str, model: &str) -> Option<i64> {
        let map = safe_lock(&self.account_model_cooldowns);
        map.get(uid)
            .and_then(|inner| inner.get(model))
            .and_then(|cd| cd.remaining(now_ts()))
    }

    /// 指定模型在池内的最大剩余冷却秒数（给 DispatchError::ModelCooling 用）；
    /// 只统计仍在池内的账号，避免已移除账号的残留条目拖长提示。
    /// 调度侧用 [_in] 版本感知 Key 白名单；本方法保留给单测/外部诊断。
    #[allow(dead_code)]
    pub fn model_cooldown_remaining_max(&self, model: &str) -> Option<i64> {
        self.model_cooldown_remaining_max_in(model, None)
    }

    /// 同 [model_cooldown_remaining_max]，附加 Key 白名单作用域：
    /// 空候选归因时只应统计“该 Key 实际可用”的账号，避免把白名单外账号的
    /// 冷却秒数报给客户端。
    pub fn model_cooldown_remaining_max_in(
        &self,
        model: &str,
        allowed: Option<&HashSet<String>>,
    ) -> Option<i64> {
        let now = now_ts();
        let reserve = self.reserve_credits();
        let tried = HashSet::new();
        // 锁顺序：entries → account_model_cooldowns（与 note_model_error 一致）
        let entries = safe_lock(&self.entries);
        let map = safe_lock(&self.account_model_cooldowns);
        entries
            .iter()
            // 只统计“如果没有模型冷却就会可选”的账号：禁用/积分耗尽/白名单外
            // 不应把剩余秒数报给客户端（真实原因是 NoHealthy，不是 429）。
            .filter(|(_, e)| {
                allowed.map_or(true, |a| a.contains(&e.uid))
                    // 审查护栏（L）：skip_credit_filters 恒 false 与全部调用点真实口径
                    // 一致；未来若接入积分豁免（skip=true）路径，此处归因会漏算豁免
                    // 账号——届时需参数化本方法而不是静默改语义
                    && selectable(e, &tried, now, reserve, false)
            })
            .filter_map(|(uid, _)| map.get(uid)?.get(model)?.remaining(now))
            .max()
    }

    /// 池内是否存在“该模型可用”的账号：账号级可选 + 该模型未冷却 + Key 白名单。
    /// 调度预检专用；统计/展示仍用 [`Self::selectable_stats_in`] 的账号级口径。
    pub fn has_selectable_for_model(
        &self,
        model: &str,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
    ) -> bool {
        let entries = safe_lock(&self.entries);
        let cooldowns = safe_lock(&self.account_model_cooldowns);
        let now = now_ts();
        let tried = HashSet::new();
        let reserve = self.reserve_credits();
        entries.values().any(|e| {
            allowed.map_or(true, |a| a.contains(&e.uid))
                && selectable_for_model(
                    e,
                    Some(model),
                    &tried,
                    now,
                    reserve,
                    skip_credit_filters,
                    Some(&cooldowns),
                )
        })
    }

    /// 账号当前未过期的模型冷却快照（status/UI 用）
    pub fn model_cooldowns_of(&self, uid: &str) -> Vec<(String, ModelCooldown)> {
        let now = now_ts();
        let map = safe_lock(&self.account_model_cooldowns);
        let mut out: Vec<(String, ModelCooldown)> = map
            .get(uid)
            .map(|inner| {
                inner
                    .iter()
                    .filter(|(_, cd)| cd.until > now)
                    .map(|(m, cd)| (m.clone(), cd.clone()))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| a.1.until.cmp(&b.1.until));
        out
    }

    /// 热重载后清理已不在池内的账号条目 + 已过期条目，并同步删除持久化行。
    ///
    /// **空集保护**：`valid_uids` 为空表示上游账号集尚未装配或本次读取失败，
    /// 不能把「不在有效集」当成「账号已移除」——429 窗口可达日额度耗尽（约 14h），
    /// 误清会让重启后的账号立刻重撞限流。空集时只做过期回收，不删「非池内」行。
    pub fn purge_model_cooldowns(&self, valid_uids: &HashSet<String>) {
        let now = now_ts();
        let purge_missing = !valid_uids.is_empty();
        let mut removed: Vec<(String, String)> = Vec::new();
        {
            let mut map = safe_lock(&self.account_model_cooldowns);
            let mut stale_uids: Vec<String> = Vec::new();
            for (uid, inner) in map.iter_mut() {
                inner.retain(|model, cd| {
                    if cd.until <= now {
                        removed.push((uid.clone(), model.clone()));
                        false
                    } else {
                        true
                    }
                });
                if purge_missing && !valid_uids.contains(uid) {
                    for model in inner.keys() {
                        removed.push((uid.clone(), model.clone()));
                    }
                    stale_uids.push(uid.clone());
                }
            }
            for uid in stale_uids {
                map.remove(&uid);
            }
            map.retain(|_, inner| !inner.is_empty());
        }
        let ctx = safe_lock(&self.log_ctx).clone();
        if let Some((dir, label)) = ctx {
            let store = crate::store::db(&dir);
            for (uid, model) in removed {
                let _ = crate::store::docs::account_model_cooldown_delete(
                    &store, &label, &uid, &model,
                );
            }
        }
    }

    /// 手动清除运行期禁用（issue #278 P1-3「重新启用」后端入口）。
    /// 仅对「仅运行期禁用」条目生效（sync_disabled=false 且 disabled=true，
    /// 即网关 note_error 置位的内存态）；DB 同步侧禁用（sync_disabled=true，
    /// needs_relogin/refresh_token 失效）不在此清除——那条链路必须重新登录，
    /// 强行启用只会拿旧凭证继续 401。凭证有效性由调用方先探测（refresh
    /// access_token 成功后才调用本方法），此处纯内存复位不触上游。
    /// 返回是否发生了实际清除（false = 无此账号 / 属同步侧禁用 / 本就健康）
    pub fn clear_runtime_disabled(&self, uid: &str) -> bool {
        let mut entries = safe_lock(&self.entries);
        match entries.get_mut(uid) {
            Some(e) if e.disabled && !e.sync_disabled => {
                e.disabled = false;
                e.reason.clear();
                e.until = 0;
                e.err_count = 0;
                e.failures = 0;
                e.cb_trips = 0;
                // 审查修复（发现 1）：一并清除 refresh_invalid 残留——该标记与
                // disabled 同置（note_refresh_invalid）但不在复位清单中，而
                // diagnose 以 refresh_invalid 为最高优先级且不检查 disabled，
                // 复位后会输出 disabled=false + reason=disabled(refresh_token_invalid)
                // 的矛盾组合，503 session_dead 计数与徽标随之残留误报。前端
                // 「重新启用」已先刷新凭证成功，失效判定理应作废。hard_until
                // 有意不复位：hard_credit 次日 04:00 自动恢复（F-29 语义）
                e.refresh_invalid = false;
                true
            }
            _ => false,
        }
    }

    /// 按 uid 查询禁用来源（issue #278 P1-3 前端探测前置判断）：
    /// None = 不在池中；Some(true) = 同步侧禁用（需重登）；Some(false) = 仅运行期禁用
    /// （可「重新启用」）；健康条目返回 Some(false)（调用方以 disabled 判断）
    pub fn disable_origin(&self, uid: &str) -> Option<bool> {
        safe_lock(&self.entries)
            .get(uid)
            .map(|e| e.sync_disabled)
    }

    /// 清除所有账号的内存冷却状态（不影响 disabled/SessionDead）。
    /// 仅单测使用（断言返回的受影响账号数）；生产路径一律走
    /// [`Self::clear_cooldowns_detailed`]——UI 需要三类条目数汇总
    #[cfg(test)]
    pub fn clear_cooldowns(&self) -> usize {
        self.clear_cooldowns_detailed().0
    }

    /// 清除冷却并返回 `(受影响账号数, 账号级条目数, 模型级条目数)`。
    ///
    /// 账号数用于「清除影响面」判断（账号级 ∪ 模型级去重）；两个条目数供 UI
    /// 汇总「清除了 N 条记录」——模型级条目在内存与持久化表各存一份，调用方对
    /// 两份取 max，避免同一逻辑条目被计两次。
    pub fn clear_cooldowns_detailed(&self) -> (usize, usize, usize) {
        let mut entries = safe_lock(&self.entries);
        let now = now_ts();
        let mut cooled: HashSet<String> = entries
            .values()
            .filter(|e| (e.until > 0 && now < e.until) || (e.hard_until > 0 && now < e.hard_until))
            .map(|e| e.uid.clone())
            .collect();
        let account_entries = cooled.len();
        for e in entries.values_mut() {
            e.until = 0;
            e.hard_until = 0;
            e.err_count = 0;
            // 禁用条目的 reason 承载禁用归因（note_error_until 写入的
            // Forbidden/SessionDead 类别），diagnose 与 503 upstream_restricted
            // 注记依赖它——清冷却不得连带抹掉，否则 buddy-ai 11140 事故的
            // 误导场景（Forbidden 被标回 SessionDead）复发
            if !e.disabled {
                e.reason.clear();
            }
        }
        // 模型级冷却同样清除：否则用户点“清除冷却”后仍会被长窗口挡住。
        let mut model_entries = 0usize;
        {
            let mut map = safe_lock(&self.account_model_cooldowns);
            for (uid, inner) in map.iter() {
                let live = inner.values().filter(|cd| cd.until > now).count();
                if live > 0 {
                    cooled.insert(uid.clone());
                    model_entries += live;
                }
            }
            map.clear();
        }
        (cooled.len(), account_entries, model_entries)
    }

    /// 返回池状态列表
    pub fn status_list(&self) -> Vec<PoolStatus> {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let inflight = self.inflight_snapshot();
        let mut out: Vec<PoolStatus> = entries
            .values()
            .map(|e| PoolStatus {
                uid: e.uid.clone(),
                name: e.name.clone(),
                credits: e.credits,
                credits_expire_at: e.credits_expire_at,
                // 过期时间戳不再外泄（契约清理：reason/hard_until 随冷却过期一并置空）
                cooling: e.until > 0 && now < e.until,
                cooldown_until: if e.until > 0 && now < e.until { Some(e.until) } else { None },
                cooldown_reason: if e.until > 0 && now < e.until && !e.reason.is_empty() {
                    Some(e.reason.clone())
                } else {
                    None
                },
                hard_credit: e.hard_until > 0 && now < e.hard_until,
                hard_until: if e.hard_until > 0 && now < e.hard_until { Some(e.hard_until) } else { None },
                disabled: e.disabled,
                err_count: e.err_count,
                state: e.state_str(now).to_string(),
                inflight: inflight.get(&e.uid).copied().unwrap_or(0),
                refresh_invalid: e.refresh_invalid,
                account_model_cooldowns: self
                    .model_cooldowns_of(&e.uid)
                    .into_iter()
                    .map(|(model, cd)| ModelCooldownView {
                        model,
                        until: cd.until,
                        kind: cd.kind,
                        remaining_s: (cd.until - now).max(0),
                        set_at: cd.set_at,
                    })
                    .collect(),
            })
            .collect();
        out.sort_by(|a, b| a.uid.cmp(&b.uid));
        out
    }

    pub fn count(&self) -> usize {
        safe_lock(&self.entries).len()
    }

    /// 池内是否存在可选账号（healthy + 非零积分 + 未过期）。
    /// 统一调度选池健康预检用（§4.1 ④）；不含 Key 级白名单/专一约束——
    /// 那由各执行路径取号时自理，预检仅覆盖"池整体耗尽"场景
    pub fn has_selectable(&self) -> bool {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let tried = HashSet::new();
        let reserve = self.reserve_credits();
        // healthz/徽章口径恒不豁免（池通用可用性，免费模型豁免是请求级特例）
        entries.values().any(|e| selectable(e, &tried, now, reserve, false))
    }

    /// 同 [has_selectable]，附加 Key 级 uid 白名单过滤（issue #25 资源池绑定）：
    /// 绑定池 Key 的健康预检须感知白名单——池内仅剩白名单外账号时视为该池
    /// 对此 Key 不健康，走全局 fallback 开关回退另一池，而非取号阶段才失败。
    /// `allowed`：uid 白名单（None = 不限；`Some(空集)` = 过滤全部，即该池对此
    /// Key 不健康——issue #30 混合白名单的有意传参，语义同 pick_excluding_constrained）
    pub fn has_selectable_in(
        &self,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
    ) -> bool {
        self.selectable_stats_in(allowed, skip_credit_filters).1 > 0
    }

    /// 白名单内是否存在「对该模型可用」的账号（issue #206）：
    /// 在 has_selectable_in 基础上附加账号×模型冷却谓词——上游 429 为模型维度
    /// 限流，账号级 until 已不再钉死，pool_health 须按 (uid, model) 判定
    #[allow(dead_code)]
    pub fn has_selectable_matching(
        &self,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
        model_filter: &dyn Fn(&str) -> bool,
    ) -> bool {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let tried = HashSet::new();
        let reserve = self.reserve_credits();
        entries.values().any(|e| {
            selectable(e, &tried, now, reserve, skip_credit_filters)
                && allowed.map_or(true, |a| a.contains(&e.uid))
                && model_filter(&e.uid)
        })
    }

    /// 可选账号统计（诊断用，issue #29）：返回 (池内可选总数, 白名单内可选数)。
    /// `allowed` 语义同 has_selectable_in（None = 不限）；供 NoHealthy 错误
    /// 消息携带「池健康数 / 白名单命中数」，帮助用户自查 Key 约束配置
    pub fn selectable_stats_in(
        &self,
        allowed: Option<&HashSet<String>>,
        skip_credit_filters: bool,
    ) -> (usize, usize) {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let tried = HashSet::new();
        let reserve = self.reserve_credits();
        let mut total = 0usize;
        let mut in_allowed = 0usize;
        for e in entries.values() {
            if selectable(e, &tried, now, reserve, skip_credit_filters) {
                total += 1;
                if allowed.map_or(true, |a| a.contains(&e.uid)) {
                    in_allowed += 1;
                }
            }
        }
        (total, in_allowed)
    }

    /// 积分维度被排除但账号级状态健康的账号数（诊断归因，issue #237）。
    ///
    /// 调度预检 `has_selectable_in(allowed, false)` = false 时存在两种根因，
    /// 用户动作不同，须可区分：
    /// ① 账号级状态不健康（冷却/禁用/熔断）——查账号状态或等待冷却；
    /// ② 账号健康但被积分维度过滤整池排除（零积分 / 积分过期 / 低于
    ///    「账号保持剩余积分」阈值，含预估余额暂停）——调低阈值或补积分。
    /// 本方法返回 ② 的计数：healthy（含白名单过滤）且未通过 `selectable`
    /// 标准口径（skip_credit_filters=false）即为积分维度排除——tried 传空集
    /// （预检场景无 tried 概念），healthy 与 selectable 之间只剩积分过滤闸门，
    /// 口径与调度预检严格同源、不会漂移。
    pub fn credit_blocked_stats_in(&self, allowed: Option<&HashSet<String>>) -> usize {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let reserve = self.reserve_credits();
        let tried = HashSet::new();
        entries
            .values()
            .filter(|e| {
                e.healthy(now)
                    && allowed.map_or(true, |a| a.contains(&e.uid))
                    && !selectable(e, &tried, now, reserve, false)
            })
            .count()
    }

    /// hard_credit（积分耗尽）账号统计（issue #156）：返回 (处于次日 04:00 硬冷却
    /// 的账号数, 最早恢复时刻 Unix 秒)。供 exhaust_message / no_healthy_detail
    /// 携带「积分耗尽·次日 04:00 恢复」语义，使客户端可见冷却原因与恢复时间
    /// （此前该状态只体现在管理端徽标与 app.log，对 API 客户端隐形）。
    /// 无冷却中账号时恢复时刻为 None。
    /// 禁用账号（SessionDead / refresh_token 失效）不计入——其 hard_until 可能是
    /// 禁用前遗留的截止时刻，计入会把「次日 04:00 自动恢复」挂在需重新登录的
    /// 账号上，排障方向被带偏（审查修复）。
    pub fn hard_credit_stats(&self) -> (usize, Option<i64>) {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let mut count = 0usize;
        let mut earliest: Option<i64> = None;
        for e in entries.values() {
            if e.hard_until > now && !e.disabled {
                count += 1;
                earliest = Some(match earliest {
                    Some(t) => t.min(e.hard_until),
                    None => e.hard_until,
                });
            }
        }
        (count, earliest)
    }

    /// 软冷却（账号级限流冷却）统计：返回 (处于软冷却中的账号数, 最早恢复
    /// 时刻 Unix 秒)。与 [Self::hard_credit_stats] 互补——hard 是「积分耗尽，
    /// 等次日 04:00」，软冷却是「上游限流，等几十秒」。
    ///
    /// 用途：池内账号全部处于软冷却时，`has_selectable_in` 为 false，
    /// 调度会判「无健康账号」并回 503——但真实根因是「上游限流中，稍后
    /// 重试」，应回 429 + 退避秒数，否则客户端把瞬时限流当网关故障。
    ///
    /// 排除连续错误熔断（`reason == "consecutive_errors"`，Server/Client 类
    /// 连续 5xx/4xx 触发）：熔断与限流共用 `until` 字段，但语义不同——
    /// 全池因上游故障熔断时按限流回 429「rate-limited」会误导客户端退避
    /// 策略（应回 503 无健康账号，附逐账号诊断）。
    pub fn soft_cooldown_stats(&self) -> (usize, Option<i64>) {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let mut count = 0usize;
        let mut earliest: Option<i64> = None;
        for e in entries.values() {
            if e.until > now
                && !e.disabled
                && e.hard_until <= now
                && e.reason != "consecutive_errors"
            {
                count += 1;
                earliest = Some(match earliest {
                    Some(t) => t.min(e.until),
                    None => e.until,
                });
            }
        }
        (count, earliest)
    }

    /// 诊断：返回所有账号被过滤的原因（用于 "no healthy account" 排查）
    pub fn diagnose(&self) -> Vec<PoolDiagnosis> {
        let entries = safe_lock(&self.entries);
        let now = now_ts();
        let reserve = self.reserve_credits();
        entries
            .values()
            .map(|e| {
                let reason = if e.refresh_invalid {
                    "disabled(refresh_token_invalid)".to_string()
                } else if e.disabled {
                    // 禁用类别按真实 reason 显示（buddy-ai 11140 事故实证的误导点）：
                    // Forbidden=上游风控限制（重登/续期无效，防重试放大），SessionDead=
                    // 登录失效（可重登自愈）。原硬编码把 Forbidden 禁用也标成
                    // SessionDead，把排障方向带偏到重新登录。
                    // 仅透出规范类别值（note_error_until 写入 kind.as_str()）——快照
                    // 恢复路径（sync_from_wb）的 CooldownEntry.reason 是与 error_type
                    // 独立的自由文案字段（签到侧可写任意串），非规范值一律回退
                    // SessionDead 原口径（禁用恢复语义本就只针对 SessionDead）
                    match e.reason.as_str() {
                        "SessionDead" | "Forbidden" => format!("disabled({})", e.reason),
                        _ => "disabled(SessionDead)".to_string(),
                    }
                } else if e.hard_until > 0 && now < e.hard_until {
                    format!("hard_credit(until_0400={}s)", e.hard_until - now)
                } else if e.until > 0 && now < e.until {
                    format!("cooldown(until={} remaining={}s)", e.until, e.until - now)
                } else if let Some(exp) = e.credits_expire_at {
                    if exp > 0 && exp < now {
                        // 与 selectable 口径一致：快照陈旧时过期值 fail-open 不排除，
                        // 标注实际可调度，避免排障被「credits_expired」误导
                        if e.reserve_filter_active(now) {
                            "credits_expired".to_string()
                        } else {
                            "healthy(credits_stale_fail_open)".to_string()
                        }
                    } else if exp > 0 {
                        if let Some(c) = e.credits {
                            if c <= 0.0 {
                                "zero_credits".to_string()
                            } else if c <= reserve {
                                // 保留积分阈值过滤（issue #91）：陈旧快照
                                // fail-open 不生效（缓存问题），标注供排查
                                if e.reserve_filter_active(now) {
                                    format!("low_credits(reserve={})", reserve)
                                } else {
                                    "healthy(credits_stale_fail_open)".to_string()
                                }
                            } else {
                                "healthy".to_string()
                            }
                        } else {
                            "healthy(no_credits_info)".to_string()
                        }
                    } else {
                        "healthy(no_expiry)".to_string()
                    }
                } else {
                    "healthy(no_expiry_info)".to_string()
                };
                PoolDiagnosis {
                    uid: e.uid.clone(),
                    name: e.name.clone(),
                    disabled: e.disabled,
                    // issue #278 P0-2：禁用来源透出——前端据此区分「网关运行期禁用」
                    // （可「重新启用」探测恢复）与「DB 同步侧禁用」（走重登/续期链路）
                    sync_disabled: e.sync_disabled,
                    until: e.until,
                    credits: e.credits,
                    credits_expire_at: e.credits_expire_at,
                    reason,
                }
            })
            .collect()
    }
}

/// 账号池诊断信息
pub struct PoolDiagnosis {
    pub uid: String,
    pub name: String,
    pub disabled: bool,
    /// 禁用来源（issue #278 P0-2）：true = DB 同步侧禁用（needs_relogin/SessionDead
    /// 冷却/refresh_token 失效，走重登链路）；false 且 disabled=true = 仅运行期
    /// 禁用（网关 note_error，可经「重新启用」探测恢复）
    pub sync_disabled: bool,
    pub until: i64,
    pub credits: Option<f64>,
    pub credits_expire_at: Option<i64>,
    pub reason: String,
}

pub struct PickedAccount {
    pub uid: String,
    pub jwt: String,
    pub device_id: String,
    pub machine_id: String,
    // WorkBuddy 上游凭证头字段（T2.1；SOLO 账号为空串/false）
    pub domain: String,
    pub enterprise_id: String,
    pub global_region: bool,
    /// 账号级独立出站代理（11140 事故批 P0）：随 PoolEntry 透传至 wb_upstream
    /// 构建带代理 agent；None/空 = 直连。SOLO 形态恒 None
    pub proxy_url: Option<String>,
    /// 绑定语义标记（审查 P1-4 TOCTOU 收紧）：true = 按既有语义无条件绑定
    /// （专一/粘性锁定、busy_fallback 降级——拒绝会破坏其锁定/兜底语义）；
    /// false = 路由侧绑定时经 CAS 复核「在途 < 并发上限」，已满则换下一候选
    pub over_limit: bool,
}

/// WorkBuddy 账号入池同步结构（T2.1）
pub struct WbSyncAccount {
    pub uid: String,
    pub name: String,
    pub token: String,
    pub domain: String,
    pub enterprise_id: String,
    pub global_region: bool,
    /// 账号级独立出站代理（11140 事故批 P0）：None/空 = 直连
    pub proxy_url: Option<String>,
    pub credits: Option<f64>,
    /// 最早积分包到期（Unix 秒，Buddy 不分包类型，issue #28）；None = 无到期约束
    pub credits_expire_at: Option<i64>,
    /// 积分快照采集时间（Unix 秒，issue #91 缓存保鲜）：条目级时间戳
    /// （WB credits_fetch 缓存回写）；None = 无时间信息，reserve 过滤不生效
    pub credits_fetched_at: Option<i64>,
    pub needs_relogin: bool,
    /// 所属 Buddy 分组 id（空 = 未分组）；池分组筛选在装配层按此过滤
    pub group_id: String,
}

/// Qoder 账号入池同步结构（p3-3）：uid 即 Cosy user_id（也是 token store 键）。
///
/// `access_token` 可能是会过期的 24h 作业令牌——池内 jwt 仅作快照展示，
/// 请求时的真凭证由网关 identity 回调按需解析（`ApiSharedState.qoder_identity`，
/// PAT 换令牌 / 刷新链路在闭包内走全防护），与 WB「池内即凭证」的模式不同。
pub struct QoderSyncAccount {
    pub uid: String,
    pub name: String,
    pub access_token: String,
    pub machine_id: String,
    pub needs_relogin: bool,
    /// 余额快照（issue #102 三池对齐）：qoder_credits 任务回写 QoderAccount.credits_balance；
    /// None = 无快照/旧数据，reserve 过滤 fail-open
    pub credits: Option<f64>,
    /// 最早积分包到期（Unix 秒，issue #102）：smart 排序键①「先到期先消耗」与
    /// selectable 到期过滤的数据源；None = 无到期信息
    pub credits_expire_at: Option<i64>,
    /// 余额快照采集时间（Unix 秒）：reserve 过滤新鲜度门槛（issue #91 口径）
    pub credits_fetched_at: Option<i64>,
}

/// CodeArts 账号入池同步结构（阶段2）：uid 即 codearts 账号 id（token store 键）。
/// AK/SK 明文不随本结构入池（池内 jwt 槽位恒空，真凭证由 identity 回调按需解析）。
pub struct CodeartsSyncAccount {
    pub uid: String,
    pub name: String,
    /// 是否入池（有凭证 = true；无凭证账号跳过）
    pub enabled: bool,
    /// 余额快照（无快照/旧数据 = None，reserve 过滤 fail-open）
    pub credits: Option<f64>,
    /// 最早积分包到期（Unix 秒）；None = 无到期信息
    pub credits_expire_at: Option<i64>,
    /// 余额快照采集时间（Unix 秒）
    pub credits_fetched_at: Option<i64>,
}

/// 候选过滤：healthy + 未 tried + 积分未过期 + 非零积分 + 非 hard_credit 冷却
/// `reserve`：账号保留剩余积分阈值（issue #91，≥ 0；0 = 仅过滤零积分）
/// `skip_credit_filters`：跳过积分维度过滤（issue #111 免费模型豁免）——
/// 倍率 0 的模型零消耗，零积分/保留阈值/积分过期过滤对该类请求整体失义；
/// 仅 Qoder 免费模型取号路径传 true，其余调用点一律 false（既有口径）；
/// healthy/冷却/禁用/专一约束等账号级状态过滤不受影响
fn selectable(
    e: &PoolEntry,
    tried: &HashSet<String>,
    now: i64,
    reserve: f64,
    skip_credit_filters: bool,
) -> bool {
    if tried.contains(&e.uid) || !e.healthy(now) {
        return false;
    }
    if !skip_credit_filters {
        // 跳过积分已过期的（expire_time=0 视为无过期时间，不跳过）；但仅当积分
        // 快照新鲜（≤ RESERVE_STALE_SECS）——周期切换（如 CodeArts 官方周期末
        // 23:59:59 过后、次日 23:40 快照同步前）或快照滞后时旧值已成过去，
        // 无新鲜度豁免会让真实有余额的账号被陈旧过期值排除最长约 24h（与
        // reserve 过滤同款 fail-open 口径：陈旧到期值不误杀，保鲜由启动刷新
        // 与 update_credits_snapshot 拨新自愈）
        if let Some(exp) = e.credits_expire_at {
            if exp > 0 && exp < now && e.reserve_filter_active(now) {
                return false;
            }
        }
        // 跳过零通用积分账号（通用积分耗尽，llm_utils_chat 无法使用）；
        // 账号保留剩余积分（issue #91）：剩余 ≤ 阈值同样不调度——但仅当积分
        // 快照新鲜。陈旧快照 fail-open（缓存问题）：陈旧「高积分」照样会调度
        // 秃号，fail-closed 只会额外误杀；保鲜由启动刷新与 update_credits_snapshot 拨新
        // （reserve=0 时等价原零积分过滤）
        if let Some(c) = e.credits {
            if c <= 0.0 || (c <= reserve && e.reserve_filter_active(now)) {
                return false;
            }
            // 预估过滤（2026-11-22 快照盲窗修复）：快照新鲜且有均耗校准时，
            // 预估余额 = 快照余额 − 未记账请求数 × 均耗；预估 ≤ reserve 暂停
            // 调度（真实余额以快照为准，预估值不回写 credits）。均耗未知
            //（cost_per_req=0，无消耗历史）不判定——fail-open 不误杀。
            // 校准后预估值清零，被误暂停的账号自动恢复
            if e.reserve_filter_active(now)
                && e.cost_per_req > 0.0
                && e.reqs_since_snapshot > 0
            {
                let est = c - e.reqs_since_snapshot as f64 * e.cost_per_req;
                if est <= reserve {
                    return false;
                }
            }
        }
    }
    true
}

/// 候选过滤（账号级 + 可选模型级）：
/// 先走 [`selectable`] 的账号级口径，再判该账号在 `model` 上是否处于
/// 429/模型限流冷却。`model = None` 时与 [`selectable`] 完全等价
/// （健康检查、目录抓取、统计等无模型上下文的路径）。
/// 硬约束：模型级冷却只在这里生效，不参与 `pool_health` 的账号级统计；
/// 否则会复演 issue #159 的“整池无可用账号 → 503”。
fn selectable_for_model(
    e: &PoolEntry,
    model: Option<&str>,
    tried: &HashSet<String>,
    now: i64,
    reserve: f64,
    skip_credit_filters: bool,
    cooldowns: Option<&HashMap<String, HashMap<String, ModelCooldown>>>,
) -> bool {
    if !selectable(e, tried, now, reserve, skip_credit_filters) {
        return false;
    }
    let (Some(model), Some(map)) = (model, cooldowns) else {
        return true;
    };
    map.get(&e.uid)
        .and_then(|inner| inner.get(model))
        .map_or(true, |cd| cd.until <= now)
}

/// 账号在途数（F-77，快照查表；无记录 = 0）
fn inflight_of(e: &PoolEntry, inflight: &HashMap<String, u32>) -> u32 {
    inflight.get(&e.uid).copied().unwrap_or(0)
}

/// F-77 busy 过滤（纯函数）：inflight < limit 的账号才参与候选；
/// limit = 0 不限（返回原候选集，未降级）。过滤后为空（全部 busy）时
/// 返回 (原候选集, true)，调用方降级取 inflight 最小者（不过载拒绝）
fn busy_filter<'a>(
    cands: &[&'a PoolEntry],
    inflight: &HashMap<String, u32>,
    limit: u32,
) -> (Vec<&'a PoolEntry>, bool) {
    if limit == 0 {
        return (cands.to_vec(), false);
    }
    let idle: Vec<&PoolEntry> = cands
        .iter()
        .copied()
        .filter(|e| inflight_of(e, inflight) < limit)
        .collect();
    if idle.is_empty() {
        (cands.to_vec(), true)
    } else {
        (idle, false)
    }
}

/// 按策略从候选集中挑选（纯函数，便于单测）；
/// `inflight` 为在途计数快照（F-77 负载因子：Weighted/P2C 偏向空闲账号）
fn pick_by_strategy<'a>(
    cands: &[&'a PoolEntry],
    strategy: PoolStrategy,
    rand_seed: u64,
    now: i64,
    inflight: &HashMap<String, u32>,
) -> Option<&'a PoolEntry> {
    if cands.is_empty() {
        return None;
    }
    match strategy {
        PoolStrategy::Random => Some(cands[(rand_seed as usize) % cands.len()]),
        PoolStrategy::Weighted => pick_weighted(cands, rand_seed, now, inflight),
        PoolStrategy::P2C => pick_p2c(cands, rand_seed, now, inflight),
        PoolStrategy::CreditFirst => cands.iter().copied().max_by(|a, b| {
            a.credits
                .unwrap_or(0.0)
                .partial_cmp(&b.credits.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        PoolStrategy::ExpireFirst => cands.iter().copied().min_by(|a, b| {
            // 有过期时间者优先（现状语义）→ 更早过期优先 → 平手积分多者优先
            let ha = a.credits_expire_at.map_or(false, |t| t > 0);
            let hb = b.credits_expire_at.map_or(false, |t| t > 0);
            hb.cmp(&ha)
                .then_with(|| {
                    a.credits_expire_at
                        .unwrap_or(0)
                        .cmp(&b.credits_expire_at.unwrap_or(0))
                })
                .then_with(|| {
                    b.credits
                        .unwrap_or(0.0)
                        .partial_cmp(&a.credits.unwrap_or(0.0))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        }),
        PoolStrategy::FairRotation => {
            // 防御性回退（PR #187）：FairRotation 需要实例状态（fair/inflight 账本），
            // 正常经 pick_candidates 分流不会走到这里；纯函数兜底退化为三因子
            // 加权随机，保证语义不坍缩为 expire_first 的确定性硬排序
            pick_weighted(cands, rand_seed, now, inflight)
        }
    }
}

/// 三因子加权随机（T2.2）：积分占比×10 + 闲置补偿（每小时+0.5 封顶 5.0，
/// 从未使用按满额）+ 成功率×3 → Top5 短名单内按得分二次加权随机；
/// F-77 负载因子：每个在途请求扣 4 分（空闲账号天然优先）
fn pick_weighted<'a>(
    cands: &[&'a PoolEntry],
    rand_seed: u64,
    now: i64,
    inflight: &HashMap<String, u32>,
) -> Option<&'a PoolEntry> {
    let total_credits: f64 = cands.iter().filter_map(|e| e.credits).sum();
    let mut scored: Vec<(&'a PoolEntry, f64)> = cands
        .iter()
        .map(|e| {
            let load_penalty = inflight_of(e, inflight) as f64 * 4.0;
            (*e, (e.weighted_score(total_credits, now) - load_penalty).max(0.1))
        })
        .collect();
    // 得分降序，取 Top5 短名单
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(5);
    // 短名单内按得分加权随机（最低权重 0.1 防零分账号永不出场）
    let weights: Vec<f64> = scored.iter().map(|(_, s)| s.max(0.1)).collect();
    let sum: f64 = weights.iter().sum();
    let mut point = (rand_seed % 10_000) as f64 / 10_000.0 * sum;
    for (e, w) in scored.iter().zip(weights.iter()) {
        point -= w;
        if point <= 0.0 {
            return Some(e.0);
        }
    }
    scored.last().map(|(e, _)| *e)
}

/// P2C：随机选二取优（T2.2 v1.2，antigravity-tools 实证延迟优于轮询/加权随机）
/// 「优」= 先比在途数（F-77 负载第一比较键，空闲者胜）再比三因子得分；仅一名候选时直接返回
fn pick_p2c<'a>(
    cands: &[&'a PoolEntry],
    rand_seed: u64,
    now: i64,
    inflight: &HashMap<String, u32>,
) -> Option<&'a PoolEntry> {
    if cands.len() == 1 {
        return Some(cands[0]);
    }
    let total_credits: f64 = cands.iter().filter_map(|e| e.credits).sum();
    let a = cands[(rand_seed as usize) % cands.len()];
    let b = cands[((rand_seed >> 32) as usize) % cands.len()];
    if a.uid == b.uid {
        // 撞号：退化为随机一个
        return Some(cands[(rand_seed as usize) % cands.len()]);
    }
    let ia = inflight_of(a, inflight);
    let ib = inflight_of(b, inflight);
    if ia != ib {
        return Some(if ia < ib { a } else { b });
    }
    let sa = a.weighted_score(total_credits, now);
    let sb = b.weighted_score(total_credits, now);
    Some(if sa >= sb { a } else { b })
}

/// unfreeze 有效性钳制（issue #159，note_error_until 配套）：[now+60s, now+7d]。
/// 下限防上游异常文案（如相对秒极小）让冷却形同虚设；上限与
/// parse_quota_reset_at 的 ≤7 天口径一致，防解析异常把账号钉死过久
fn clamp_unfreeze(unfreeze: i64, now: i64) -> i64 {
    unfreeze.clamp(now + 60, now + 7 * 24 * 3600)
}

/// 次日 04:00 的 Unix 秒——注意是「固定北京时（UTC+8）04:00」而非宿主机本地
/// 时区的 04:00（now+8h 平移后再取整，与上游积分重置时区对齐；宿主机处于其他
/// 时区时同样是北京时间 04:00 翻牌）。返回值换算回 UTC 秒。
pub fn next_0400(now: i64) -> i64 {
    let local = now + 8 * 3600;
    let day_start = local - (local % 86400);
    let today_0400 = day_start + 4 * 3600;
    let target = if local < today_0400 { today_0400 } else { today_0400 + 86400 };
    target - 8 * 3600
}

/// 当前 UTC 秒（pub(crate)：commands 侧冷却清理也按同一时钟口径过滤过期行）
pub(crate) fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Unix 秒 → 固定东八区时间展示（与 next_0400 的 local_ts 约定同源），
/// 供冷却日志 until 可读化；解析失败回退原始数值
fn fmt_local_ts(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::FixedOffset::east_opt(8 * 3600)
        .and_then(|tz| tz.timestamp_opt(ts, 0).single())
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

/// 确定性派生 hex 字符串（与原 device_proxy.py 的 _seeded_stream 算法一致，accounts::derive_device 同源）
/// 用于从 uid 生成 machine_id，保证同一账号始终得到同一设备标识
pub(crate) fn seeded_hex(n: usize, seed: &str, salt: &str) -> String {
    let data = format!("{}:{}", salt, seed);
    let mut out = Vec::new();
    let mut i: u32 = 0;
    while out.len() < (n + 1) / 2 {
        let mut hasher = Sha256::new();
        hasher.update(data.as_bytes());
        hasher.update(i.to_be_bytes());
        out.extend_from_slice(&hasher.finalize());
        i += 1;
    }
    out.truncate((n + 1) / 2);
    out.iter().map(|b| format!("{:02x}", b)).collect::<String>()
        .chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(name: &str, uid: &str) -> crate::models::RawAccount {
        crate::models::RawAccount {
            name: name.to_string(),
            user_id: Some(uid.to_string()),
            jwt: String::new(),
            refresh_token: None,
            dc_id: None,
            added_at: None,
            updated_at: None,
            refresh_token_expires_at: None,
            refresh_token_fails: 0,
            refresh_token_invalid: false,
            auth_saved_at: None,
        }
    }

    /// 建池：accounts 为 (uid, credits, expire) 三元组，全部 enabled
    fn build_pool(entries: &[(&str, f64, i64)]) -> ApiPool {
        let pool = ApiPool::new();
        let accounts: Vec<crate::models::RawAccount> = entries
            .iter()
            .map(|(uid, _, _)| acct(uid, uid))
            .collect();
        let enabled: Vec<String> = entries.iter().map(|(uid, _, _)| uid.to_string()).collect();
        let mut credits = HashMap::new();
        let mut expires = HashMap::new();
        for (uid, c, e) in entries {
            credits.insert(uid.to_string(), *c);
            expires.insert(uid.to_string(), *e);
        }
        pool.sync_from_accounts(
            &accounts,
            &enabled,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &credits,
            Some(now_ts()),
            &expires,
            &HashMap::new(),
        );
        pool
    }

    // ==================== hard_credit_stats（issue #156） ====================

    #[test]
    fn hard_credit_stats_counts_and_earliest() {
        // issue #156：hard_credit_stats 统计冷却中账号数与最早恢复时刻。
        // note_error 仅对已存在条目生效——先经 build_pool 注入账号再 note。
        let pool = build_pool(&[("qd-a", 50.0, 0), ("qd-b", 50.0, 0), ("qd-c", 50.0, 0)]);
        let (n0, until0) = pool.hard_credit_stats();
        assert_eq!(n0, 0, "初始无冷却账号");
        assert!(until0.is_none(), "初始无恢复时刻");

        // note_error 仅对已存在条目生效：未注入的 uid 直接被忽略
        pool.note_error("qd-not-exist", ErrKind::HardCredit);
        let (n_none, _) = pool.hard_credit_stats();
        assert_eq!(n_none, 0, "未存在条目的 note_error 不应计入");

        pool.note_error("qd-a", ErrKind::HardCredit);
        let (n1, until1) = pool.hard_credit_stats();
        assert_eq!(n1, 1, "HardCredit 后应计 1 个冷却账号");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let until = until1.expect("应有恢复时刻");
        assert!(until > now, "恢复时刻应在未来（下个 04:00）");

        // 两个账号均冷却时取更早恢复时刻：note_error 生成的 hard_until 同秒内
        // 必然相等（同映射到同一 04:00）。min() 语义用两个受控的绝对未来时刻
        // 验证——不可用 now+3600 之类相对值：03:00–04:00 之间跑测时该值会晚于
        // 04:00 截止，min() 取 04:00 导致断言偶发失败（时刻依赖型测试的坑）。
        pool.note_error("qd-b", ErrKind::HardCredit);
        let later = now_ts() + 7200; // 2 小时后恢复
        let earlier = now_ts() + 3600; // 1 小时后恢复（更早）
        {
            let mut entries = safe_lock(&pool.entries);
            if let Some(e) = entries.get_mut("qd-a") {
                e.hard_until = later;
            }
            if let Some(e) = entries.get_mut("qd-b") {
                e.hard_until = earlier;
            }
        }
        let (n2, until2) = pool.hard_credit_stats();
        assert_eq!(n2, 2, "两个账号冷却后应计 2 个");
        assert_eq!(until2, Some(earlier), "多账号时应取最早恢复时刻（qd-b 的 1 小时后）");

        // 禁用账号不计入：禁用需重新登录，挂「次日 04:00 自动恢复」会误导排障
        {
            let mut entries = safe_lock(&pool.entries);
            if let Some(e) = entries.get_mut("qd-a") {
                e.disabled = true;
            }
        }
        let (n3, until3) = pool.hard_credit_stats();
        assert_eq!(n3, 1, "禁用账号不进入积分耗尽统计");
        assert_eq!(until3, Some(earlier), "剩余最早恢复时刻取未禁用账号");
    }

    // ==================== soft_cooldown_stats（上游限流软冷却） ====================

    /// 软冷却（上游限流）统计：池内账号全部处于软冷却时，调度不能再报
    /// 「无健康账号」503——真实根因是「上游限流中」，应回 429 + 退避秒数。
    #[test]
    fn soft_cooldown_stats_counts_and_earliest() {
        let pool = build_pool(&[("ca-a", 50.0, 0), ("ca-b", 50.0, 0), ("ca-c", 50.0, 0)]);
        let (n0, until0) = pool.soft_cooldown_stats();
        assert_eq!(n0, 0, "初始无软冷却账号");
        assert!(until0.is_none(), "初始无恢复时刻");

        // SoftRate（限流）→ 进入软冷却
        pool.note_error("ca-a", ErrKind::SoftRate);
        let (n1, until1) = pool.soft_cooldown_stats();
        assert_eq!(n1, 1, "SoftRate 后应计 1 个软冷却账号");
        let until = until1.expect("应有恢复时刻");
        assert!(until > now_ts(), "恢复时刻应在未来");

        // 多账号取最早恢复时刻
        {
            let mut entries = safe_lock(&pool.entries);
            if let Some(e) = entries.get_mut("ca-a") {
                e.until = now_ts() + 120;
            }
            if let Some(e) = entries.get_mut("ca-b") {
                e.until = now_ts() + 60;
            }
        }
        let (n2, until2) = pool.soft_cooldown_stats();
        assert_eq!(n2, 2, "两个账号软冷却应计 2 个");
        assert!(until2.is_some_and(|t| t <= now_ts() + 61), "应取最早恢复时刻");

        // 硬冷却（积分耗尽）账号不计入软冷却——两者的恢复语义不同
        pool.note_error("ca-c", ErrKind::HardCredit);
        let (n3, _) = pool.soft_cooldown_stats();
        assert_eq!(n3, 2, "hard_credit 账号不计入软冷却统计");

        // 禁用账号不计入：需重新登录，与限流退避无关
        {
            let mut entries = safe_lock(&pool.entries);
            if let Some(e) = entries.get_mut("ca-b") {
                e.disabled = true;
            }
        }
        let (n4, _) = pool.soft_cooldown_stats();
        assert_eq!(n4, 1, "禁用账号不计入软冷却统计");

        // 连续错误熔断（Server 类 ×3 触发熔断器，reason=consecutive_errors）不计入：
        // 上游故障熔断按限流回 429 会误导客户端退避策略
        pool.note_error("ca-a", ErrKind::Server);
        pool.note_error("ca-a", ErrKind::Server);
        pool.note_error("ca-a", ErrKind::Server);
        let (n5, _) = pool.soft_cooldown_stats();
        assert_eq!(n5, 0, "熔断条目（consecutive_errors）不计入软冷却统计");
    }

    /// 短让位通道（2026-12-01 审查修复）：秒级容量信号（码道并发满 3s 让位）
    /// 不得被 note_error_until 的 clamp_unfreeze 60s 下限静默钳掉——60s 曾让
    /// 多账号池十几秒内被同一条 1041 逐个打冷、换号路失效
    #[test]
    fn note_error_short_bypasses_sixty_second_floor() {
        let pool = build_pool(&[("ca-a", 50.0, 0)]);
        pool.note_error_short("ca-a", ErrKind::SoftRate, 3);
        let until = {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("ca-a").unwrap();
            assert_eq!(e.reason, ErrKind::SoftRate.as_str());
            e.until
        };
        assert!(
            until > now_ts() && until <= now_ts() + 3,
            "3s 让位应原样生效（不得被钳到 60s）：until={until}"
        );
        // 常规通道 60s 下限契约不变（issue #159：防上游异常文案让冷却形同虚设）
        pool.note_error_until("ca-a", ErrKind::SoftRate, Some(now_ts() + 3));
        let until2 = safe_lock(&pool.entries).get("ca-a").unwrap().until;
        assert!(until2 >= now_ts() + 60, "常规通道仍应钳 60s 下限：until={until2}");
    }

    // ==================== F-80：冷却/禁用标记落 app.log ====================
    #[test]
    fn cooldown_event_logged_when_ctx_assembled() {
        let dir = std::env::temp_dir().join(format!("aiwa_f80_on_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.set_log_ctx(&dir, "trae");
        pool.note_error("uid_a", ErrKind::Forbidden);
        let line = std::fs::read_to_string(dir.join("logs").join("app.log")).unwrap();
        assert!(
            line.contains(
                "account cooldown: pool=trae acct=uid_a uid=uid_a kind=Forbidden action=disabled"
            ),
            "实际日志: {line}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cooldown_event_not_logged_without_ctx() {
        let dir = std::env::temp_dir().join(format!("aiwa_f80_off_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        // 未装配 log_ctx（测试/未启动网关）：note_error 不产生日志副作用
        pool.note_error("uid_a", ErrKind::Forbidden);
        assert!(
            !dir.join("logs").join("app.log").exists(),
            "未装配 log_ctx 不应产生日志文件"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// issue #145：付费受限（PaidRestricted）是账号订阅档位与模型的固有不匹配，
    /// note_error 必须完全 no-op——不冷却/不禁用/不推进熔断，防止免费账号调度
    /// 付费模型必败被误冷却缩减可用池；failures 计数照加仅作统计
    #[test]
    fn note_error_paid_restricted_is_noop() {
        let pool = build_pool(&[("uid_a", 100.0, 4_000_001_000)]);
        for _ in 0..3 {
            pool.note_error("uid_a", ErrKind::PaidRestricted);
        }
        {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("uid_a").unwrap();
            assert_eq!(e.failures, 3, "failures 照加仅作统计");
            assert_eq!(e.until, 0, "不短冷却");
            assert_eq!(e.hard_until, 0, "不硬冷却");
            assert!(!e.disabled, "不禁用");
            assert_eq!(e.err_count, 0, "不推进熔断计数（连续报错也不触发）");
            assert!(e.reason.is_empty(), "不留处置标记");
        }
        // 可用性不受影响：账号仍可被调度
        assert!(pool.has_selectable());
    }

    #[test]
    fn strategy_parse_defaults_to_expire_first() {
        assert_eq!(PoolStrategy::parse(""), PoolStrategy::ExpireFirst);
        assert_eq!(PoolStrategy::parse("unknown"), PoolStrategy::ExpireFirst);
        assert_eq!(PoolStrategy::parse("credit_first"), PoolStrategy::CreditFirst);
        assert_eq!(PoolStrategy::parse("random"), PoolStrategy::Random);
        assert_eq!(PoolStrategy::parse("weighted"), PoolStrategy::Weighted);
        assert_eq!(PoolStrategy::parse("p2c"), PoolStrategy::P2C);
        assert_eq!(PoolStrategy::default(), PoolStrategy::ExpireFirst);
    }

    #[test]
    fn has_selectable_in_respects_whitelist() {
        // issue #25 资源池绑定：健康预检的白名单感知行为
        let pool = build_pool(&[
            ("uid_a", 100.0, 4_000_001_000),
            ("uid_b", 100.0, 4_000_001_000),
        ]);
        // 无白名单：与 has_selectable 等价
        assert!(pool.has_selectable());
        assert!(pool.has_selectable_in(None, false));
        // 白名单命中任一健康账号即可
        let ok: HashSet<String> = ["uid_b".to_string()].into_iter().collect();
        assert!(pool.has_selectable_in(Some(&ok), false));
        // 白名单全在池外 → 视为不健康（dispatch 层据此触发 fallback）
        let miss: HashSet<String> = ["uid_x".to_string()].into_iter().collect();
        assert!(!pool.has_selectable_in(Some(&miss), false));
        // 空白名单 = 过滤所有账号：调用方须先过滤空集（与 pick_excluding_constrained 同语义）
        let empty: HashSet<String> = HashSet::new();
        assert!(!pool.has_selectable_in(Some(&empty), false));
        // 过期账号即使命中白名单也不可选（快照新鲜）
        let expired = build_pool(&[("uid_a", 100.0, 1_000)]);
        let ok_a: HashSet<String> = ["uid_a".to_string()].into_iter().collect();
        assert!(!expired.has_selectable_in(Some(&ok_a), false));
    }

    #[test]
    fn selectable_stale_expired_credits_fail_open() {
        // 周期切换窗口（如 CodeArts 官方周期末 23:59:59 过后、次日 23:40 快照同步前）：
        // 旧周期值已过期但快照陈旧（> RESERVE_STALE_SECS 未刷新）→ fail-open 不排除，
        // 真实有余额的账号不被陈旧过期值卡死调度（与 reserve 过滤同款口径）
        let pool = build_pool(&[("uid_stale_exp", 100.0, 1_000)]);
        {
            let mut entries = safe_lock(&pool.entries);
            for e in entries.values_mut() {
                e.credits_fetched_at = Some(now_ts() - RESERVE_STALE_SECS - 60);
            }
        }
        assert!(pool.has_selectable(), "陈旧过期值不应排除真实有余额账号");
        // 快照新鲜时过期仍排除（原有语义不回归）
        let fresh = build_pool(&[("uid_fresh_exp", 100.0, 1_000)]);
        assert!(!fresh.has_selectable(), "新鲜快照的过期值仍应排除");
        // 拨新拿到未来周期后恢复可选（周期切换自愈闭环）
        let future = now_ts() + 30 * 86400;
        pool.update_credits_snapshot(
            &[("uid_stale_exp".to_string(), (100.0, Some(future)))].into_iter().collect(),
        );
        assert!(pool.has_selectable(), "拨新未来周期后恢复可选");
    }

    #[test]
    fn selectable_stats_in_counts_total_and_whitelisted() {
        // issue #29 修复2：NoHealthy 详情需要池健康计数（总数 + 白名单命中数）
        let pool = build_pool(&[
            ("uid_a", 100.0, 4_000_001_000),
            ("uid_b", 100.0, 4_000_001_000),
            ("uid_c", 0.0, 4_000_001_000), // 零积分 → 不可选
        ]);
        // 无白名单：(可选总数, 同值)
        assert_eq!(pool.selectable_stats_in(None, false), (2, 2));
        // 白名单命中 uid_b：总数不变，命中=1
        let ok: HashSet<String> = ["uid_b".to_string()].into_iter().collect();
        assert_eq!(pool.selectable_stats_in(Some(&ok), false), (2, 1));
        // 白名单全在池外：命中=0
        let miss: HashSet<String> = ["uid_x".to_string()].into_iter().collect();
        assert_eq!(pool.selectable_stats_in(Some(&miss), false), (2, 0));
    }

    #[test]
    fn reserve_credits_skips_low_balance_accounts() {
        // issue #91 账号保留剩余积分：剩余 ≤ 阈值的账号不参与取号与健康预检
        let pool = build_pool(&[
            ("uid_low", 30.0, 4_000_001_000),
            ("uid_ok", 100.0, 4_000_001_000),
        ]);
        // 阈值 0（默认）：零积分过滤语义，两账号均可选
        assert_eq!(pool.selectable_stats_in(None, false), (2, 2));
        pool.set_reserve_credits(50.0);
        // 低余额账号被过滤，仅剩 uid_ok；取号跳过 uid_low
        assert_eq!(pool.selectable_stats_in(None, false), (1, 1));
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "uid_ok");
        assert!(pool.pick_by_uid("uid_low", false).is_none());
        // 智能调度数据源同步感知：积分总和不计保留阈值以下账号
        assert_eq!(pool.stats().1, 100.0);
        // 诊断输出 low_credits 原因（NoHealthy 排查）
        let low = pool.diagnose().into_iter().find(|d| d.uid == "uid_low").unwrap();
        assert!(low.reason.starts_with("low_credits"));
        // 阈值归零恢复可选
        pool.set_reserve_credits(0.0);
        assert_eq!(pool.selectable_stats_in(None, false), (2, 2));
    }

    #[test]
    fn reserve_credits_boundary_inclusive() {
        // 语义「低于或等于切换账号」：剩余 == 阈值即过滤
        let pool = build_pool(&[("uid_edge", 50.0, 4_000_001_000)]);
        pool.set_reserve_credits(50.0);
        assert!(!pool.has_selectable());
        // 高于阈值 0.01 即可选
        let pool2 = build_pool(&[("uid_edge", 50.01, 4_000_001_000)]);
        pool2.set_reserve_credits(50.0);
        assert!(pool2.has_selectable());
    }

    // ==================== issue #111：免费模型积分过滤豁免 ====================

    #[test]
    fn free_model_gate_admits_zero_credit() {
        // 零积分账号：标准口径排除；免费模型豁免口径（skip_credit_filters=true）
        // 可选——轮换取号 / 粘性命中两条路径均放行
        let pool = build_pool(&[("uid_zero", 0.0, 4_000_001_000)]);
        assert!(!pool.has_selectable());
        assert!(pool.has_selectable_in(None, true));
        assert!(
            pool.pick_excluding_constrained_ev(&HashSet::new(), None, None, true)
                .is_some()
        );
        assert!(pool.pick_by_uid("uid_zero", true).is_some());
        assert!(pool.pick_by_uid("uid_zero", false).is_none());
    }

    #[test]
    fn free_model_gate_ignores_reserve_threshold() {
        // 账号保留剩余积分（issue #91）对免费模型同样失义：余额 ≤ 阈值仍可选
        let pool = build_pool(&[("uid_low", 5.0, 4_000_001_000)]);
        pool.set_reserve_credits(10.0);
        assert!(!pool.has_selectable());
        assert!(pool.has_selectable_in(None, true));
    }

    #[test]
    fn credit_blocked_stats_in_attribution() {
        // issue #237 归因：healthy 但被积分维度过滤排除的账号单独计数——
        // 与「账号级状态不健康」（冷却/禁用）区分，供 pool_health / NoHealthy
        // 详情区分「查冷却/禁用」与「调低保留阈值或补积分」两种排障方向。
        // build_pool 快照新鲜（credits_fetched_at=now）→ reserve 过滤生效
        let pool = build_pool(&[
            ("uid_low", 10.0, 0),   // ≤ 保留阈值 50（快照新鲜）→ blocked
            ("uid_zero", 0.0, 0),   // 零积分（无条件过滤）→ blocked
            ("uid_ok", 100.0, 0),   // 健康
        ]);
        pool.set_reserve_credits(50.0);
        assert_eq!(pool.credit_blocked_stats_in(None), 2);
        // 白名单感知：blocked 账号在白名单外不计数
        let ok_only: HashSet<String> = ["uid_ok".to_string()].into_iter().collect();
        assert_eq!(pool.credit_blocked_stats_in(Some(&ok_only)), 0);
        // 账号级状态不健康优先：uid_ok 禁用后不计入 blocked（归因 no_healthy_account）
        pool.note_error("uid_ok", ErrKind::Forbidden);
        assert!(!pool.has_selectable_in(None, false));
        assert_eq!(pool.credit_blocked_stats_in(None), 2);
        // 快照陈旧 fail-open：uid_low 恢复可选，不再计入 blocked（仅剩 uid_zero）
        {
            let mut entries = safe_lock(&pool.entries);
            for (uid, e) in entries.iter_mut() {
                if uid == "uid_low" {
                    e.credits_fetched_at = Some(now_ts() - RESERVE_STALE_SECS - 60);
                }
            }
        }
        assert_eq!(pool.credit_blocked_stats_in(None), 1);
    }

    #[test]
    fn free_model_gate_ignores_expired_credits() {
        // 积分已过期属积分维度过滤，豁免口径下放行（过期账号常伴随零余额）
        let pool = build_pool(&[("uid_expired", 50.0, 1_000_000_000)]);
        assert!(!pool.has_selectable());
        assert!(pool.has_selectable_in(None, true));
    }

    #[test]
    fn free_model_gate_keeps_account_state_filters() {
        // 账号级状态过滤不豁免：禁用 / hard_credit 冷却的零积分账号仍排除
        let pool = build_pool(&[("uid_dead", 0.0, 4_000_001_000)]);
        pool.note_error("uid_dead", ErrKind::Forbidden);
        assert!(!pool.has_selectable_in(None, true));
        let pool2 = build_pool(&[("uid_cool", 0.0, 4_000_001_000)]);
        pool2.note_error("uid_cool", ErrKind::HardCredit);
        assert!(!pool2.has_selectable_in(None, true));
    }

    #[test]
    fn reserve_credits_stale_snapshot_fail_open() {
        // issue #91 缓存问题：reserve 过滤仅对新鲜积分快照生效。
        // 陈旧快照 fail-open（不误杀），保鲜靠启动刷新与 update_credits_snapshot 拨新
        let pool = build_pool(&[("uid_low", 30.0, 4_000_001_000)]);
        pool.set_reserve_credits(50.0);
        // 新鲜快照：低余额被过滤
        assert_eq!(pool.selectable_stats_in(None, false), (0, 0));
        assert!(pool.has_stale_credits() == false, "build_pool 拨新后不应判陈旧");

        // 快照陈旧（>24h）：fail-open 恢复可选；stats 口径同步（计入 total）
        let now = now_ts();
        {
            let mut entries = safe_lock(&pool.entries);
            for e in entries.values_mut() {
                e.credits_fetched_at = Some(now - RESERVE_STALE_SECS - 60);
            }
        }
        assert!(pool.has_stale_credits());
        assert_eq!(pool.selectable_stats_in(None, false), (1, 1));
        assert!(pool.has_selectable());
        assert_eq!(pool.stats().1, 30.0);
        // 诊断标注陈旧 fail-open（NoHealthy 排查）
        let low = pool.diagnose().into_iter().find(|d| d.uid == "uid_low").unwrap();
        assert!(
            low.reason.contains("credits_stale"),
            "reason={}",
            low.reason
        );

        // 无时间戳（升级前旧数据）同样 fail-open
        {
            let mut entries = safe_lock(&pool.entries);
            for e in entries.values_mut() {
                e.credits_fetched_at = None;
            }
        }
        assert_eq!(pool.selectable_stats_in(None, false), (1, 1));

        // update_credits_snapshot 拨新时间戳（expire 保持原值）：过滤自动恢复
        pool.update_credits_snapshot(
            &[("uid_low".to_string(), (30.0, Some(4_000_001_000)))]
                .into_iter()
                .collect(),
        );
        assert!(!pool.has_stale_credits());
        assert_eq!(pool.selectable_stats_in(None, false), (0, 0));
    }

    #[test]
    fn has_stale_credits_covers_missing_credits_entry() {
        // reserve 失效修复 2026-11-22：credits=None（从未同步过余额，如新导入
        // 账号）同样计入 stale——selectable 对无余额账号不做积分过滤，保留阈值
        // 对它恒 fail-open，须触发启动刷新补齐快照。此前仅 credits.is_some()
        // 参与判定，新导入账号漏网，被调度消耗空后保留阈值形同虚设
        let pool = ApiPool::new();
        pool.set_reserve_credits(100.0);
        let accounts: Vec<crate::models::RawAccount> = vec![acct("uid_new", "uid_new")];
        let enabled = vec!["uid_new".to_string()];
        // 空 credits/expires 映射 = 快照缺失（credits=None）
        pool.sync_from_accounts(
            &accounts,
            &enabled,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            None,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(pool.has_stale_credits(), "credits=None 账号应触发保鲜刷新");
        // reserve 关闭时短路 false（不触发无谓的全量刷新）
        pool.set_reserve_credits(0.0);
        assert!(!pool.has_stale_credits());
        pool.set_reserve_credits(100.0);
        // 拨新补齐快照后不再判陈旧
        pool.update_credits_snapshot(
            &[("uid_new".to_string(), (500.0, None))].into_iter().collect(),
        );
        assert!(!pool.has_stale_credits(), "拨新后不应判陈旧");
    }

    #[test]
    fn has_stale_credits_excludes_disabled_entries() {
        // reserve 失效修复 2026-11-22：disabled（Forbidden/needs_relogin）账号
        // 排除判定——刷新注定 401，计入会让每次启动都触发注定失败的全池刷新
        //（对齐 has_zero_or_expired_credits 口径）
        let pool = build_pool(&[("uid_stale", 30.0, 4_000_001_000)]);
        pool.set_reserve_credits(100.0);
        let now = now_ts();
        {
            let mut entries = safe_lock(&pool.entries);
            for e in entries.values_mut() {
                e.credits_fetched_at = Some(now - RESERVE_STALE_SECS - 60);
            }
        }
        assert!(pool.has_stale_credits(), "陈旧快照前置条件");
        pool.note_error("uid_stale", ErrKind::Forbidden);
        assert!(
            !pool.has_stale_credits(),
            "disabled 账号不应触发保鲜刷新（刷新注定失败）"
        );
    }

    // ── 预估逼近保留阈值 → 短频率主动余额刷新（2026-11-22 快照盲窗修复）──

    /// 预估过滤：快照余额 200、均耗 10、已服务 15 次 → 预估 50 ≤ reserve 100
    /// 暂停调度（真实快照 200 仍高于 reserve，纯预估口径拦截）；拨新校准后恢复
    #[test]
    fn estimated_credits_reserve_filter_pauses_scheduling() {
        let pool = build_pool(&[("uid_e", 200.0, 0)]);
        pool.set_reserve_credits(100.0);
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_e").unwrap();
            e.cost_per_req = 10.0;
            e.reqs_since_snapshot = 15;
        }
        // 预估 200 - 15*10 = 50 ≤ 100 → 暂停
        assert_eq!(pool.selectable_stats_in(None, false), (0, 0));
        // 未记账（reqs=0）或均耗未知（cost=0）→ fail-open 不拦截
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_e").unwrap();
            e.reqs_since_snapshot = 0;
        }
        assert_eq!(pool.selectable_stats_in(None, false), (1, 1));
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_e").unwrap();
            e.reqs_since_snapshot = 15;
            e.cost_per_req = 0.0;
        }
        assert_eq!(pool.selectable_stats_in(None, false), (1, 1));
        // 拨新：余额差分 200→60（delta=140>0，15 次）校准均耗 ≈ (0+140/15)/2=4.67，
        // 计数归零 → 预估失效；但新余额 60 本身 ≤ reserve=100，被真实 reserve
        // 过滤正确拦截（此处断言的是过滤结果，校准值在下方单独断言）
        pool.update_credits_snapshot(
            &[("uid_e".to_string(), (60.0, None))].into_iter().collect(),
        );
        assert_eq!(pool.selectable_stats_in(None, false), (0, 0), "余额 60 ≤ reserve 100 应被真实过滤");
        {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("uid_e").unwrap();
            // cost_per_req 已被前一步清零 → 首样本直接采纳 140/15 ≈ 9.33
            assert!((e.cost_per_req - 140.0 / 15.0).abs() < 1e-6, "均耗校准 {:?}", e.cost_per_req);
            assert_eq!(e.reqs_since_snapshot, 0);
        }
        // 再拨新到高位（reqs=0 不采样均耗，仅刷新余额）→ 预估与真实过滤同时解除
        pool.update_credits_snapshot(
            &[("uid_e".to_string(), (200.0, None))].into_iter().collect(),
        );
        assert_eq!(pool.selectable_stats_in(None, false), (1, 1), "拨新恢复调度");
    }

    /// 预估逼近触发节流刷新：预估余额 − 均耗 ≤ reserve 时触发钩子（节流窗口内
    /// 只触发一次）；条件不满足（远离阈值/reserve 关闭/均耗未知）不触发
    #[test]
    fn maybe_trigger_credit_refresh_throttles() {
        let pool = build_pool(&[("uid_t", 200.0, 0)]);
        pool.set_reserve_credits(100.0);
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hits2 = hits.clone();
        pool.set_credit_refresh_hook(std::sync::Arc::new(move || {
            hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        // 远离阈值（预估 200）：不触发
        pool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        // 均耗未知：不触发（无从预估）
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_t").unwrap();
            e.cost_per_req = 10.0;
            e.reqs_since_snapshot = 9; // 预估 110，110-10=100 ≤ 100 → 逼近
        }
        pool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "逼近阈值应触发");
        // 节流窗口内（120s）：不重复触发
        pool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // 拨新校准（reqs 归零、余额刷新）后窗口外新触发需重新逼近
        pool.update_credits_snapshot(
            &[("uid_t".to_string(), (195.0, None))].into_iter().collect(),
        );
        pool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "reqs=0 远离阈值不触发");
    }

    /// issue #245 按请求数兜底：均耗未知（cost=0）时自快照起攒满
    /// REFRESH_EVERY_REQS 个请求触发一次刷新；未满不触发；余额已 ≤ reserve
    /// （真实过滤已拦）不触发；冷却中的账号（刷新也不会让它恢复服务）不触发
    #[test]
    fn maybe_trigger_credit_refresh_every_n_reqs() {
        let pool = build_pool(&[("uid_u", 100.0, 0)]);
        pool.set_reserve_credits(30.0);
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hits2 = hits.clone();
        pool.set_credit_refresh_hook(std::sync::Arc::new(move || {
            hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let set_reqs = |n: u32| {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_u").unwrap();
            e.cost_per_req = 0.0;
            e.reqs_since_snapshot = n;
        };
        set_reqs(REFRESH_EVERY_REQS - 1);
        pool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "未满门槛不触发");
        set_reqs(REFRESH_EVERY_REQS);
        pool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "满门槛应触发");

        // 冷却中的账号（刷新也不会让它恢复服务）不触发
        let cool = build_pool(&[("uid_c", 100.0, 0)]);
        cool.set_reserve_credits(30.0);
        let hits4 = hits.clone();
        cool.set_credit_refresh_hook(std::sync::Arc::new(move || {
            hits4.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        {
            let mut entries = safe_lock(&cool.entries);
            let e = entries.get_mut("uid_c").unwrap();
            e.reqs_since_snapshot = REFRESH_EVERY_REQS;
            e.until = now_ts() + 600;
        }
        cool.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "冷却中不触发");

        // 余额已 ≤ reserve：真实过滤已拦，无需刷新
        let low = build_pool(&[("uid_l", 20.0, 0)]);
        low.set_reserve_credits(30.0);
        let hits3 = hits.clone();
        low.set_credit_refresh_hook(std::sync::Arc::new(move || {
            hits3.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        {
            let mut entries = safe_lock(&low.entries);
            entries.get_mut("uid_l").unwrap().reqs_since_snapshot = REFRESH_EVERY_REQS;
        }
        low.maybe_trigger_credit_refresh();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "余额已 ≤ reserve 不触发");
    }

    /// issue #245 热重载全量重建续存预估记账：均耗始终保留；同一快照
    /// （fetched_at 未变）续计数，快照已换新则计数归零
    #[test]
    fn sync_rebuild_keeps_estimate_calibration() {
        let accounts = vec![acct("uid_k", "uid_k")];
        let enabled = vec!["uid_k".to_string()];
        let credits: HashMap<String, f64> = [("uid_k".to_string(), 100.0)].into_iter().collect();
        let rebuild = |pool: &ApiPool, fetched_at: i64| {
            pool.sync_from_accounts(
                &accounts,
                &enabled,
                &[],
                &HashMap::new(),
                &HashMap::new(),
                &credits,
                Some(fetched_at),
                &HashMap::new(),
                &HashMap::new(),
            )
        };
        let pool = ApiPool::new();
        let t0 = now_ts() - 60;
        rebuild(&pool, t0);
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_k").unwrap();
            e.cost_per_req = 2.5;
            e.reqs_since_snapshot = 7;
        }
        rebuild(&pool, t0);
        {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("uid_k").unwrap();
            assert_eq!(e.cost_per_req, 2.5);
            assert_eq!(e.reqs_since_snapshot, 7, "同一快照续计数");
        }
        rebuild(&pool, t0 + 30);
        let entries = safe_lock(&pool.entries);
        let e = entries.get("uid_k").unwrap();
        assert_eq!(e.cost_per_req, 2.5);
        assert_eq!(e.reqs_since_snapshot, 0, "快照换新计数归零");
    }

    /// 服务记账：pick_excluding_constrained 成功 → reqs_since_snapshot +1；
    /// sticky0 探测路径（pick_by_uid）不计——防探测/服务双计数
    #[test]
    fn served_request_accounting_single_count() {
        let pool = build_pool(&[("uid_s", 200.0, 0)]);
        let before = {
            let entries = safe_lock(&pool.entries);
            entries.get("uid_s").unwrap().reqs_since_snapshot
        };
        // sticky0 探测：不计
        assert!(pool.pick_by_uid("uid_s", false).is_some());
        let after_probe = {
            let entries = safe_lock(&pool.entries);
            entries.get("uid_s").unwrap().reqs_since_snapshot
        };
        assert_eq!(after_probe, before, "pick_by_uid 探测路径不记账");
        // 调度取号（真实服务）：+1
        assert!(pool.pick_excluding_constrained(&HashSet::new(), None, None).is_some());
        let after_served = {
            let entries = safe_lock(&pool.entries);
            entries.get("uid_s").unwrap().reqs_since_snapshot
        };
        assert_eq!(after_served, after_probe + 1, "服务一次计一次");
    }

    /// issue #109 运行期保鲜（Trae 池）：网关启动后新登录/新刷新的账号池内
    /// expire=None，被 expire_first「有过期时间者优先」恒压——调度持续命中带旧
    /// 到期信息的老账号（新会话同样命中）；三键拨新带上下拉新 expire 后选号纠正
    #[test]
    fn credits_snapshot_push_fixes_expire_first_ordering() {
        // uid_a 无到期信息（expire=0 等价 None），uid_b 有到期信息 → 恒选 uid_b
        let pool = build_pool(&[("uid_a", 100.0, 0), ("uid_b", 50.0, 4_000_000_000)]);
        let picked = pool
            .pick_excluding_constrained(&HashSet::new(), None, None)
            .unwrap();
        assert_eq!(picked.uid, "uid_b");
        // 运行期三键拨新：uid_a 带上最早到期时间（早于 uid_b）→ 选号纠正为 uid_a；
        // 未提及的 uid_b 保持原值
        let mut m = HashMap::new();
        m.insert("uid_a".to_string(), (100.0, Some(3_900_000_000)));
        pool.update_credits_snapshot(&m);
        let picked = pool
            .pick_excluding_constrained(&HashSet::new(), None, None)
            .unwrap();
        assert_eq!(picked.uid, "uid_a");
    }

    /// issue #109 充值/续期场景：池内旧 expire 已过期被 selectable 整体排除，
    /// 三键拨新带回新到期时间后恢复可选
    #[test]
    fn credits_snapshot_push_revives_recharged_account() {
        // uid_a 旧到期时间已过 → 不可选
        let pool = build_pool(&[("uid_a", 100.0, 1), ("uid_b", 50.0, 4_000_000_000)]);
        let uid_a: HashSet<String> = ["uid_a".to_string()].into_iter().collect();
        assert!(!pool.has_selectable_in(Some(&uid_a), false));
        assert!(pool.pick_by_uid("uid_a", false).is_none());
        // 运行期拨新（续期后新到期）→ 恢复可选且可被粘性取号
        let mut m = HashMap::new();
        m.insert("uid_a".to_string(), (100.0, Some(4_000_000_000)));
        pool.update_credits_snapshot(&m);
        assert!(pool.has_selectable_in(Some(&uid_a), false));
        assert!(pool.pick_by_uid("uid_a", false).is_some());
    }

    #[test]
    fn resolve_wb_defaults_to_fair_rotation() {
        // Buddy（WorkBuddy）池 wb_strategy 空 = 加权公平轮转（WB 专属默认，
        // 2026-11 修复；改前「跟随 Trae 池」会继承 expire_first 硬排序缺陷）
        assert_eq!(
            PoolStrategy::resolve_wb("weighted", ""),
            PoolStrategy::FairRotation
        );
        assert_eq!(PoolStrategy::resolve_wb("", ""), PoolStrategy::FairRotation);
        // 显式配置仍然优先
        assert_eq!(
            PoolStrategy::resolve_wb("expire_first", "p2c"),
            PoolStrategy::P2C
        );
        // 显式选择公平轮转（两种别名）
        assert_eq!(
            PoolStrategy::resolve_wb("", "fair_rotation"),
            PoolStrategy::FairRotation
        );
        assert_eq!(PoolStrategy::resolve_wb("", "fair"), PoolStrategy::FairRotation);
    }

    #[test]
    fn other_pools_still_follow_trae_strategy() {
        // 隔离性：Qoder / buddy-ai 池空配置仍跟随 Trae 池（只有 WB 池改默认）
        assert_eq!(
            PoolStrategy::resolve_qoder("weighted", ""),
            PoolStrategy::Weighted
        );
        assert_eq!(
            PoolStrategy::resolve_buddy_ai("p2c", ""),
            PoolStrategy::P2C
        );
        // Trae 池空 → 默认 expire_first（行为不变）
        assert_eq!(
            PoolStrategy::resolve_qoder("", ""),
            PoolStrategy::ExpireFirst
        );
        assert_eq!(
            PoolStrategy::resolve_buddy_ai("", ""),
            PoolStrategy::ExpireFirst
        );
        // 显式配置优先（行为不变）
        assert_eq!(
            PoolStrategy::resolve_qoder("expire_first", "random"),
            PoolStrategy::Random
        );
    }

    #[test]
    fn fair_rotation_is_parseable_and_round_trips() {
        // 新策略字符串解析 + as_str 往返一致（配置持久化依赖往返稳定）
        assert_eq!(PoolStrategy::parse("fair_rotation"), PoolStrategy::FairRotation);
        assert_eq!(PoolStrategy::parse("fair"), PoolStrategy::FairRotation);
        assert_eq!(
            PoolStrategy::FairRotation.as_str(),
            "fair_rotation"
        );
    }

    #[test]
    fn resolve_wb_prefers_explicit_wb() {
        // Buddy 池显式配置优先于 Trae 池（含 Trae 为空串时仍生效）
        assert_eq!(PoolStrategy::resolve_wb("expire_first", "p2c"), PoolStrategy::P2C);
        assert_eq!(PoolStrategy::resolve_wb("", "weighted"), PoolStrategy::Weighted);
        // 显式未知值回退默认（与 parse 语义一致）
        assert_eq!(PoolStrategy::resolve_wb("weighted", "unknown"), PoolStrategy::ExpireFirst);
    }

    #[test]
    fn expire_first_prefers_soonest_expiry() {
        // 两个都有过期时间（均在未来）：更早过期者胜
        let pool = build_pool(&[
            ("uid_a", 100.0, 4_000_001_000),
            ("uid_b", 100.0, 3_900_000_000),
        ]);
        pool.set_strategy(PoolStrategy::ExpireFirst);
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "uid_b");
        // 排除后取另一个
        let mut tried = HashSet::new();
        tried.insert("uid_b".to_string());
        let picked = pool.pick_excluding_constrained(&tried, None, None).unwrap();
        assert_eq!(picked.uid, "uid_a");
    }

    #[test]
    fn expire_first_prefers_has_expiry_and_more_credits_on_tie() {
        // 有过期时间者优先于无过期时间
        let pool = build_pool(&[("uid_a", 999.0, 0), ("uid_b", 10.0, 4_000_000_000)]);
        pool.set_strategy(PoolStrategy::ExpireFirst);
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_b");
        // 过期时间相同：积分多者胜
        let pool = build_pool(&[
            ("uid_a", 50.0, 4_000_000_000),
            ("uid_b", 200.0, 4_000_000_000),
        ]);
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_b");
    }

    #[test]
    fn credit_first_prefers_more_credits() {
        let pool = build_pool(&[
            ("uid_a", 50.0, 3_900_000_000),
            ("uid_b", 300.0, 4_000_000_000),
        ]);
        pool.set_strategy(PoolStrategy::CreditFirst);
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "uid_b");
    }

    #[test]
    fn random_strategy_only_picks_candidates() {
        let pool = build_pool(&[
            ("uid_a", 50.0, 3_900_000_000),
            ("uid_b", 300.0, 4_000_000_000),
        ]);
        pool.set_strategy(PoolStrategy::Random);
        // 连续取号（排除已选）能遍历完所有候选后枯竭
        let mut tried = HashSet::new();
        for _ in 0..2 {
            let p = pool.pick_excluding_constrained(&tried, None, None).unwrap();
            tried.insert(p.uid);
        }
        assert!(pool.pick_excluding_constrained(&tried, None, None).is_none());
    }

    #[test]
    fn zero_credit_and_expired_are_skipped() {
        // 零积分账号不参与取号
        let pool = build_pool(&[("uid_a", 0.0, 0), ("uid_b", 10.0, 0)]);
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_b");
        // 积分已过期账号不参与取号（now 之后才会过期的不受影响）
        let pool = build_pool(&[("uid_a", 10.0, 1), ("uid_b", 10.0, 0)]);
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_b");
    }

    #[test]
    fn group_filter_excludes_unselected_groups() {
        let pool = ApiPool::new();
        let accounts = vec![acct("A", "uid_a"), acct("B", "uid_b"), acct("C", "uid_c")];
        let enabled: Vec<String> = vec!["uid_a".into(), "uid_b".into(), "uid_c".into()];
        let mut membership = HashMap::new();
        membership.insert("uid_a".to_string(), "g1".to_string());
        membership.insert("uid_b".to_string(), "g2".to_string());
        // uid_c 未分组
        pool.sync_from_accounts(
            &accounts,
            &enabled,
            &["g2".to_string()],
            &membership,
            &HashMap::new(),
            &HashMap::new(),
            None,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(pool.count(), 1);
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "uid_b");
    }

    #[test]
    fn empty_group_filter_keeps_all() {
        let pool = ApiPool::new();
        let accounts = vec![acct("A", "uid_a"), acct("B", "uid_b")];
        let enabled: Vec<String> = vec!["uid_a".into(), "uid_b".into()];
        let mut membership = HashMap::new();
        membership.insert("uid_a".to_string(), "g1".to_string());
        pool.sync_from_accounts(
            &accounts,
            &enabled,
            &[], // 空 = 不限分组（旧配置默认行为）
            &membership,
            &HashMap::new(),
            &HashMap::new(),
            None,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(pool.count(), 2);
    }

    // ==================== F-78 批次 3 refresh_token 失效联动 ====================

    #[test]
    fn refresh_invalid_disables_on_sync() {
        // refresh_token_invalid=true 的账号同步即禁用，不参与取号
        let pool = ApiPool::new();
        let mut a_invalid = acct("A", "uid_a");
        a_invalid.refresh_token_invalid = true;
        let accounts = vec![a_invalid, acct("B", "uid_b")];
        let enabled: Vec<String> = vec!["uid_a".into(), "uid_b".into()];
        let mut credits = HashMap::new();
        credits.insert("uid_a".to_string(), 100.0);
        credits.insert("uid_b".to_string(), 10.0);
        pool.sync_from_accounts(
            &accounts,
            &enabled,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &credits,
            Some(now_ts()),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(pool.count(), 2);
        let st: Vec<_> = pool.status_list();
        let sa = st.iter().find(|s| s.uid == "uid_a").unwrap();
        assert!(sa.disabled && sa.refresh_invalid);
        assert_eq!(sa.state, "Forbidden");
        // 取号只落到 uid_b
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_b");
        // diagnose 给出 refresh_token_invalid 原因
        let d = pool.diagnose().into_iter().find(|x| x.uid == "uid_a").unwrap();
        assert_eq!(d.reason, "disabled(refresh_token_invalid)");
    }

    #[test]
    fn refresh_invalid_runtime_note_and_recover() {
        // 运行时联动：note_refresh_invalid 禁用 → 恢复路径 = 凭据变更联动热重载
        // reload_pools_if_running → sync_from_accounts 全量重建（commands/api_server.rs），
        // 原单点回填 note_refresh_success 已被其取代并移除
        let pool = build_pool(&[("uid_a", 100.0, 0)]);
        pool.note_refresh_invalid("uid_a");
        let st = &pool.status_list()[0];
        assert!(st.disabled && st.refresh_invalid);
        assert!(pool.pick_excluding_constrained(&HashSet::new(), None, None).is_none());
    }

    // ==================== T2.2 新增 ====================

    #[test]
    fn weighted_prefers_more_credits_and_idle() {
        // 同成功率基线（无历史 0.5）+ 无闲置差（last_used=0 满额）→ 积分多者得分高
        let pool = build_pool(&[
            ("uid_a", 10.0, 0),
            ("uid_b", 900.0, 0),
        ]);
        pool.set_strategy(PoolStrategy::Weighted);
        // Top5 短名单只有两名，uid_b 得分显著更高；多次取样必然覆盖 uid_b
        let mut seen_b = false;
        for i in 0..32u64 {
            let _ = i;
            if pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid == "uid_b" {
                seen_b = true;
                break;
            }
        }
        assert!(seen_b, "weighted 策略应能取到高分账号 uid_b");
        // 闲置补偿：uid_a 刚被用过、uid_b 闲置 3h → uid_b 得分更高
        // 直接对 pick_weighted 纯函数做断言（不依赖随机落点）
        let e_a = crate::api_server::pool::PoolEntry {
            uid: "a".into(), name: String::new(), jwt: String::new(),
            credits: Some(100.0), credits_expire_at: None,
            credits_fetched_at: Some(now_ts()), reqs_since_snapshot: 0,
            cost_per_req: 0.0, disabled: false, sync_disabled: false,
            err_count: 0, until: 0, reason: String::new(),
            device_id: String::new(), machine_id: String::new(),
            hard_until: 0, last_used: 1000, successes: 0, failures: 0, cb_trips: 0,
            domain: String::new(), enterprise_id: String::new(), global_region: false,
            refresh_invalid: false, proxy_url: None,
        };
        let e_b = crate::api_server::pool::PoolEntry {
            last_used: 1000 - 3 * 3600, // 闲置 3 小时
            ..crate::api_server::pool::PoolEntry {
                uid: "b".into(), name: String::new(), jwt: String::new(),
                credits: Some(100.0), credits_expire_at: None,
                credits_fetched_at: Some(now_ts()), reqs_since_snapshot: 0,
                cost_per_req: 0.0, disabled: false, sync_disabled: false,
                err_count: 0, until: 0, reason: String::new(),
                device_id: String::new(), machine_id: String::new(),
                hard_until: 0, last_used: 0, successes: 0, failures: 0, cb_trips: 0,
                domain: String::new(), enterprise_id: String::new(), global_region: false,
                refresh_invalid: false, proxy_url: None,
            }
        };
        let now = 1000 + 60;
        let sa = e_a.weighted_score(200.0, now);
        let sb = e_b.weighted_score(200.0, now);
        assert!(sb > sa, "闲置 3h 的账号得分应高于刚用过的账号（{} vs {}）", sb, sa);
    }

    #[test]
    fn p2c_picks_better_of_two() {
        // 纯函数语义：随机选二取优（得分高者胜）；两候选相同时退化为随机
        let e_a = test_entry("a", 10.0, 1000);
        let e_b = test_entry("b", 900.0, 1000);
        let cands = vec![&e_a, &e_b];
        let now = 2000;
        // 两候选不同时（奇数种子 → 索引 (1,0)），恒选得分更高的 b
        for seed in (1..200u64).step_by(2) {
            assert_eq!(pick_p2c(&cands, seed, now, &HashMap::new()).unwrap().uid, "b");
        }
        // 撞号（两索引相同）→ 不 panic，返回任一候选
        for seed in (0..200u64).step_by(2) {
            let picked = pick_p2c(&cands, seed, now, &HashMap::new()).unwrap();
            assert!(picked.uid == "a" || picked.uid == "b");
        }
        // 单候选：直接返回
        let single = vec![&e_b];
        assert_eq!(pick_p2c(&single, 7, now, &HashMap::new()).unwrap().uid, "b");
    }

    /// 测试用 PoolEntry 快速构造
    fn test_entry(uid: &str, credits: f64, last_used: i64) -> PoolEntry {
        PoolEntry {
            uid: uid.to_string(),
            name: String::new(),
            jwt: String::new(),
            credits: Some(credits),
            credits_expire_at: None,
            credits_fetched_at: Some(now_ts()),
            reqs_since_snapshot: 0,
            cost_per_req: 0.0,
            disabled: false,
            sync_disabled: false,
            err_count: 0,
            until: 0,
            reason: String::new(),
            device_id: String::new(),
            machine_id: String::new(),
            hard_until: 0,
            last_used,
            successes: 0,
            failures: 0,
            cb_trips: 0,
            domain: String::new(),
            enterprise_id: String::new(),
            global_region: false,
            refresh_invalid: false,
            proxy_url: None,
        }
    }

    #[test]
    fn hard_credit_cools_until_next_0400() {
        let pool = build_pool(&[("uid_a", 0.0, 0), ("uid_b", 5.0, 0)]);
        // 强制注入：模拟积分耗尽（hard_credit 由上游错误触发，不走 selectable 的零积分捷径）
        pool.note_error("uid_b", ErrKind::HardCredit);
        // uid_b 进入 QuotaProtection
        assert_eq!(pool.status_list()[1].state, "QuotaProtection");
        // diagnose 给出 hard_credit 原因
        let d = pool.diagnose().into_iter().find(|x| x.uid == "uid_b").unwrap();
        assert!(d.reason.starts_with("hard_credit"));
        // 恢复探测：把 hard_until 手动置为过去 → 重新可选
        {
            let mut entries = safe_lock(&pool.entries);
            if let Some(e) = entries.get_mut("uid_b") {
                e.hard_until = now_ts() - 1;
            }
        }
        assert_eq!(pool.status_list()[1].state, "Available");
    }

    #[test]
    fn forbidden_disables_account() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.note_error("uid_b", ErrKind::Forbidden);
        assert_eq!(pool.status_list()[1].state, "Forbidden");
        assert!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid != "uid_b");
    }

    /// issue #278 P0-1 回归：运行期禁用（网关 note_error SessionDead/Forbidden，
    /// 纯内存置 disabled）**不得**改变 config_fingerprint——巡检以指纹判定配置
    /// 漂移，若运行期禁用参与编码，单账号池 401→禁用→指纹失配→60s 内热重载
    /// 整池重建清空禁用态→立即恢复派单→再 401 的循环（用户实测 23s 一轮）。
    /// sync_disabled（DB 同步侧禁用）仍参与编码，needs_relogin 装配口径不变
    #[test]
    fn runtime_disable_does_not_change_fingerprint() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        let before = pool.config_fingerprint();

        // 运行期禁用（网关路径）：disabled 置位、sync_disabled 保持 false
        pool.note_error("uid_a", ErrKind::SessionDead);
        {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("uid_a").unwrap();
            assert!(e.disabled, "note_error 后应禁用");
            assert!(!e.sync_disabled, "运行期禁用不改变同步侧标记");
        }
        assert_eq!(
            pool.config_fingerprint(),
            before,
            "运行期禁用不得改变指纹（否则巡检触发热重载清空禁用态）"
        );

        // Forbidden 同理
        let pool2 = build_pool(&[("uid_a", 10.0, 0)]);
        let before2 = pool2.config_fingerprint();
        pool2.note_error("uid_a", ErrKind::Forbidden);
        assert_eq!(pool2.config_fingerprint(), before2);

        // DB 同步侧禁用（needs_relogin 装配）仍参与指纹：模拟 sync_disabled 置位
        let pool3 = build_pool(&[("uid_a", 10.0, 0)]);
        let before3 = pool3.config_fingerprint();
        {
            let mut entries = safe_lock(&pool3.entries);
            let e = entries.get_mut("uid_a").unwrap();
            e.sync_disabled = true;
        }
        assert_ne!(
            pool3.config_fingerprint(),
            before3,
            "同步侧禁用必须参与指纹（与 DB 侧 needs_relogin 口径对齐）"
        );
    }

    /// 审查修复（发现 1）：「重新启用」复位运行期禁用时必须一并清除
    /// refresh_invalid 残留——diagnose 以 refresh_invalid 为最高优先级且不检查
    /// disabled，遗漏会让复位后输出 disabled=false + reason=disabled(refresh_token_invalid)
    /// 的矛盾组合，503 session_dead 计数与徽标随之误报。同步侧禁用门卫下
    /// refresh_invalid 与 sync_disabled 互斥，复位无越权风险；hard_until
    /// （hard_credit 冷却）不在清除范围（次日 04:00 自动恢复的 F-29 语义）
    #[test]
    fn reenable_clears_refresh_invalid_but_keeps_hard_credit() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_a").unwrap();
            e.refresh_invalid = true;
            e.disabled = true;
            e.reason = "refresh_token_invalid".into();
            e.hard_until = now_ts() + 3600;
        }
        assert!(pool.clear_runtime_disabled("uid_a"));
        let d = pool
            .diagnose()
            .into_iter()
            .find(|d| d.uid == "uid_a")
            .unwrap();
        assert!(!d.disabled, "复位后不应保持禁用");
        assert!(
            !d.reason.starts_with("disabled(refresh_token_invalid)"),
            "refresh_invalid 残留会让诊断输出矛盾组合（disabled=false 但 reason 报禁用）: {}",
            d.reason
        );
        {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("uid_a").unwrap();
            assert!(!e.refresh_invalid, "refresh_invalid 应随复位清除");
            assert!(e.hard_until > 0, "hard_credit 冷却不得被「重新启用」清除");
        }
        // 同步侧禁用不受影响：refresh_invalid 即使残留也不应被复位路径触碰
        let pool2 = build_pool(&[("uid_a", 10.0, 0)]);
        {
            let mut entries = safe_lock(&pool2.entries);
            let e = entries.get_mut("uid_a").unwrap();
            e.sync_disabled = true;
            e.refresh_invalid = true;
        }
        assert!(!pool2.clear_runtime_disabled("uid_a"));
        assert!(
            safe_lock(&pool2.entries)
                .get("uid_a")
                .unwrap()
                .refresh_invalid,
            "同步侧禁用条目的 refresh_invalid 不在复位范围"
        );
    }

    /// buddy-ai 11140 事故回归：diagnose 禁用原因按真实 kind 显示——Forbidden
    /// （上游风控限制，重登无效）不得再被硬编码误标为 SessionDead（登录失效），
    /// 否则排障方向被带偏到重新登录；reason 为空的旧快照回退原口径
    #[test]
    fn diagnose_disabled_reason_reflects_kind() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0), ("uid_c", 10.0, 0)]);
        pool.note_error("uid_a", ErrKind::Forbidden);
        pool.note_error("uid_b", ErrKind::SessionDead);
        let reason_of = |uid: &str| {
            pool.diagnose()
                .into_iter()
                .find(|d| d.uid == uid)
                .unwrap()
                .reason
        };
        assert_eq!(reason_of("uid_a"), "disabled(Forbidden)");
        assert_eq!(reason_of("uid_b"), "disabled(SessionDead)");
        // 快照恢复路径的自由文案 reason（CooldownEntry.reason 与 error_type 独立，
        // 签到侧可写任意串）与非空但不规范的值 → 回退 SessionDead 原口径
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_c").unwrap();
            e.disabled = true;
            e.reason.clear();
        }
        assert_eq!(reason_of("uid_c"), "disabled(SessionDead)");
        {
            let mut entries = safe_lock(&pool.entries);
            entries.get_mut("uid_c").unwrap().reason = "签到接口异常".to_string();
        }
        assert_eq!(reason_of("uid_c"), "disabled(SessionDead)");
    }

    /// 审查修复：clear_cooldowns 不得抹掉禁用条目的归因 reason——该字段是
    /// diagnose 与 503 upstream_restricted 注记的数据源，清掉后 Forbidden
    /// 禁用会退回 SessionDead 误标（buddy-ai 11140 误导场景复发）
    #[test]
    fn clear_cooldowns_preserves_disabled_reason() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.note_error("uid_a", ErrKind::Forbidden);
        pool.note_error("uid_b", ErrKind::Server);
        pool.clear_cooldowns();
        let reason_of = |uid: &str| {
            pool.diagnose()
                .into_iter()
                .find(|d| d.uid == uid)
                .unwrap()
                .reason
        };
        assert_eq!(reason_of("uid_a"), "disabled(Forbidden)");
        // 非禁用条目 reason 照常清空（不留处置残留）
        {
            let entries = safe_lock(&pool.entries);
            assert!(entries.get("uid_b").unwrap().reason.is_empty());
        }
    }

    #[test]
    fn server_circuit_breaker_backs_off_exponentially() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        // 三次连续 Server 错误触发第一次熔断（30m）
        for _ in 0..3 {
            pool.note_error("uid_a", ErrKind::Server);
        }
        let s1 = pool.status_list()[0].cooldown_until.unwrap() - now_ts();
        assert!((1799..=1801).contains(&s1), "首次熔断应约 30m，实际 {}s", s1);
        // 手动解除后再触发第二次 → 指数递增到 1h
        pool.clear_cooldowns();
        // clear_cooldowns 重置 until 但 cb_trips 保留（指数递增的记忆）
        {
            let mut entries = safe_lock(&pool.entries);
            entries.get_mut("uid_a").unwrap().cb_trips = 1;
        }
        for _ in 0..3 {
            pool.note_error("uid_a", ErrKind::Server);
        }
        let s2 = pool.status_list()[0].cooldown_until.unwrap() - now_ts();
        assert!((3599..=3601).contains(&s2), "第二次熔断应约 1h，实际 {}s", s2);
        // 成功重置熔断
        pool.clear_cooldowns();
        pool.note_success("uid_a");
        {
            let entries = safe_lock(&pool.entries);
            assert_eq!(entries.get("uid_a").unwrap().cb_trips, 0);
        }
    }

    #[test]
    fn retry_after_soft_rate_sets_until() {
        // issue #178：429 带上游 Retry-After（秒）→ 解冻时刻 = now+Retry-After
        //（统一钳制口径内原样生效）；非 SoftRate 不受影响维持各分类默认时长
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.note_error_retry_after("uid_a", ErrKind::SoftRate, Some(120));
        let s = &pool.status_list()[0];
        assert!(s.cooling);
        let delta = s.cooldown_until.unwrap() - now_ts();
        assert!((119..=121).contains(&delta), "Retry-After=120 应解冻于 ~120s，实际 {}s", delta);
        // 极短退避被下限钳制到 60s（防解冻后立刻重试）
        pool.clear_cooldowns();
        pool.note_error_retry_after("uid_a", ErrKind::SoftRate, Some(0));
        let clamped = pool.status_list()[0].cooldown_until.unwrap() - now_ts();
        assert!((59..=61).contains(&clamped), "0s 退避应钳制到 ~60s，实际 {}s", clamped);
        // 非 SoftRate 忽略 retry_after：用 PlanLimit 验证（单次失败即冷却，
        // 取「12h」与「次日 04:00」的较早者——额度按自然日重置，不必空等满 12h；
        // Server 单次不冷却——熔断需连续 3 次，cooldown_until 为 None 断言不了）
        pool.clear_cooldowns();
        let cap_before = next_0400(now_ts()) - now_ts();
        pool.note_error_retry_after("uid_a", ErrKind::PlanLimit, Some(5));
        let plan_secs = pool.status_list()[0].cooldown_until.unwrap() - now_ts();
        let cap_after = next_0400(now_ts()) - now_ts();
        // 命中值应等于 min(12h, 次日04:00)；04:00 边界前后 cap 会在调用间翻转，
        // 故对前后两次 cap 都算一遍容差，避免时刻依赖型偶发失败
        let target = (12 * 3600)
            .min(cap_before)
            .min(cap_after);
        assert!(
            (plan_secs - target).abs() <= 70,
            "PlanLimit 应取 min(12h, 次日04:00)={}s 且不采用 5s Retry-After，实际 {}s",
            target,
            plan_secs
        );
        assert!(
            plan_secs <= 12 * 3600 + 5,
            "PlanLimit 冷却不得超原 12h 口径，实际 {}s",
            plan_secs
        );
    }

    /// PlanLimit 冷却永不长于原 12h 口径，且额度自然日重置后即可恢复
    /// （历史事故：22:39 命中后锁到次日 10:39，额度凌晨已恢复，白锁约 6.5h）
    #[test]
    fn plan_limit_cooldown_capped_at_next_reset() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.note_error("uid_a", ErrKind::PlanLimit);
        let secs = pool.status_list()[0].cooldown_until.unwrap() - now_ts();
        // 上限：原 12h 口径（不得因新规则变长）
        assert!(secs <= 12 * 3600 + 5, "PlanLimit 冷却不得超 12h，实际 {}s", secs);
        // 上限：不跨过次日 04:00 重置点（+70s 容忍 04:00 边界翻转与执行耗时）
        let cap = next_0400(now_ts()) - now_ts();
        assert!(
            secs <= cap + 70,
            "PlanLimit 冷却不得跨过次日重置点（cap={}s），实际 {}s",
            cap,
            secs
        );
        assert_eq!(
            pool.status_list()[0].cooldown_reason.as_deref(),
            Some("PlanLimit")
        );
    }

    /// 一个账号 PlanLimit 冷却不影响其余账号（独立冷却，非整池连坐）
    #[test]
    fn plan_limit_on_one_account_leaves_others_schedulable() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.note_error("uid_a", ErrKind::PlanLimit);
        let statuses = pool.status_list();
        let a = statuses.iter().find(|s| s.uid == "uid_a").unwrap();
        let b = statuses.iter().find(|s| s.uid == "uid_b").unwrap();
        assert!(a.cooling, "命中账号应冷却");
        assert!(!b.cooling, "另一账号不得被连带冷却");
        assert!(pool.has_selectable(), "仍有健康账号时必须可调度");
    }

    #[test]
    fn status_list_expires_stale_fields() {
        // 契约清理：冷却过期后 reason/cooldown_until/hard_until 不再外泄 Some
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        {
            let mut entries = safe_lock(&pool.entries);
            let e = entries.get_mut("uid_a").unwrap();
            e.until = now_ts() - 1; // 已过期的软冷却
            e.reason = "soft_rate".to_string();
            e.hard_until = now_ts() - 1; // 已过期的硬冷却
        }
        let s = &pool.status_list()[0];
        assert!(!s.cooling);
        assert!(!s.hard_credit);
        assert!(s.cooldown_until.is_none(), "过期 cooldown_until 不应外泄");
        assert!(s.cooldown_reason.is_none(), "过期 reason 不应外泄");
        assert!(s.hard_until.is_none(), "过期 hard_until 不应外泄");
    }

    #[test]
    fn next_0400_is_between_1s_and_24h_away() {
        let now = now_ts();
        for offset in [0i64, 3600, 61_200, 86_399] {
            let t = next_0400(now + offset);
            let delta = t - (now + offset);
            assert!(delta > 0, "必须在未来");
            assert!(delta <= 24 * 3600);
            // 目标时刻的本地时钟（东八区）恰好落在 04:00
            let local = t + 8 * 3600;
            assert_eq!(local % 86400, 4 * 3600);
        }
    }

    // ==================== P2 修复10：cb_trips 不被非 Server 错误重置 ====================

    #[test]
    fn plan_limit_cooldown_keeps_circuit_memory() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        // 预置熔断记忆（此前被 PlanLimit/SoftRate/NotFound 分支误重置）
        {
            let mut entries = safe_lock(&pool.entries);
            entries.get_mut("uid_a").unwrap().cb_trips = 2;
        }
        // 三类非 Server 错误均不应清掉 cb_trips（各自冷却时长照常生效）
        pool.note_error("uid_a", ErrKind::PlanLimit);
        assert!(pool.status_list()[0].cooling, "PlanLimit 应进入冷却");
        {
            let entries = safe_lock(&pool.entries);
            assert_eq!(
                entries.get("uid_a").unwrap().cb_trips,
                2,
                "PlanLimit 不得重置熔断记忆"
            );
        }
        // SoftRate 冷却结束后再验证
        {
            let mut entries = safe_lock(&pool.entries);
            entries.get_mut("uid_a").unwrap().until = 0;
        }
        pool.note_error("uid_a", ErrKind::SoftRate);
        assert!(pool.status_list()[0].cooling, "SoftRate 应进入 60s 冷却");
        {
            let entries = safe_lock(&pool.entries);
            assert_eq!(entries.get("uid_a").unwrap().cb_trips, 2);
        }
        // note_success 仍是唯一重置点
        pool.note_success("uid_a");
        {
            let entries = safe_lock(&pool.entries);
            assert_eq!(entries.get("uid_a").unwrap().cb_trips, 0);
        }
    }

    // ==================== issue #159：note_error_until 上游解冻时刻 ====================

    #[test]
    fn note_error_until_uses_and_clamps_unfreeze() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0), ("uid_c", 10.0, 0)]);
        let now = now_ts();
        // ① HardCredit：合法解冻时刻（未来 1h，在 [now+60s, now+7d] 内）原样生效
        pool.note_error_until("uid_a", ErrKind::HardCredit, Some(now + 3600));
        // ② HardCredit：低于下限钳到内部 now+60（断言区间容忍测试执行耗时）
        pool.note_error_until("uid_b", ErrKind::HardCredit, Some(now + 30));
        // ③ HardCredit：高于 7 天上限钳到 now+7d
        pool.note_error_until("uid_c", ErrKind::HardCredit, Some(now + 30 * 24 * 3600));
        {
            let entries = safe_lock(&pool.entries);
            assert_eq!(entries.get("uid_a").unwrap().hard_until, now + 3600);
            let b = entries.get("uid_b").unwrap().hard_until;
            assert!((now + 60..=now + 70).contains(&b), "下限钳制 60s: {b}");
            let c = entries.get("uid_c").unwrap().hard_until;
            assert!(
                (now + 7 * 24 * 3600..=now + 7 * 24 * 3600 + 70).contains(&c),
                "上限钳制 7 天: {c}"
            );
        }
        // ④ PlanLimit 同口径：解冻时刻优先于固定 12h 冷却
        pool.note_error_until("uid_a", ErrKind::PlanLimit, Some(now + 7200));
        {
            let entries = safe_lock(&pool.entries);
            assert_eq!(entries.get("uid_a").unwrap().until, now + 7200);
        }
    }

    #[test]
    fn note_error_until_none_falls_back_and_non_freezable_ignores() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        // ① HardCredit 无解冻时刻 → 回退下个 04:00（既有语义不变；断言双端点
        //    容忍测试执行跨 04:00 边界的秒级抖动）
        let now = now_ts();
        pool.note_error_until("uid_a", ErrKind::HardCredit, None);
        {
            let entries = safe_lock(&pool.entries);
            let got = entries.get("uid_a").unwrap().hard_until;
            assert!(
                got == next_0400(now) || got == next_0400(now + 5),
                "应回退下个 04:00: {got}"
            );
        }
        // ② Server 类错误即便携带解冻时刻也不冷却（单次失败不熔断）——
        //    网关/模型级故障与账号解冻时刻无关，解冻值被忽略
        pool.note_error_until("uid_b", ErrKind::Server, Some(now + 3600));
        {
            let entries = safe_lock(&pool.entries);
            let e = entries.get("uid_b").unwrap();
            assert_eq!(e.until, 0, "Server 单次失败不进入冷却");
            assert_eq!(e.hard_until, 0);
        }
    }

    #[test]
    fn wb_sync_and_pick_carries_region_fields() {
        let pool = ApiPool::new();
        pool.sync_from_wb(
            &[crate::api_server::pool::WbSyncAccount {
                uid: "wb-abc".into(),
                name: "WB账号".into(),
                token: "tk".into(),
                domain: "workbuddy.ai".into(),
                enterprise_id: "e1".into(),
                global_region: true,
                proxy_url: None,
                credits: Some(50.0),
                credits_expire_at: None,
                credits_fetched_at: None,
                needs_relogin: false,
                group_id: String::new(),
            }],
            &["wb-abc".to_string()],
        );
        pool.set_strategy(PoolStrategy::CreditFirst);
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "wb-abc");
        assert!(picked.global_region);
        assert_eq!(picked.domain, "workbuddy.ai");
        assert_eq!(picked.enterprise_id, "e1");
        // needs_relogin → Forbidden，不参与取号
        let pool2 = ApiPool::new();
        pool2.sync_from_wb(
            &[crate::api_server::pool::WbSyncAccount {
                uid: "wb-x".into(), name: String::new(), token: "tk".into(),
                domain: String::new(), enterprise_id: String::new(),
                global_region: false, proxy_url: None, credits: None, credits_expire_at: None,
                credits_fetched_at: None, needs_relogin: true,
                group_id: String::new(),
            }],
            &["wb-x".to_string()],
        );
        assert!(pool2.pick_excluding_constrained(&HashSet::new(), None, None).is_none());
    }

    /// 11140 事故批 P0：proxy_url 随 sync_from_wb 装配入池并经 pick 透传
    /// 到 PickedAccount（对话/生图/刷新按账号构建带代理 agent 的数据面前提）
    #[test]
    fn wb_sync_and_pick_carries_proxy_url() {
        let pool = ApiPool::new();
        pool.sync_from_wb(
            &[crate::api_server::pool::WbSyncAccount {
                uid: "wb-p".into(),
                name: "带代理".into(),
                token: "tk".into(),
                domain: "d".into(),
                enterprise_id: String::new(),
                global_region: false,
                proxy_url: Some("http://127.0.0.1:7891".into()),
                credits: None,
                credits_expire_at: None,
                credits_fetched_at: None,
                needs_relogin: false,
                group_id: String::new(),
            }],
            &["wb-p".to_string()],
        );
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "wb-p");
        assert_eq!(picked.proxy_url.as_deref(), Some("http://127.0.0.1:7891"));
    }

    #[test]
    fn qoder_sync_and_pick_carries_machine_id() {
        let pool = ApiPool::new();
        pool.sync_from_qoder(
            &[
                crate::api_server::pool::QoderSyncAccount {
                    uid: "qd-1".into(),
                    name: "Qoder账号".into(),
                    access_token: "tk".into(),
                    machine_id: "mid".into(),
                    needs_relogin: false,
                    credits: None,
                    credits_expire_at: None,
                    credits_fetched_at: None,
                },
                crate::api_server::pool::QoderSyncAccount {
                    uid: "qd-dead".into(),
                    name: String::new(),
                    access_token: "tk".into(),
                    machine_id: String::new(),
                    needs_relogin: true,
                    credits: None,
                    credits_expire_at: None,
                    credits_fetched_at: None,
                },
                // 空令牌账号不入池（无法签名）
                crate::api_server::pool::QoderSyncAccount {
                    uid: "qd-empty".into(),
                    name: String::new(),
                    access_token: String::new(),
                    machine_id: String::new(),
                    needs_relogin: false,
                    credits: None,
                    credits_expire_at: None,
                    credits_fetched_at: None,
                },
            ],
            &["qd-1".to_string(), "qd-dead".to_string(), "qd-empty".to_string()],
        );
        assert_eq!(pool.count(), 2, "空令牌账号不入池");
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "qd-1");
        assert_eq!(picked.machine_id, "mid");
        // needs_relogin → disabled，不参与取号（Forbidden 态）
        assert!(pool.pick_by_uid("qd-dead", false).is_none());
        assert_eq!(pool.status_list().iter().find(|s| s.uid == "qd-dead").unwrap().state, "Forbidden");
        // 全量重建：再次同步仅含 qd-dead（enabled）→ qd-1 消失
        pool.sync_from_qoder(
            &[crate::api_server::pool::QoderSyncAccount {
                uid: "qd-dead".into(),
                name: String::new(),
                access_token: "tk".into(),
                machine_id: String::new(),
                needs_relogin: true,
                credits: None,
                credits_expire_at: None,
                credits_fetched_at: None,
            }],
            &["qd-dead".to_string()],
        );
        assert_eq!(pool.count(), 1);
        assert!(pool.pick_excluding_constrained(&HashSet::new(), None, None).is_none());
    }

    #[test]
    fn qoder_sync_carries_credits_snapshot() {
        // issue #102：Qoder 余额/到期/快照时间透传入池——smart 排序三键
        //（最早到期 → 倍率 → 积分和）与 reserve 保留额过滤的数据源
        let pool = ApiPool::new();
        pool.sync_from_qoder(
            &[crate::api_server::pool::QoderSyncAccount {
                uid: "qd-c".into(),
                name: "n".into(),
                access_token: "tk".into(),
                machine_id: String::new(),
                needs_relogin: false,
                credits: Some(42.0),
                credits_expire_at: Some(1_999_999_999),
                credits_fetched_at: Some(1_700_000_000),
            }],
            &["qd-c".to_string()],
        );
        let entries = safe_lock(&pool.entries);
        let e = entries.get("qd-c").unwrap();
        assert_eq!(e.credits, Some(42.0));
        assert_eq!(e.credits_expire_at, Some(1_999_999_999));
        assert_eq!(e.credits_fetched_at, Some(1_700_000_000));
    }

    #[test]
    fn qoder_update_credits_snapshot_three_keys_and_runtime_state_kept() {
        // issue #102 运行期拨新：三键同拨；未提及账号不动；运行态（冷却/成功数）不受影响
        let pool = ApiPool::new();
        pool.sync_from_qoder(
            &[
                crate::api_server::pool::QoderSyncAccount {
                    uid: "qd-a".into(), name: String::new(), access_token: "tk".into(),
                    machine_id: String::new(), needs_relogin: false,
                    credits: Some(0.0), credits_expire_at: Some(1), credits_fetched_at: Some(1),
                },
                crate::api_server::pool::QoderSyncAccount {
                    uid: "qd-b".into(), name: String::new(), access_token: "tk".into(),
                    machine_id: String::new(), needs_relogin: false,
                    credits: Some(5.0), credits_expire_at: Some(1_999_999_999),
                    credits_fetched_at: Some(1),
                },
            ],
            &["qd-a".to_string(), "qd-b".to_string()],
        );
        // 运行态预置：qd-a 软冷却中 + 有成功计数，拨新不得触碰
        {
            let mut entries = safe_lock(&pool.entries);
            let a = entries.get_mut("qd-a").unwrap();
            a.until = 1_234_567_890;
            a.successes = 7;
        }
        let mut m: HashMap<String, (f64, Option<i64>)> = HashMap::new();
        m.insert("qd-a".to_string(), (120.0, Some(1_999_999_999)));
        pool.update_credits_snapshot(&m);
        {
            let entries = safe_lock(&pool.entries);
            let a = entries.get("qd-a").unwrap();
            assert_eq!(a.credits, Some(120.0));
            assert_eq!(a.credits_expire_at, Some(1_999_999_999));
            assert!(a.credits_fetched_at.unwrap() > 1, "快照时间拨新");
            assert_eq!(a.until, 1_234_567_890, "软冷却不被触碰");
            assert_eq!(a.successes, 7, "运行态不被触碰");
            // 未提及账号保持原值
            let b = entries.get("qd-b").unwrap();
            assert_eq!(b.credits, Some(5.0));
            assert_eq!(b.credits_expire_at, Some(1_999_999_999));
            assert_eq!(b.credits_fetched_at, Some(1));
        }
    }

    #[test]
    fn qoder_has_zero_or_expired_credits_detects_pinned_snapshot() {
        let pool = ApiPool::new();
        pool.sync_from_qoder(
            &[crate::api_server::pool::QoderSyncAccount {
                uid: "qd-0".into(), name: String::new(), access_token: "tk".into(),
                machine_id: String::new(), needs_relogin: false,
                credits: Some(0.0), credits_expire_at: None, credits_fetched_at: Some(1),
            }],
            &["qd-0".to_string()],
        );
        assert!(pool.has_zero_or_expired_credits(), "零余额快照应触发保鲜");
        // 拨新为正余额 + 未到期 → 不再触发
        let mut m: HashMap<String, (f64, Option<i64>)> = HashMap::new();
        m.insert("qd-0".to_string(), (9.9, Some(1_999_999_999)));
        pool.update_credits_snapshot(&m);
        assert!(!pool.has_zero_or_expired_credits());
        // 已到期快照同样触发（余额为正也被到期过滤排除）
        let mut m2: HashMap<String, (f64, Option<i64>)> = HashMap::new();
        m2.insert("qd-0".to_string(), (9.9, Some(1)));
        pool.update_credits_snapshot(&m2);
        assert!(pool.has_zero_or_expired_credits());
        // disabled（needs_relogin）+ 零余额 → 不触发：刷新注定 401 永久失败，
        // 计入只会让每次启动都跑注定失败的全池刷新
        pool.sync_from_qoder(
            &[crate::api_server::pool::QoderSyncAccount {
                uid: "qd-0".into(), name: String::new(), access_token: "tk".into(),
                machine_id: String::new(), needs_relogin: true,
                credits: Some(0.0), credits_expire_at: Some(1), credits_fetched_at: Some(1),
            }],
            &["qd-0".to_string()],
        );
        assert!(!pool.has_zero_or_expired_credits(), "disabled 账号不参与保鲜判定");
    }

    #[test]
    fn wb_sync_carries_credits_expire_at() {
        // issue #28：Buddy 积分包到期透传入池，供 ExpireFirst/smart 排序消费
        let pool = ApiPool::new();
        pool.sync_from_wb(
            &[crate::api_server::pool::WbSyncAccount {
                uid: "wb-e".into(),
                name: "n".into(),
                token: "tk".into(),
                domain: "d".into(),
                enterprise_id: String::new(),
                global_region: false,
                proxy_url: None,
                credits: Some(10.0),
                credits_expire_at: Some(1_234_567_890),
                credits_fetched_at: None,
                needs_relogin: false,
                group_id: String::new(),
            }],
            &["wb-e".to_string()],
        );
        let entries = safe_lock(&pool.entries);
        assert_eq!(entries.get("wb-e").unwrap().credits_expire_at, Some(1_234_567_890));
    }

    // ==================== F-77 账号级并发感知调度 ====================

    #[test]
    fn busy_account_yields_to_idle() {
        // 双账号池 + limit=1：uid_a 在途 1 → 取号必落 uid_b（busy 让位 idle）
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.set_concurrency_limit(1);
        let h = pool.inflight_handle("uid_a");
        h.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for _ in 0..8 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            assert_eq!(picked.uid, "uid_b", "busy 账号应让位空闲账号");
        }
        // 释放后恢复可选
        h.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        let mut seen_a = false;
        for _ in 0..16 {
            if pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid == "uid_a" {
                seen_a = true;
                break;
            }
        }
        assert!(seen_a, "计数归零后账号应恢复参与调度");
    }

    #[test]
    fn all_busy_falls_back_to_least_inflight() {
        // 全部 busy：不拒绝，取 inflight 最小者（uid_b=1 < uid_a=2）
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.set_concurrency_limit(1);
        pool.inflight_handle("uid_a").fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        pool.inflight_handle("uid_b").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for _ in 0..8 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            assert_eq!(picked.uid, "uid_b", "全部 busy 时应取 inflight 最小者");
        }
    }

    #[test]
    fn zero_limit_keeps_original_behavior() {
        // limit=0 = 不限：busy 过滤关闭，在途账号照常参与
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.set_concurrency_limit(0);
        pool.inflight_handle("uid_a").fetch_add(3, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_a");
    }

    #[test]
    fn single_busy_account_still_serves() {
        // 单账号池：无让位对象，busy 也照常取号（粘性/单账号行为兜底）
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.set_concurrency_limit(1);
        pool.inflight_handle("uid_a").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap().uid, "uid_a");
    }

    #[test]
    fn pick_by_uid_ignores_busy_filter() {
        // 粘性取号不受 busy 过滤（粘住 = 上游缓存命中，优先级高于让位）
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.set_concurrency_limit(1);
        pool.inflight_handle("uid_a").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(pool.pick_by_uid("uid_a", false).is_some());
    }

    #[test]
    fn p2c_prefers_lower_inflight_first() {
        // P2C 负载第一比较键：在途数不同时空闲者直接胜出（无视三因子得分）
        let e_a = test_entry("a", 900.0, 1000); // 高分但 busy
        let e_b = test_entry("b", 10.0, 1000); // 低分但空闲
        let cands = vec![&e_a, &e_b];
        let mut inflight = HashMap::new();
        inflight.insert("a".to_string(), 2u32);
        inflight.insert("b".to_string(), 0u32);
        for seed in (1..50u64).step_by(2) {
            assert_eq!(pick_p2c(&cands, seed, 2000, &inflight).unwrap().uid, "b");
        }
    }

    #[test]
    fn status_list_reports_inflight() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        assert_eq!(pool.status_list()[0].inflight, 0);
        let h = pool.inflight_handle("uid_a");
        h.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pool.status_list()[0].inflight, 1);
        h.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pool.status_list()[0].inflight, 0);
    }

    #[test]
    fn guard_style_inflight_via_handle() {
        // 模拟 InflightGuard 配对：取号句柄 +1/-1，中途丢弃（Drop 兜底语义）计数归零
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        {
            let _h = pool.inflight_handle("uid_a");
            _h.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(pool.status_list()[0].inflight, 1);
        }
        // Arc 丢弃后（guard Drop fetch_sub 语义由调用方保证）：
        // 这里直接验证句柄释放 + 计数递减路径可用
        let h = pool.inflight_handle("uid_a");
        h.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pool.status_list()[0].inflight, 0);
    }

    // ==================== F-77④ 粘性让位 + busy 调度事件 ====================

    #[test]
    fn sticky_yield_when_busy_and_idle_exists() {
        // 粘性账号 busy（inflight≥limit=1）且存在空闲候选 → 让位改选空闲账号
        let pool = build_pool(&[("uid_sticky", 10.0, 0), ("uid_idle", 10.0, 0)]);
        pool.inflight_handle("uid_sticky").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_idle", "busy 粘性账号应让位给空闲账号");
        let ev = ev.unwrap();
        assert!(
            ev.starts_with("sticky_yield from=uid_sticky to=uid_idle"),
            "让位事件应包含 from/to：{ev}"
        );
    }

    #[test]
    fn sticky_kept_when_all_busy() {
        // 全候选 busy → 保持粘性（sticky_fallback：缓存收益 > 换一个同样 busy 的账号）
        let pool = build_pool(&[("uid_sticky", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.inflight_handle("uid_sticky").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        pool.inflight_handle("uid_b").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky", "全 busy 时应保持粘性");
        assert!(ev.unwrap().starts_with("sticky_fallback"));
    }

    #[test]
    fn sticky_kept_when_idle() {
        // 粘性账号空闲 → 正常锁定，无调度事件
        let pool = build_pool(&[("uid_sticky", 10.0, 0), ("uid_b", 10.0, 0)]);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky");
        assert!(ev.is_none());
    }

    #[test]
    fn sticky_yield_respects_allowed() {
        // 让位候选受 allowed 白名单约束：唯一其他候选不在白名单 → 保持粘性
        let pool = build_pool(&[("uid_sticky", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.inflight_handle("uid_sticky").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut allowed = HashSet::new();
        allowed.insert("uid_sticky".to_string());
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", Some(&allowed), false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky", "无白名单内其他候选时保持粘性");
        assert!(ev.is_none());
    }

    #[test]
    fn sticky_yield_no_limit_always_keeps() {
        // limit=0（不限并发）→ 无 busy 概念，始终粘性锁定
        let pool = build_pool(&[("uid_sticky", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.set_concurrency_limit(0);
        pool.inflight_handle("uid_sticky").fetch_add(5, std::sync::atomic::Ordering::Relaxed);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky");
        assert!(ev.is_none());
    }

    // ==================== 粘性到期让位（2026-11-23，expire_first 穿透粘性层） ====================

    #[test]
    fn sticky_expire_yield_moves_to_earliest_expiry() {
        // ExpireFirst + 指纹绑定：粘住账号到期晚（30 天后），空闲候选到期早
        // （1 天后，差 ≥12h 迟滞）→ 到期让位改选早到期账号
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 1000.0, now + 30 * 86400),
            ("uid_urgent", 50.0, now + 1 * 86400),
        ]);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_urgent", "空闲候选早到期 ≥12h 应让位改选");
        let ev = ev.expect("应产生 sticky_expire_yield 事件");
        assert!(
            ev.starts_with("sticky_expire_yield from=uid_sticky to=uid_urgent"),
            "到期让位事件：{ev}"
        );
        // 记账口径（审查修复）：仅实际服务的 target +1，sticky 不虚增
        let reqs = |uid: &str| {
            safe_lock(&pool.entries).get(uid).unwrap().reqs_since_snapshot
        };
        assert_eq!(reqs("uid_sticky"), 0, "让位后 sticky 未服务，不记账");
        assert_eq!(reqs("uid_urgent"), 1, "target 实际服务，+1");
    }

    #[test]
    fn sticky_expire_yield_keeps_within_margin() {
        // 候选只比粘住账号早 1h（< 12h 迟滞）→ 不让位，保持粘性防抖动
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 100.0, now + 13 * 3600),
            ("uid_urgent", 50.0, now + 12 * 3600),
        ]);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky", "到期差 <12h 应保持粘性");
        assert!(ev.is_none());
    }

    #[test]
    fn sticky_expire_yield_explicit_binding_kept() {
        // 显式绑定（用户固定账号）不让位：用户意图优先于策略收益
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 1000.0, now + 30 * 86400),
            ("uid_urgent", 50.0, now + 1 * 86400),
        ]);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, true).unwrap();
        assert_eq!(p.uid, "uid_sticky", "显式绑定不应被到期让位");
        assert!(ev.is_none());
    }

    #[test]
    fn sticky_expire_yield_only_expire_first() {
        // 非 ExpireFirst（weighted）不触发到期让位——用户自选策略尊重之
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 1000.0, now + 30 * 86400),
            ("uid_urgent", 50.0, now + 1 * 86400),
        ]);
        pool.set_strategy(PoolStrategy::Weighted);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky", "weighted 策略下不触发到期让位");
        assert!(ev.is_none());
    }

    #[test]
    fn sticky_expire_yield_no_earlier_candidate_keeps() {
        // 候选无到期时间 / 候选到期更晚 → 不让位（ExpireFirst 排序：有到期
        // 优先于无到期，但粘性优先级高于候选序——无更早候选即保持）
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 100.0, now + 5 * 86400),
            ("uid_noexp", 50.0, 0),
        ]);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky", "无更早到期候选时保持粘性");
        assert!(ev.is_none());
    }

    #[test]
    fn sticky_expire_yield_works_without_concurrency_limit() {
        // limit=0（未启用并发上限）：`inflight < 0` 恒假曾把到期让位通道
        // 整体堵死（审查修复）——改选候选时 limit=0 不过滤在途数
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 1000.0, now + 30 * 86400),
            ("uid_urgent", 50.0, now + 1 * 86400),
        ]);
        pool.set_concurrency_limit(0);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_urgent", "limit=0 时到期让位仍应生效");
        assert!(ev.is_some_and(|e| e.starts_with("sticky_expire_yield")), "应产生到期让位事件");
    }

    #[test]
    fn sticky_expire_yield_urgent_busy_keeps_sticky() {
        // 临期候选 busy（在途满）→ 不让位：让位只会换来同样排队，保 KV cache
        let now = now_ts();
        let pool = build_pool(&[
            ("uid_sticky", 1000.0, now + 30 * 86400),
            ("uid_urgent", 50.0, now + 1 * 86400),
        ]);
        pool.inflight_handle("uid_urgent").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (p, ev) = pool.pick_sticky_yield("uid_sticky", None, false, false).unwrap();
        assert_eq!(p.uid, "uid_sticky", "临期候选 busy 时保持粘性");
        assert!(ev.is_none());
    }

    #[test]
    fn busy_yield_event_on_constrained_pick() {
        // 调度路径：busy 账号被 idle 过滤淘汰 → busy_yield 事件 + 选空闲账号
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.inflight_handle("uid_a").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (p, ev) =
            pool.pick_excluding_constrained_ev(&HashSet::new(), None, None, false).unwrap();
        assert_eq!(p.uid, "uid_b");
        assert!(ev.unwrap().starts_with("busy_yield"));
    }

    #[test]
    fn busy_fallback_event_when_all_busy() {
        // 全候选 busy → busy_fallback 降级取 inflight 最小者
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.inflight_handle("uid_a").fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        pool.inflight_handle("uid_b").fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (p, ev) =
            pool.pick_excluding_constrained_ev(&HashSet::new(), None, None, false).unwrap();
        assert_eq!(p.uid, "uid_b", "全 busy 时应取 inflight 最小者");
        assert!(ev.unwrap().starts_with("busy_fallback"));
    }

    #[test]
    fn no_busy_event_when_limit_zero() {
        // limit=0 → 无 busy 过滤，无事件（兼容原语义）
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.set_concurrency_limit(0);
        pool.inflight_handle("uid_a").fetch_add(3, std::sync::atomic::Ordering::Relaxed);
        let (_, ev) =
            pool.pick_excluding_constrained_ev(&HashSet::new(), None, None, false).unwrap();
        assert!(ev.is_none());
    }

    // ==================== 公平轮转 FairRotation（PR #187 移植） ====================

    #[test]
    fn fair_rotation_cycles_through_accounts() {
        // 核心回归：expire_first 硬排序缺陷（macOS 实测 3017:87:2:0）→
        // 公平轮转下 8 次取号必须覆盖全部 4 个账号
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0), ("u3", 10.0, 0), ("u4", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        let mut seen: HashSet<String> = HashSet::new();
        for _ in 0..8 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            seen.insert(picked.uid);
        }
        assert_eq!(seen.len(), 4, "8 次取号应覆盖全部 4 个账号，实际 {seen:?}");
    }

    #[test]
    fn fair_rotation_strict_rotation_order() {
        // 严格轮转：首轮热身后（各账号 score/last_seq 就位），后续轮次按
        // 取号序号单调轮转——第 5-8 次的顺序必须复现第 1-4 次
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0), ("u3", 10.0, 0), ("u4", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        let mut order: Vec<String> = Vec::new();
        for _ in 0..8 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            order.push(picked.uid);
        }
        assert_eq!(order[0..4], order[4..8], "第二轮应严格复现首轮顺序：{order:?}");
        let mut uniq = order[0..4].to_vec();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 4, "首轮 4 次应各不相同：{order:?}");
    }

    #[test]
    fn fair_rotation_weight_gives_more_share_to_expiring() {
        // 加权份额：7 天内到期账号（权重 2）应获得约 2 倍取号份额（无到期账号 1 份）
        let now = now_ts();
        let soon = now + 3 * 24 * 3600; // 3 天后到期 → 权重 2
        let pool = build_pool(&[("u1", 10.0, soon), ("u2", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        let (mut c1, mut c2) = (0usize, 0usize);
        for _ in 0..32 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            if picked.uid == "u1" {
                c1 += 1;
            } else {
                c2 += 1;
            }
        }
        assert!(c1 > c2, "到期权重账号份额应更多：u1={c1} u2={c2}");
        let ratio = c1 as f64 / c2.max(1) as f64;
        assert!(
            (1.5..=2.5).contains(&ratio),
            "份额比应收敛到约 2:1，实际 u1={c1} u2={c2} ratio={ratio}"
        );
    }

    #[test]
    fn fair_rotation_survives_resync() {
        // 账本独立于 entries：sync 全量重建池条目后，份额/序号保留 →
        // 已消耗账号不会因重建而回到队首（防「重启式清零」重新独占）
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        let first = pool
            .pick_excluding_constrained(&HashSet::new(), None, None)
            .unwrap()
            .uid;
        // 全量重建（同 build_pool 参数）
        let accounts: Vec<crate::models::RawAccount> =
            ["u1", "u2"].iter().map(|u| acct(u, u)).collect();
        let enabled = vec!["u1".to_string(), "u2".to_string()];
        let mut credits = HashMap::new();
        let mut expires = HashMap::new();
        for u in ["u1", "u2"] {
            credits.insert(u.to_string(), 10.0);
            expires.insert(u.to_string(), 0i64);
        }
        pool.sync_from_accounts(
            &accounts, &enabled, &[], &HashMap::new(), &HashMap::new(),
            &credits, Some(now_ts()), &expires, &HashMap::new(),
        );
        pool.set_strategy(PoolStrategy::FairRotation);
        // 已选账号份额 > 0（账本未随重建清零）
        let fair = safe_lock(&pool.fair);
        let score = fair.score.get(&first).copied().unwrap_or(0.0);
        drop(fair);
        assert!(score > 0.0, "重建后份额账本应保留：{first} score={score}");
        // 下一次取号应轮转到另一账号
        let second = pool
            .pick_excluding_constrained(&HashSet::new(), None, None)
            .unwrap()
            .uid;
        assert_ne!(first, second, "重建后应继续轮转而非重复选中：{first} → {second}");
    }

    #[test]
    fn fair_rotation_respects_cooldown() {
        // 约束协同：FairRotation 不绕过 selectable 过滤——冷却账号被排除，
        // 候选缩到单账号时仍可正常取号（不因公平账本卡死）
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        pool.note_error("u1", ErrKind::HardCredit);
        for _ in 0..4 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            assert_eq!(picked.uid, "u2", "冷却账号不应参与公平轮转");
        }
    }

    #[test]
    fn fair_rotation_starvation_guard() {
        // 饥饿保护：闲置 ≥ 5 分钟的账号无条件排最前（即使份额落后）
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0), ("u3", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        let now = now_ts();
        {
            let mut entries = safe_lock(&pool.entries);
            entries.get_mut("u1").unwrap().last_used = now;
            entries.get_mut("u2").unwrap().last_used = now;
            entries.get_mut("u3").unwrap().last_used = now - 3600; // 闲置 1 小时
        }
        let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
        assert_eq!(picked.uid, "u3", "闲置超阈值账号应优先（饥饿保护）");
    }

    #[test]
    fn fair_rotation_defensive_fallback_in_pure_fn() {
        // 防御回退：纯函数 pick_by_strategy 收到 FairRotation（正常不会发生，
        // pick_candidates 已分流）→ 退化为三因子加权随机，不 panic、
        // 不坍缩为 expire_first 硬排序（两账号都可能被选中）
        let e_a = test_entry("a", 10.0, 0);
        let e_b = test_entry("b", 10.0, 0);
        let cands = vec![&e_a, &e_b];
        let inflight: HashMap<String, u32> = HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        for seed in [1u64, 3u64, 5000u64, 9001u64] {
            let picked = pick_by_strategy(&cands, PoolStrategy::FairRotation, seed, 2000, &inflight);
            seen.insert(picked.unwrap().uid.to_string());
        }
        assert!(seen.contains("a") && seen.contains("b"), "防御回退应保持随机性：{seen:?}");
    }

    #[test]
    fn fair_rotation_zero_snapshot_still_rotates() {
        // 零消耗快照：积分回写余额不变（无消耗记账）→ 仍按基准成本
        //（1/权重）轮转，不会因「无账可记」退化为单账号独占
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        let mut snap = HashMap::new();
        snap.insert("u1".to_string(), (10.0, None));
        snap.insert("u2".to_string(), (10.0, None));
        pool.update_credits_snapshot(&snap);
        let mut seen: HashSet<String> = HashSet::new();
        for _ in 0..4 {
            let picked = pool.pick_excluding_constrained(&HashSet::new(), None, None).unwrap();
            seen.insert(picked.uid);
        }
        assert_eq!(seen.len(), 2, "零消耗下两账号都应被轮转：{seen:?}");
    }

    #[test]
    fn fair_rotation_records_real_consumption() {
        // 实际消耗记账：余额下降 → 加权虚拟时间按 消耗/权重 递增；
        // 余额上升（充值）不回扣——公平以「消耗」为唯一口径
        let now = now_ts();
        let soon = now + 3 * 24 * 3600; // u1 权重 2
        let pool = build_pool(&[("u1", 10.0, soon), ("u2", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);
        // 首轮回写建立基线（10.0 → 无消耗）
        let mut snap = HashMap::new();
        snap.insert("u1".to_string(), (10.0, None));
        snap.insert("u2".to_string(), (10.0, None));
        pool.update_credits_snapshot(&snap);
        // 第二轮：u1 消耗 4.0（权重 2 → 记 2.0），u2 消耗 1.0（权重 1 → 记 1.0）
        // 注意 expire 必须回写 Some(soon)：update_credits_snapshot 语义是「最新
        // 快照全量覆盖」，传 None 会清掉条目到期时间 → u1 权重跌回 1.0
        let mut snap2 = HashMap::new();
        snap2.insert("u1".to_string(), (6.0, Some(soon)));
        snap2.insert("u2".to_string(), (9.0, Some(0)));
        pool.update_credits_snapshot(&snap2);
        let fair = safe_lock(&pool.fair);
        let s1 = fair.score.get("u1").copied().unwrap_or(0.0);
        let s2 = fair.score.get("u2").copied().unwrap_or(0.0);
        drop(fair);
        assert!((s1 - 2.0).abs() < 1e-9, "u1 应记账 4.0/2=2.0，实际 {s1}");
        assert!((s2 - 1.0).abs() < 1e-9, "u2 应记账 1.0/1=1.0，实际 {s2}");
        // 第三轮：余额上升（充值）→ 不回扣
        let mut snap3 = HashMap::new();
        snap3.insert("u1".to_string(), (60.0, Some(soon)));
        pool.update_credits_snapshot(&snap3);
        let fair = safe_lock(&pool.fair);
        let s1b = fair.score.get("u1").copied().unwrap_or(0.0);
        drop(fair);
        assert!((s1b - s1).abs() < 1e-9, "充值不应回扣账本：{s1} → {s1b}");
    }

    #[test]
    fn config_fingerprint_stable_and_sensitive() {
        // 一致性巡检指纹：同配置稳定；积分波动不敏感；enabled/策略变化敏感
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0)]);
        let fp1 = pool.config_fingerprint();
        assert_eq!(pool.config_fingerprint(), fp1, "同配置指纹应稳定");
        // 积分波动不改变指纹（防余额回写误触发整池重载）
        let mut snap = HashMap::new();
        snap.insert("u1".to_string(), (3.0, None));
        pool.update_credits_snapshot(&snap);
        assert_eq!(pool.config_fingerprint(), fp1, "积分波动不应改变指纹");
        // enabled（同步侧）变化改变指纹（巡检发现的「禁用不一致」可被捕获）；
        // issue #278：纯运行期 disabled 置位不再参与指纹（见 runtime_disable_
        // does_not_change_fingerprint），此处用 sync_disabled 模拟 DB 装配口径
        {
            let mut entries = safe_lock(&pool.entries);
            entries.get_mut("u2").unwrap().sync_disabled = true;
        }
        let fp2 = pool.config_fingerprint();
        assert_ne!(fp2, fp1, "enabled 变化应改变指纹");
        // 策略变化改变指纹
        pool.set_strategy(PoolStrategy::P2C);
        assert_ne!(pool.config_fingerprint(), fp2, "策略变化应改变指纹");
    }

    // ==================== 账号×模型冷却谓词（issue #206） ====================

    #[test]
    fn pick_matching_filters_by_model_predicate() {
        // issue #206：模型谓词过滤——u1 对某模型冷却中被跳过，u2 照常取号；
        // 恒真谓词下行为与既有 pick 完全一致；谓词也作用于专一绑定账号
        let pool = build_pool(&[("u1", 10.0, 0), ("u2", 10.0, 0)]);
        pool.set_strategy(PoolStrategy::FairRotation);

        // 谓词排除 u1 → 只能取到 u2
        let picked = pool
            .pick_excluding_constrained_ev_matching(
                &HashSet::new(), None, None, false,
                &|uid| uid != "u1",
            )
            .unwrap();
        assert_eq!(picked.0.uid, "u2", "谓词冷却账号应被跳过");
        // 反向谓词排除 u2 → 只能取到 u1
        let picked = pool
            .pick_excluding_constrained_ev_matching(
                &HashSet::new(), None, None, false,
                &|uid| uid != "u2",
            )
            .unwrap();
        assert_eq!(picked.0.uid, "u1");

        // 专一绑定：绑定账号被谓词排除 → 不锁定绑定账号，但池内仍有 u2 可用
        //（让位走正常调度，这正是 issue #206 期望的降级语义）
        let picked = pool
            .pick_excluding_constrained_ev_matching(
                &HashSet::new(), None, Some("u1"), false,
                &|uid| uid != "u1",
            )
            .unwrap();
        assert_eq!(picked.0.uid, "u2", "绑定账号冷却中应让位给其他可用账号");
        // 全部账号被谓词排除 → None
        assert!(
            pool.pick_excluding_constrained_ev_matching(
                &HashSet::new(), None, Some("u1"), false,
                &|_| false,
            )
            .is_none(),
            "全池被谓词排除应返回 None"
        );

        // has_selectable_matching 同口径：排除全部 → false；排除部分 → true
        assert!(!pool.has_selectable_matching(None, false, &|_| false));
        assert!(pool.has_selectable_matching(None, false, &|uid| uid != "u1"));
    }

    #[test]
    fn model_cooldown_only_blocks_same_account_same_model() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        let until = now_ts() + 3600;
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(until));

        // A×M 不可选；A×N、B×M 仍可选
        assert!(pool.pick_by_uid_for_model("uid_a", false, Some("m")).is_none());
        assert!(pool.pick_by_uid_for_model("uid_a", false, Some("n")).is_some());
        assert!(pool.pick_by_uid_for_model("uid_b", false, Some("m")).is_some());
        assert!(pool.model_cooldown_remaining("uid_a", "m").is_some());
        assert!(pool.model_cooldown_remaining("uid_a", "n").is_none());

        // 关键：不写账号 until、不计 failures（模型信号不污染账号评分）
        let entries = safe_lock(&pool.entries);
        let e = entries.get("uid_a").unwrap();
        assert_eq!(e.until, 0, "429 不应写账号级 until");
        assert_eq!(e.failures, 0, "模型级 429 不应计账号 failures");
        assert!(!e.disabled);
    }

    #[test]
    fn model_cooldown_preserves_account_level_disable() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now_ts() + 3600));
        // 同模型其他账号可用的前提不成立：账号被禁用时任何模型都不可选
        pool.note_error("uid_a", ErrKind::Forbidden);
        assert!(pool.pick_by_uid_for_model("uid_a", false, Some("n")).is_none());
        assert!(pool.pick_by_uid_for_model("uid_a", false, None).is_none());
    }

    #[test]
    fn model_cooldown_aggregation_keeps_account_level_health() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        let until = now_ts() + 3600;
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(until));
        pool.note_model_error("uid_b", "m", ErrKind::SoftRate, Some(until + 60));

        // 账号级仍有 2 个可选（不能因模型冷却被判 no_healthy → #159 反向回归）
        assert!(pool.has_selectable_in(None, false));
        // 但本池对该模型已无可用账号 → 调度应走 ModelCooldown/回退
        assert!(!pool.has_selectable_for_model("m", None, false));
        assert!(pool.has_selectable_for_model("n", None, false));
        // rem 取最大（uid_b 的 3660s；容忍测试执行耗时）
        let rem = pool.model_cooldown_remaining_max("m").expect("应有冷却");
        assert!(rem > 3600, "应取最大剩余秒，实际 {rem}");
    }

    #[test]
    fn model_cooldown_clear_and_purge() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now_ts() + 3600));
        pool.note_model_error("uid_a", "n", ErrKind::SoftRate, Some(now_ts() + 3600));

        // 成功清一个模型，不影响另一个
        pool.clear_model_error("uid_a", "m");
        assert!(pool.model_cooldown_remaining("uid_a", "m").is_none());
        assert!(pool.model_cooldown_remaining("uid_a", "n").is_some());

        // 清除全部冷却同时清模型表；返回受影响账号数（uid_a 一个账号）
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now_ts() + 3600));
        assert_eq!(pool.clear_cooldowns(), 1);
        assert!(pool.model_cooldown_remaining("uid_a", "m").is_none());
        assert!(pool.model_cooldown_remaining("uid_a", "n").is_none());

        // 热重载 purge：保留仍在池内的 uid
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now_ts() + 3600));
        let mut valid = HashSet::new();
        valid.insert("uid_a".to_string());
        pool.purge_model_cooldowns(&valid);
        assert!(pool.model_cooldown_remaining("uid_a", "m").is_some());
        // 空集保护：账号集尚未装配/读取失败时只回收过期行，
        // 不得把可达约 14h 的持久化冷却当成「账号已移除」整体清空
        pool.purge_model_cooldowns(&HashSet::new());
        assert!(
            pool.model_cooldown_remaining("uid_a", "m").is_some(),
            "空集不得清空有效冷却"
        );
        // 非空且不含该 uid（账号确已移除）→ 才删除
        let mut other = HashSet::new();
        other.insert("uid_b".to_string());
        pool.purge_model_cooldowns(&other);
        assert!(pool.model_cooldown_remaining("uid_a", "m").is_none());
    }

    /// 回归：取消勾选（不在启用池）不删除有效冷却——重新勾选后仍应继续生效
    #[test]
    fn model_cooldown_survives_pool_sync_after_account_disabled() {
        let pool = build_pool(&[("uid_a", 10.0, 0), ("uid_b", 10.0, 0)]);
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now_ts() + 3600));
        // 重新同步时只启用 uid_b（模拟 uid_a 被取消勾选，账号仍在账号库）
        let accounts = vec![acct("uid_a", "uid_a"), acct("uid_b", "uid_b")];
        let enabled = vec!["uid_b".to_string()];
        let mut credits = HashMap::new();
        credits.insert("uid_a".to_string(), 10.0);
        credits.insert("uid_b".to_string(), 10.0);
        let expires = HashMap::new();
        pool.sync_from_accounts(
            &accounts,
            &enabled,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &credits,
            Some(now_ts()),
            &expires,
            &HashMap::new(),
        );
        assert!(
            pool.model_cooldown_remaining("uid_a", "m").is_some(),
            "取消勾选不得删除账号×模型冷却"
        );
    }

    #[test]
    fn model_cooldown_expiry_is_ignored() {
        let now = now_ts();
        let cd = ModelCooldown {
            until: now - 1,
            kind: "SoftRate".into(),
            set_at: now - 10,
        };
        assert!(cd.remaining(now).is_none());
        let cd = ModelCooldown {
            until: now + 5,
            kind: "SoftRate".into(),
            set_at: now,
        };
        assert_eq!(cd.remaining(now), Some(5));
    }

    #[test]
    fn model_cooldown_persists_and_restores() {
        let dir = std::env::temp_dir().join(format!("twa_model_cd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.set_log_ctx(&dir, "buddy");
        let until = now_ts() + 3600;
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(until));

        let store = crate::store::db(&dir);
        let rows = crate::store::docs::account_model_cooldowns_load(&store);
        assert_eq!(rows.len(), 1, "429 应落独立表");
        assert_eq!(rows[0].pool, "buddy");
        assert_eq!(rows[0].uid, "uid_a");
        assert_eq!(rows[0].model, "m");

        // 新池恢复（模拟重启）
        let pool2 = build_pool(&[("uid_a", 10.0, 0)]);
        pool2.restore_model_cooldowns("buddy", &rows);
        assert!(pool2.model_cooldown_remaining("uid_a", "m").is_some());

        // 成功清除 -> 内存与库行同时删除
        pool.clear_model_error("uid_a", "m");
        assert!(pool.model_cooldown_remaining("uid_a", "m").is_none());
        assert!(
            crate::store::docs::account_model_cooldowns_load(&crate::store::db(&dir)).is_empty(),
            "成功恢复后应删除持久化行"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_cooldown_never_shortened_by_later_error() {
        // 先解析到日额度（1h），后一次只有通用 60s —— 内存与持久化都不得缩短，
        // 否则账号会在额度未恢复时被重新选中并再次 429。
        let dir = std::env::temp_dir().join(format!("twa_model_cd_short_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        pool.set_log_ctx(&dir, "buddy");
        let now = now_ts();
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now + 3600));
        pool.note_model_error("uid_a", "m", ErrKind::SoftRate, Some(now + 60));
        let rem = pool.model_cooldown_remaining("uid_a", "m").expect("应有冷却");
        assert!(rem > 3000, "窗口不得被缩短，实际 {rem}");
        // 落库必须与内存同口径：若写入本次的 60s，重启后冷却会提前失效
        let rows = crate::store::docs::account_model_cooldowns_load(&crate::store::db(&dir));
        assert_eq!(rows.len(), 1, "同一 (uid, model) 只应有一行");
        assert!(
            rows[0].until >= now + 3000,
            "库行不得短于内存窗口，实际 until-now={}",
            rows[0].until - now
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PlanLimit 模型级冷却缺省口径与账号级一致：min(固定 12h, 次日 04:00)，
    /// 不得跨过自然日重置点（冷却期选不到号 → 成功清冷却永不触发，
    /// 平铺 12h 会让 04:00 恢复的额度空等半天）；SoftRate 不受封顶影响。
    #[test]
    fn model_cooldown_plan_limit_capped_at_next_0400() {
        let pool = build_pool(&[("uid_a", 10.0, 0)]);
        let now = now_ts();

        pool.note_model_error("uid_a", "m", ErrKind::PlanLimit, None);
        let rem = pool.model_cooldown_remaining("uid_a", "m").expect("应有冷却");
        assert!(rem <= 12 * 3600, "PlanLimit 冷却不得超 12h，实际 {rem}s");
        assert!(
            now + rem <= next_0400(now),
            "PlanLimit 冷却不得跨过次日 04:00 重置点（cap={}，until={}）",
            next_0400(now),
            now + rem
        );

        // 明示解冻时刻优先尊重、不叠加 04:00 封顶（对齐账号级 unfreeze 语义裁决）
        pool.note_model_error("uid_a", "m2", ErrKind::PlanLimit, Some(now + 11 * 3600));
        let rem2 = pool
            .model_cooldown_remaining("uid_a", "m2")
            .expect("应有冷却");
        assert!(
            rem2 >= 11 * 3600 - 2,
            "明示解冻时刻不封顶，实际 {rem2}s"
        );

        // SoftRate 缺省 60s，不吃 PlanLimit 封顶口径
        pool.note_model_error("uid_a", "m3", ErrKind::SoftRate, None);
        let rem3 = pool
            .model_cooldown_remaining("uid_a", "m3")
            .expect("应有冷却");
        assert!(
            (1..=60).contains(&rem3),
            "SoftRate 缺省应为 60s，实际 {rem3}s"
        );
    }
}
