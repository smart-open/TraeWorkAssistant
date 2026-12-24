//! 应用内定时调度器（Rust 原生方案，补充 Windows schtasks 计划任务）。
//!
//! ## 背景（依赖分析结论）
//!
//! 工程内的每日/每周业务任务此前 **100% 依赖 Windows schtasks 注册**：
//! 各设置页 `/SC DAILY|WEEKLY` 注册任务名（AIWorkAssistant_DailyCheckin、
//! AIWorkAssistant_WorkBuddyCheckin_<HHMM>、AIWorkAssistant_WorkBuddyRenew、
//! AIWorkAssistant_DoubaoRenew、AIWorkAssistant_DoubaoQuotaCheck），
//! 触发时直调主 exe CLI 任务模式（`--task-run <name>`）。缺口：
//!
//! 1. schtasks 未注册 / 注册失败（如权限不足 Access Denied）时，应用开着
//!    也不会跑任何每日任务；
//! 2. 积分余额快照（Trae `credits_daily.json` / WorkBuddy
//!    `workbuddy_credits_history.json`）此前无任何定时写入——只在打开积分页
//!    且非缓存命中时落盘，未打开应用的日子快照缺天，「近 7 日积分消耗」
//!    （快照差分口径）因此只剩昨天一格。
//!
//! ## 语义
//!
//! - 单后台线程 60s tick；每个任务有默认触发时刻（HH:MM，对齐 schtasks 典型时段）；
//! - 触发条件：`今天已过触发时刻 && 状态文件 last_run_date != 今天` → 执行；
//!   应用在触发时刻之后才启动也会补跑一次（启动补跑，等价每日一次语义）；
//! - 失败重试：仅成功才记 last_run_date；失败记 last_fail_ts + 连续失败计数
//!   （fail_streak），冷却 30 分钟起步、随连续失败指数退避 30→60→120 分钟封顶
//!  （issue #66 健壮性④：上游风控依赖故障时恒 30 分钟重试只会全天对上游连打
//!   ~28 轮，退避后收敛到 ~8 轮；成功一轮 mark_run 整体覆盖条目自然清零计数）；
//! - 所有任务实现均幂等（签到 skip-checked / 快照同日覆盖），与 schtasks
//!   重复触发不会产生重复效果；
//! - 串行执行：一轮 tick 内任务逐个跑完，WB 签到复用轮次锁与 UI 路径互斥。
//!
//! ## 状态
//!
//! `scheduler_state.json`：
//! `{ "tasks": { "<key>": { "last_run_date", "last_run_ts", "last_ok", "last_fail_ts", "last_summary" } } }`
//! 前端经 `scheduler_status` 命令查看各任务最近一次执行情况。

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::fs_utils;
use crate::state::AppState;

/// 调度任务定义（默认触发时刻为本地时间 HH:MM）
struct SchedTask {
    key: &'static str,
    name: &'static str,
    /// 默认触发时刻 HH:MM
    hhmm: &'static str,
    /// 调度配置来源："fix"=既有语义（恒开或跟随专属开关/时刻）；
    /// "credits"=看板数据同步（settings {off|hourly|daily, hhmm}）；
    /// "models"=模型同步（settings {enabled, hhmm}）
    kind: &'static str,
}

const TASKS: &[SchedTask] = &[
    // Trae 每日签到：默认 09:00，环境配置页可改（settings.trae_checkin_hhmm）；
    // Windows 计划任务（AIWorkAssistant_DailyCheckin）注册时间复用同一设置值
    SchedTask { key: "trae-checkin", name: "Trae 每日签到", hhmm: "09:00", kind: "fix" },
    // Trae JWT 定时续期（issue #27 → issue #201 P2）：kind "renew" → 每 6 小时
    //（对齐 qoder-refresh 先例）。原 daily 09:00 仅一次机会，PC 关机错过窗口或
    // 瞬态失败即整日停摆；48h 惰性窗内 6h 间隔最多 8 次触发，单次瞬态失败可自愈。
    // 轮换次数不受影响：是否真正刷新仍由 lazy_refresh_needed 门控（每 tick 全量
    // 判定，未到期即空转）。开关（settings.jwt_renew_enabled）与时刻设置
    //（jwt_renew_hhmm）保留兼容：开关仍生效；hhmm 不再参与判定（EveryHours 模式）
    SchedTask { key: "trae-renew", name: "Trae JWT 定时续期", hhmm: "09:00", kind: "renew" },
    SchedTask { key: "wb-checkin", name: "WorkBuddy 每日签到", hhmm: "09:10", kind: "fix" },
    // WorkBuddy 每日成长（任务配置页）：默认 09:00 可改（settings.wb_growth_hhmm）；
    // 成长三开关驱动（旅行/盲盒/任务），全关时空轮无副作用
    SchedTask { key: "wb-growth", name: "WorkBuddy 每日成长", hhmm: "09:00", kind: "fix" },
    // F-09 兜底续期：lazy 24h（到期前 24h 内才真正刷新），每天跑一次是安全超集
    SchedTask { key: "wb-renew", name: "WorkBuddy token 兜底续期", hhmm: "10:30", kind: "fix" },
    SchedTask { key: "doubao-keepalive", name: "豆包会话每日续期", hhmm: "09:20", kind: "fix" },
    SchedTask { key: "doubao-quota", name: "豆包会员额度每日巡检", hhmm: "09:30", kind: "fix" },
    // 豆包数据同步（2026-10-28，对齐 Trae/Buddy/Qoder 积分同步五模式）：额度巡检
    // run_batch（quota + detail 探针）→ 池回写；页面全部读本地池，不再每次打开都
    // 依赖远端/重扫。默认 every_hours 每 2 小时（settings.doubao_sync_mode/hours/hhmm，
    // 环境配置-任务配置可改）
    SchedTask { key: "doubao-sync", name: "豆包额度数据同步", hhmm: "23:50", kind: "credits" },
    // 豆包每日签到（landing/checkin）：默认 09:15 错峰 quota 09:30，环境配置页可改
    //（settings.doubao_checkin_hhmm）；结果按日落库（doubao_checkin_results）
    SchedTask { key: "doubao-checkin", name: "豆包每日签到", hhmm: "09:15", kind: "fix" },
    // F-80 Qoder 每日签到：默认 10:15 单次覆盖「0 点签到」与「10:00 登录奖励」双活动
    //（§2.2 调度设计结论；settings.qoder_checkin_hhmm 可改，任务配置页）
    SchedTask { key: "qoder-checkin", name: "Qoder 每日签到", hhmm: "10:15", kind: "fix" },
    // CodeArts 每日签到（华为云码道，积分制套餐用户每日最高 1000 积分）：
    // 默认 10:15（与 codearts_settings.checkin_hhmm 默认一致，settings 可改错峰）
    SchedTask { key: "codearts-checkin", name: "CodeArts 每日签到", hhmm: "10:15", kind: "fix" },
    // CodeArts 积分数据同步：每日 23:40 落快照（与 Trae/Qoder 同款 credits 模式）
    SchedTask { key: "codearts-credits-snapshot", name: "CodeArts 积分数据同步", hhmm: "23:40", kind: "credits" },
    // CodeArts 官方用量数据同步（每日拉官网 SyncUserDailyIndicators 明细落库，积分看板
    // 官方源 tab 数据源）：默认 daily 23:50 错峰积分快照 23:40；模式/时刻由
    // codearts_settings.usage_sync_mode/usage_sync_hhmm 独立维护（环境配置页任务配置）
    SchedTask { key: "codearts-usage-sync", name: "CodeArts 官方用量数据同步", hhmm: "23:50", kind: "credits" },
    // Buddy 国际版每日签到（阶段 3b，§4.5 补篇，用户口径改名）：主路径「活动探测 →
    // Daily check-in 领取」秒级完成，探测失败/活动未开放时回落网页会话 + 沙箱 ACP
    // 跑完一轮 → 服务端自动入账 30/50 积分；默认 09:20 可改
    //（settings.buddy_ai_checkin_hhmm）；开关独立（buddy_ai_checkin_enabled，默认关）
    SchedTask { key: "buddy-ai-checkin", name: "Buddy 国际版每日签到", hhmm: "09:20", kind: "fix" },
    // Buddy 国际版凭证兜底续期（2026-10-16 六页对齐批 3，对齐国内 wb-renew）：
    // lazy 48h——AT 到期前 48h 内才真正刷新；开关独立（默认开，环境配置页可关）
    SchedTask { key: "buddy-ai-renew", name: "Buddy 国际版凭证兜底续期", hhmm: "10:35", kind: "fix" },
    // Buddy 国际版积分数据同步（对齐国内看板同步口径）：get-user-resource 全池
    // 取数 → 池三键回写 + 当日快照落库（趋势曲线数据源）；五模式可配
    //（off/hourly/every_hours/every_days/daily，settings.buddy_ai_credits_sync_mode，
    // daily 时刻默认 23:45 错峰）
    SchedTask { key: "buddy-ai-credits-sync", name: "Buddy 国际版积分数据同步", hhmm: "23:45", kind: "credits" },
    // 看板数据同步（原快照任务升级为可配置频率：每日 HH:MM / 每小时 / 关闭）：
    // wb 侧含积分 fresh 拉取+池回写+快照、Token 统计重扫与官方用量刷新；
    // 排到晚間接近日末，差分口径最准；此前无定时写入是近 7 日消耗缺天的根因
    SchedTask { key: "wb-credits-snapshot", name: "WorkBuddy 积分与 Token 数据同步", hhmm: "23:30", kind: "credits" },
    SchedTask { key: "trae-credits-snapshot", name: "Trae 积分数据同步", hhmm: "23:40", kind: "credits" },
    // Trae 消耗明细同步（issue #61）：usage_history 此前只有前端点「更新消耗明细」才拉，
    // 页面常驻时快照停留在最后打开时刻。跟随 trae_credits_sync_mode 频率；daily 模式用
    // 内置 23:50（不与积分同步共占配置时刻，天然错峰 10 分钟）
    SchedTask { key: "trae-usage-sync", name: "Trae 消耗明细同步", hhmm: "23:50", kind: "credits" },
    // F-80 Qoder 积分数据同步：与 Buddy/Trae 同款四模式（off/hourly/daily/every_hours，
    // settings.qoder_credits_sync_mode；daily 时刻可改，默认 23:40；mode 缺失时 state 按旧 enabled 派生）
    SchedTask { key: "qoder-credits-snapshot", name: "Qoder 积分数据同步", hhmm: "23:40", kind: "credits" },
    // F-80 Qoder 凭证兜底刷新（kind "refresh" → EveryHours(间隔可配)；hhmm 不参与判定）。
    // 空池空转；开关/间隔独立（settings.qoder_token_renew_enabled /
    // qoder_token_renew_interval_hours，默认开/6h，环境配置页可改）
    SchedTask { key: "qoder-refresh", name: "Qoder 凭证定时刷新", hhmm: "06:00", kind: "refresh" },
    // CodeArts OAuth 凭证 6h 兜底刷新（kind "refresh" → EveryHours(6)；hhmm 不参与判定）：
    // 提前 7h 窗口续期，跨进程锁防 refresh_token 争抢（STS5.1806 事故根因）
    SchedTask { key: "codearts-refresh", name: "CodeArts 凭证定时刷新", hhmm: "06:10", kind: "refresh" },
    // Qoder 会话流水定时合并（kind "compact" → EveryHours(6)；hhmm 不参与判定）：
    // 每 6 小时把「7 天前」的请求级流水按 (date, uid, preview) 合并为单行
    // （幂等自愈，积分/token 合计不变；历史行 session_id 为随机值，按 preview
    // 归并才对旧行生效）。展示层另有读时聚合（qoder_sessions_query 两遍归并），
    // 本任务只负责压缩历史行体积；开关独立（settings.qoder_sessions_compact_enabled，
    // 默认开，环境配置页可改）
    SchedTask { key: "qoder-sessions-compact", name: "Qoder 会话流水定时合并", hhmm: "04:30", kind: "compact" },
    // 模型同步（每日 HH:MM，默认开；无账号时静默跳过不计失败，对齐 models-sync 惯例）
    SchedTask { key: "trae-models-sync", name: "Trae 模型列表同步", hhmm: "05:40", kind: "models" },
    SchedTask { key: "wb-catalog-sync", name: "WorkBuddy 模型目录同步", hhmm: "05:45", kind: "models" },
    // Qoder 模型目录同步（p3-3 收尾）：真 COSY 签名拉 model/list → adopt_remote
    // 替换 CN 区缓存；开关/时刻独立（settings.qoder_catalog_sync_enabled /
    // qoder_catalog_sync_hhmm，均默认开，环境配置页可改；空池/无凭证静默跳过不计失败）
    SchedTask { key: "qoder-catalog-sync", name: "Qoder 模型目录同步", hhmm: "05:50", kind: "models" },
    // Buddy 国际版模型目录同步（2026-10-16）：/v3/config 直连拉取（动态目录替换，
    // 与 API 服务启动挂点互补）；开关/时刻独立（默认开，05:55 错峰）
    SchedTask { key: "buddy-ai-catalog-sync", name: "Buddy 国际版模型目录同步", hhmm: "05:55", kind: "models" },
    // CodeArts 模型目录同步：签名 GET /v1/model/builtin → 原子替换 kv 缓存；
    // 默认开（无账号时内部静默跳过），05:58 错峰 Buddy 国际版
    SchedTask { key: "codearts-catalog-sync", name: "CodeArts 模型目录同步", hhmm: "05:58", kind: "models" },
];

/// 启动调度线程（main.rs setup 调用；启动 90s 后首跑，避开启动高峰）
pub fn start(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(90));
        // 审查 #14：buddy-ai 打卡逐账号连击内存态——跨 tick 存活于调度线程，
        // 只在调度线程访问（单线程串行 tick），无需加锁
        let mut buddy_acct_streaks = BuddyAiAcctFailStreaks::default();
        loop {
            let st = app.state::<AppState>();
            tick(&app, &st, &mut buddy_acct_streaks);
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    });
}

/// 失败重试冷却基数：失败后按连续失败次数指数退避（30 分钟起步 ×2 封顶 120 分钟）
const RETRY_COOLDOWN_MS: i64 = 30 * 60_000;
/// 单轮 tick 内多个到期任务（典型为启动补跑积压）之间的错峰间隔（issue #84 C1）：
/// 重任务（快照/用量同步）背靠背连跑会形成分钟级 CPU 爆发（实测 103s），任务间
/// 睡眠错开峰值，给系统留出处理其他负载的余量。
const TICK_STAGGER_SECS: u64 = 30;
/// 夜间重任务窗口（23:30–23:55）的错峰间隔：该窗口集中了 7 个重任务（WB 积分/
/// CodeArts/Qoder/Trae/buddy-ai/Trae 明细/CodeArts 用量），单任务实测 30–40s，
/// 默认 30s 错峰不足以把它们真正拉开，多个任务仍会重叠在单连接 SQLite 上。
/// 120s 让相邻任务基本串行完成（含大键读写），避开与前端 3s 轮询命令的争用。
const NIGHT_STAGGER_SECS: u64 = 120;

/// 按当前 HH:MM 选择错峰间隔（夜间重任务窗口用更大值）
fn stagger_secs(now_hm: &str) -> u64 {
    if now_hm >= "23:30" && now_hm < "23:55" {
        NIGHT_STAGGER_SECS
    } else {
        TICK_STAGGER_SECS
    }
}
/// hourly 模式节流：距上次成功执行 ≥1h 才再跑（失败走退避冷却，不受此门限制）
const HOURLY_INTERVAL_MS: i64 = 60 * 60_000;
/// CodeArts 凭证续期（codearts-refresh）间隔上限（issue #236）：1..=6h，默认 1h
/// ——STS 有效期约 2h，间隔必须 ≤6h（lazy 窗口 7h > 间隔才保证任一 tick 必命中）
const REFRESH_INTERVAL_HOURS: i64 = 6;
/// qoder-refresh 档位（默认 6 小时）说明：客户端 token 惰性窗 7h，间隔 ≤7h 即可
/// 确保过期令牌在窗口内被续上；真实缺省值在 models.rs serde default
/// （settings.qoder_token_renew_interval_hours，环境配置页可改 1~24h）
/// qoder-sessions-compact 档位：每 6 小时合并一次「当天之前」的会话流水
/// （当天数据由查询层读时聚合即时呈现，无等待诉求）
const COMPACT_INTERVAL_HOURS: i64 = 6;
/// trae-jwt-renew 档位（issue #201 P2，固定 6 小时）：hhmm 不参与判定；真实刷新
/// 仍由 lazy_refresh_needed 门控，轮换频率不因调度加密而增加（main 3.9.4 口径；
/// mac 侧 qoder-refresh 保留环境配置页可配间隔，两个任务互不共用常量）
const RENEW_INTERVAL_HOURS: i64 = 6;
/// 审查修复（第6项；#14 起按账号粒度累计）：buddy-ai 打卡单账号连续失败轮数暂停
/// 阈值——失效凭证（封禁/会话失效/refresh 永久拒绝）触发的账号失败不可自愈
///（T7/BL-5「401 可自愈」只覆盖凭证类瞬时失效），全天 30min 冷却重试 + 每日首败
/// 通知是纯噪声；单账号连击达阈值当日暂停，次日自动重置
const BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT: i64 = 3;
/// 审查 #16：buddy-ai-renew 全败轮连击当日暂停阈值（与打卡 LIMIT 同值）。
/// Intl 刷新失败有意不标 needs_relogin（防误杀真实凭证），永久失效账号会每日 +
/// 每 30 分钟重试——调度侧熔断：连续 3 轮全败当日暂停，次日自动恢复
const BUDDY_AI_RENEW_FAIL_STREAK_LIMIT: i64 = 3;
/// trae 签到瞬时冷却补打的连续轮上限（M2 收窄的空转封顶）：瞬时冷却 ≤10min 自愈，
/// 本应下一 tick 补打；但非自愈型瞬时错误（如服务端对该账号恒回业务错误码）会
/// 冷却→到期→再失败循环——无上限时全天逐 tick 重跑整轮（健康账号每轮预检
/// status_check，~1440 轮/天），比旧 Err 退避链（~8-28 轮/天）放大两个数量级。
/// 连续达上限（≈一个完整自愈窗口 ×2）按当日完成处理，回归退避链
const TRANSIENT_SKIP_ROUND_CAP: u32 = 10;

/// 瞬时冷却补打连续轮计数表（进程内记忆，调度线程单线程访问）。**模块级单例**：
/// bump/reset 两函数必须共用同一张表（审查教训——函数局部 static 是彼此独立的
/// 实例，写者与读者各持一张表则计数永远失效）
fn transient_skip_streaks(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, u32>> {
    static STREAKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, u32>>,
    > = std::sync::OnceLock::new();
    STREAKS.get_or_init(|| std::sync::Mutex::new(Default::default()))
}

fn transient_skip_streak_bump(task_key: &str) -> u32 {
    let mut m = transient_skip_streaks().lock().unwrap_or_else(|e| e.into_inner());
    let n = m.entry(task_key.to_string()).or_insert(0);
    *n += 1;
    *n
}

fn transient_skip_streak_reset(task_key: &str) {
    transient_skip_streaks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(task_key);
}

/// 单任务的生效调度计划：Skip=关闭；Daily=每日 HH:MM（到点+当日未跑，启动补跑）；
/// Hourly=每小时（距上次成功执行 ≥1h，无记录=首次立即跑）；
/// EveryHours(h)=每 h 小时（距上次成功执行 ≥h·1h，无记录=首次立即跑）；
/// EveryDays(d)=每 d 天（距上次成功执行 ≥d·24h，无记录=首次立即跑）
enum SchedPlan {
    Skip,
    Daily(String),
    Hourly,
    EveryHours(i64),
    EveryDays(i64),
}

/// credits 类任务的同步模式（空/未知值按各平台默认处理——every_hours 每2小时
/// （issue #82 会话明细定时落盘），state::settings 已归一空值，此处兜底未知值）
fn credits_sync_mode(st: &AppState, key: &str) -> String {
    // CodeArts 官方用量同步：模式存 codearts_settings（off/hourly/every_hours/daily）；
    // 独立 early-return（local String 无法以 &str 并入下方 match），非法值归一 every_hours
    if key == "codearts-usage-sync" {
        let m = crate::commands::codearts::load_settings(st).usage_sync_mode;
        return match m.trim() {
            // 仅接受前端四档（off/hourly/every_hours/daily）——every_days 无配套
            // 间隔配置（credits_sync_days 未列本任务），接受会落 EveryDays(1)
            // 语义漂移（随机时刻、忽略 usage_sync_hhmm）
            "off" | "hourly" | "daily" | "every_hours" => m.trim().to_string(),
            _ => "every_hours".to_string(),
        };
    }
    // CodeArts 积分快照：恒每日（该平台无 hourly/every_hours 档位，23:40 恒开，
    // 见 run_codearts_credits_snapshot 注释）；走下方 match 会被 Trae 的
    // trae_credits_sync_mode 误吞，独立 early-return 兜底。
    if key == "codearts-credits-snapshot" {
        return "daily".to_string();
    }
    let s = st.settings();
    let raw = match key {
        "wb-credits-snapshot" => s.wb_credits_sync_mode.as_str(),
        "qoder-credits-snapshot" => s.qoder_credits_sync_mode.as_str(),
        "buddy-ai-credits-sync" => s.buddy_ai_credits_sync_mode.as_str(),
        "doubao-sync" => s.doubao_sync_mode.as_str(),
        _ => s.trae_credits_sync_mode.as_str(),
    };
    match raw.trim() {
        "off" | "hourly" | "daily" | "every_hours" | "every_days" => raw.trim().to_string(),
        _ => "every_hours".to_string(),
    }
}

/// credits 类任务 every_hours 模式的间隔小时数：非法/越界回退 2（1..=24）
fn credits_sync_hours(st: &AppState, key: &str) -> i64 {
    // CodeArts 官方用量同步：codearts_settings 无独立间隔字段（前端固定「每 2 小时」），
    // 必须显式固定为 2——落 default 分支会误读 Trae 的 trae_credits_sync_hours，
    // 用户改 Trae 间隔会把 CodeArts 用量同步静默拖慢
    if key == "codearts-usage-sync" {
        return 2;
    }
    let s = st.settings();
    let raw = match key {
        "wb-credits-snapshot" => s.wb_credits_sync_hours.as_str(),
        "qoder-credits-snapshot" => s.qoder_credits_sync_hours.as_str(),
        "buddy-ai-credits-sync" => s.buddy_ai_credits_sync_hours.as_str(),
        "doubao-sync" => s.doubao_sync_hours.as_str(),
        _ => s.trae_credits_sync_hours.as_str(),
    };
    raw.trim().parse::<i64>().unwrap_or(2).clamp(1, 24)
}

/// credits 类任务 every_days 模式的间隔天数：非法/越界回退 1（1..=30）
/// （当前仅 buddy-ai-credits-sync 提供 every_days 档；其余平台按需扩展）
fn credits_sync_days(st: &AppState, key: &str) -> i64 {
    let s = st.settings();
    let raw = match key {
        "buddy-ai-credits-sync" => s.buddy_ai_credits_sync_days.as_str(),
        _ => "",
    };
    raw.trim().parse::<i64>().unwrap_or(1).clamp(1, 30)
}

/// 单任务调度计划：合并启用判定与模式/时刻解析（tick 与 scheduler_status 共用）
fn sched_plan(st: &AppState, t: &SchedTask) -> SchedPlan {
    if !enabled(st, t.key) {
        return SchedPlan::Skip;
    }
    match t.kind {
        // 看板数据同步：按模式分档——hourly 每小时节流 / every_hours 每 N 小时节流
        // （N 可手工设置，默认 2）/ daily 按每日时刻。非法值不会到达此分支：
        // credits_sync_mode 已把空/未知值归一为 every_hours（state 缺省经
        // fallback 回填，Trae/Buddy/Qoder 三池口径一致，恒 every_hours 兜底）
        "credits" => match credits_sync_mode(st, t.key).as_str() {
            "hourly" => SchedPlan::Hourly,
            "every_hours" => SchedPlan::EveryHours(credits_sync_hours(st, t.key)),
            "every_days" => SchedPlan::EveryDays(credits_sync_days(st, t.key)),
            _ => SchedPlan::Daily(effective_hhmm(st, t)),
        },
        // Qoder 凭证兜底刷新（mac 保留可配）：每 N 小时（间隔
        // settings.qoder_token_renew_interval_hours 可配，环境配置页；
        // state 加载已 clamp 1~24，此处 max(1) 兜底防越界值直达）。
        // CodeArts 凭证续期走独立分支（issue #236 可配 1..=6h，STS 寿命约束）
        "refresh" if t.key == "codearts-refresh" => {
            // CodeArts 续期间隔可配（issue #236）：codearts_settings.token_renew_interval_hours
            // （1..=6，默认 1h——STS 有效期约 2h，6h 间隔长于凭据寿命）。间隔必须 ≤6h
            // （lazy 窗口 7h > 间隔才保证任一 tick 必命中）；非法值 clamp 回 1..=6
            let hours = crate::commands::codearts::load_settings(st)
                .token_renew_interval_hours
                .clamp(1, REFRESH_INTERVAL_HOURS);
            SchedPlan::EveryHours(hours)
        }
        "refresh" => {
            let hours = (st.settings().qoder_token_renew_interval_hours.max(1)) as i64;
            SchedPlan::EveryHours(hours)
        }
        // Trae JWT 续期（issue #201 P2）：固定每 6 小时（hhmm 不参与判定；开关 settings.jwt_renew_enabled）；
        // 真实刷新仍由 lazy_refresh_needed 门控，轮换频率不因调度加密而增加
        "renew" => SchedPlan::EveryHours(RENEW_INTERVAL_HOURS),
        // Qoder 会话流水合并：固定每 6 小时（hhmm 不参与判定；开关 settings.qoder_sessions_compact_enabled）
        "compact" => SchedPlan::EveryHours(COMPACT_INTERVAL_HOURS),
        _ => SchedPlan::Daily(effective_hhmm(st, t)),
    }
}

/// 看板数据任务 → 平台 key 映射（emit `board-data-synced` 载荷，前端 Dashboard
/// 按 platform 匹配后才静默重读缓存；issue #61 前端联动侧）
fn board_platform(key: &str) -> Option<&'static str> {
    match key {
        "wb-credits-snapshot" => Some("buddy"),
        "trae-credits-snapshot" | "trae-usage-sync" => Some("trae"),
        // F-80 Qoder 看板与 trae/buddy 同款联动：快照任务写入 qoder_credits_cache
        // 与当日历史后，常驻页面需静默重读（审查修复：此前缺映射致 Qoder 看板滞后）
        "qoder-credits-snapshot" => Some("qoder"),
        // T3 审查修复：buddy-ai 积分同步任务写入 buddy_ai_credits_cache 与池快照
        // 后，BuddyAi 看板同款联动（此前缺映射致看板数据滞后到下次手动刷新）
        "buddy-ai-credits-sync" => Some("buddy-ai"),
        // CodeArts 官方用量同步落库后积分看板（官方源 tab）静默重读
        "codearts-usage-sync" => Some("codearts"),
        // CodeArts 积分快照同款联动：每日 23:40 快照落库后常开的 CodeArts 积分
        // 看板静默重读（此前缺映射，看板滞后到手动刷新——与 usage-sync 同属遗漏）
        "codearts-credits-snapshot" => Some("codearts"),
        _ => None,
    }
}

/// 单轮 tick：按各任务生效调度计划检查触发条件 → 执行
/// （AppHandle 仅用于看板数据同步成功后的前端事件联动，任务执行本身不依赖）
/// `buddy_acct_streaks`：buddy-ai 打卡逐账号连击内存态（审查 #14，调度线程独占）
fn tick(
    app: &AppHandle,
    st: &AppState,
    buddy_acct_streaks: &mut BuddyAiAcctFailStreaks,
) {
    let now = chrono::Local::now();
    let today = now.format("%Y-%m-%d").to_string();
    let now_hm = now.format("%H:%M").to_string();
    // 网关运行态句柄（main.rs manage；积分类任务运行中回写池快照用，issue #67）
    let api_runtime = app
        .state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    let mut ran_this_tick: usize = 0;
    for t in TASKS {
        // 触发判定（trigger 用于日志展示：「每日 HH:MM」/「每小时」/「每N小时」）
        let trigger = match sched_plan(st, t) {
            // issue #220 P1：wb-checkin 关闭（auto_checkin=false）不再完全静默——
            // 状态文件落一行「未开启自动签到，已跳过」摘要；不写 last_run_date，
            // 当日中途开启后到点仍会补跑。其余任务关闭属正常态，保持静默
            SchedPlan::Skip => {
                if t.key == "wb-checkin" {
                    mark_skip_note(st, t.key, "未开启自动签到，已跳过");
                }
                continue;
            }
            SchedPlan::Daily(hhmm) => {
                // 随机签到模式（tasks/random_checkin.rs）：触发判定下沉到任务分支
                //（每账号当日随机时刻逐个到期，HH:MM 不作门槛；last_run_date 仅在
                // 全部账号终态 mark_run 后用于关闭当日——中间轮次不 mark_run，
                // last_run_date 保持旧值，后续 tick 可继续处理后续时段账号）
                if crate::tasks::random_checkin::random_enabled(st, t.key) {
                    if last_run_date(st, t.key).as_deref() == Some(today.as_str()) {
                        continue;
                    }
                    "随机签到".to_string()
                } else {
                    if last_run_date(st, t.key).as_deref() == Some(today.as_str()) {
                        continue;
                    }
                    // HH:MM 零填充，字符串比较即时间序
                    if now_hm.as_str() < hhmm.as_str() {
                        continue;
                    }
                    format!("每日 {hhmm}")
                }
            }
            SchedPlan::Hourly => {
                if let Some(ts) = last_run_ts(st, t.key) {
                    if chrono::Utc::now().timestamp_millis() - ts < HOURLY_INTERVAL_MS {
                        continue;
                    }
                }
                "每小时".to_string()
            }
            SchedPlan::EveryHours(hours) => {
                if let Some(ts) = last_run_ts(st, t.key) {
                    if chrono::Utc::now().timestamp_millis() - ts < hours * HOURLY_INTERVAL_MS {
                        continue;
                    }
                }
                format!("每{hours}小时")
            }
            SchedPlan::EveryDays(days) => {
                if let Some(ts) = last_run_ts(st, t.key) {
                    if chrono::Utc::now().timestamp_millis() - ts < days * 24 * HOURLY_INTERVAL_MS {
                        continue;
                    }
                }
                format!("每{days}天")
            }
        };
        // 失败冷却：退避窗口内静默等待重试，不重复执行也不刷日志
        if let Some(ts) = last_fail_ts(st, t.key) {
            if chrono::Utc::now().timestamp_millis() - ts < fail_cooldown_ms(st, t.key) {
                continue;
            }
        }
        // 错峰（issue #84 C1）：本轮此前已有任务执行（典型为启动补跑积压的多个到期
        // 任务单 tick 连跑，实测 103s CPU 爆发），先隔一个间隔再跑下一个。睡眠只
        // 发生在后台调度线程自身；触发判定用的 now_hm 取自 tick 起点，「已过 HH:MM」
        // 语义不受影响，仅执行时刻顺延。
        // 夜间重任务窗口加大错峰：23:30–23:55 是全天唯一把 7 个重任务（WB 积分/
        // CodeArts/Qoder/Trae/buddy-ai/Trae 明细/CodeArts 用量）叠在 20 分钟内的
        // 时段，单任务实测 30–40s，默认 30s 错峰不够——多个任务仍会重叠在单连接
        // SQLite 上，与前端 3s 轮询命令争用。此窗口内改用 NIGHT_STAGGER_SECS。
        if ran_this_tick > 0 {
            std::thread::sleep(std::time::Duration::from_secs(stagger_secs(&now_hm)));
        }
        ran_this_tick += 1;
        let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_task(t.key, st, Some(api_runtime.inner()), buddy_acct_streaks, Some(app))
        })) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("任务线程 panic（已捕获，不影响后续调度）".to_string()),
        };
        match outcome {
            Ok(v) => {
                let summary = summarize(&v, t.key);
                // skipped_busy（审查修复：qoder-checkin 轮次锁被 UI 路径持有的幂等跳过）
                // 与 skipped_empty_pool（审查 #15：buddy-ai 空池空轮）不 mark_run——
                // 跳过≠完成，mark_run 会固化「当日已跑」关闭当日重试链，UI 轮次的
                // 失败账号将失去当日调度兜底；空池空轮记账则会让当日新增账号失去
                // 调度补打。skipped_busy 落日志（低频、值得留痕）；空轮纯静默
                //（池空期间每 tick 触发，落日志会刷屏，对齐「空池静默空转」定调）
                //
                // 其余普通 skipped（含豆包额度巡检/保活、各池目录/快照/流水同步
                // 任务空池 `{"ok":true,"skipped":"无 X 账号"}`，issue #147 口径）走
                // mark_run + 落日志——有意取舍（定调）：这类任务无奖励属性、空池
                // 空转无收益，mark_run 关闭当日重复触发可防空转；当日新增账号次日
                // 生效可接受（需即刻巡检可手动触发）。奖励型签到任务豁免
                //（漏跑=丢收益）：buddy-ai 每日活跃打卡、豆包/trae/wb/qoder 每日
                // 签到空池改打 skipped_empty_pool，当日导入账号后下一 tick 正常
                // 补打。新增空池任务若同属「漏跑=丢收益」语义，须同款豁免
                // 随机签到仍有账号未到随机时刻：不 mark_run（后续 tick 继续）、
                // 静默（每日随机模式会持续数小时，落日志会刷屏）。本轮已真实执行
                // 到期子集（有效工作轮）——连击复位。分支必须先于 busy 判定（审查
                // 修复 M：豆包/buddy-ai 的轮内 skipped_busy 与调度器事后追加的
                // skipped_pending_random 会落在同一载荷，若 busy 先命中，长持锁
                // 连续达封顶时 mark_run 会丢失未到期账号的当日补打）。
                // 代价声明（第六轮复核；2026-12 合并审查 Low 复核修正）：pending+busy
                // 混合形态下 busy 封顶不生效且无 busy 日志——trae 臂 pending 在场即
                // 有 due 子集真实执行（非空转）；豆包/codearts 的 busy 是轮内锁
                //（run_batch/run_checkin_round 返回带 skipped_busy 的 done，attach
                // 在其后追加 pending 键），此形态下 due 子集未真实执行、busy 封顶不
                // 积累。可接受依据：busy 为短暂时锁，非自愈长持锁形态未观测到；
                // 封顶防的「零工作全天重跑」只在纯 busy 时出现
                if v.get("skipped_pending_random").is_some() {
                    transient_skip_streak_reset(t.key);
                } else if v.get("skipped_busy").is_some() {
                    // 空转封顶（审查修复，对齐 skipped_transient_cooldown 先例）：不
                    // mark_run 依赖「占用方稍后释放、下一 tick 补跑」的自愈假设；若
                    // 轮次/落库锁被活进程异常长持（wait 超时恒 Busy），无上限时全天
                    // 逐 tick 重跑整轮真实签到（每轮全账号网络请求）+ 逐 tick 刷屏
                    // 日志。连续达上限按当日完成处理，停止补打
                    let n = transient_skip_streak_bump(t.key);
                    if n >= TRANSIENT_SKIP_ROUND_CAP {
                        transient_skip_streak_reset(t.key);
                        mark_run(st, t.key, &today, &summary);
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("[调度器] {}（{}）：连续 {n} 轮锁占用未释放，按当日完成处理（停止补跑；如需排查请手动触发查看根因）", t.name, trigger),
                        );
                    } else {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("[调度器] {}（{}）：{}（不记当日已跑，稍后重试）", t.name, trigger, summary),
                        );
                    }
                // 审查修复 M2 收窄：skipped_transient_cooldown（trae-checkin 瞬时冷却
                // 账号待补打，≤10min 自愈）同样不 mark_run——跳过≠完成，mark_run 会
                // 固化「当日已跑」关闭当日重试链致冷却账号当日签到丢失；仅落日志，
                // 下一 tick 冷却到期后补打（不触发当日首败通知，无通知成本）。
                // 空转封顶（审查修复）：连续达上限按当日完成处理，防非自愈型瞬时
                // 错误全天逐 tick 重跑整轮（健康账号每轮预检）
                } else if v.get("skipped_transient_cooldown").is_some() {
                    let n = transient_skip_streak_bump(t.key);
                    if n >= TRANSIENT_SKIP_ROUND_CAP {
                        transient_skip_streak_reset(t.key);
                        mark_run(st, t.key, &today, &summary);
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("[调度器] {}（{}）：连续 {n} 轮瞬时冷却未自愈，按当日完成处理（停止补打；如需排查请手动触发查看根因）", t.name, trigger),
                        );
                    } else {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("[调度器] {}（{}）：{}（不记当日已跑，下一 tick 补打）", t.name, trigger, summary),
                        );
                    }
                } else if v.get("skipped_pending_random").is_some() {
                    // 不可达（pending 分支已前移至本链首位），保留兜底：含 pending
                    // 载荷一律不 mark_run、复位连击，防未来分支重排时回退
                    transient_skip_streak_reset(t.key);
                // 审查 #15：skipped_empty_pool（buddy-ai 打卡空轮 / 豆包续期与巡检
                // 空池或客户端缺失，本轮无账号参与）同样不 mark_run——mark_run 会写
                // last_run_date=今日，当日新增账号不再被调度（补打窗口被吞）。仅记
                // 日志；账号导入/客户端就绪后下一 tick 正常执行
                } else if v.get("skipped_empty_pool").is_none() {
                    mark_run(st, t.key, &today, &summary);
                    // 瞬时冷却补打计数复位：本轮已真实执行/记账（bump 与 cap 归零分离，
                    // cap 触发路径自行复位；此处覆盖正常 done 路径）
                    transient_skip_streak_reset(t.key);
                    fs_utils::app_log(&st.data_dir, &format!("[调度器] {}（{}）：{}", t.name, trigger, summary));
                    // 定时任务完成推送（issue #222）：默认关（notify_on_task_success）。
                    // 普通空池 skipped（无账号空转，「无 X 账号」类 summary）与 empty_pool
                    // 同义不推——审查修复 #5：避免 trivial skip 噪声耗尽渠道免费额度；
                    // 后台版推送（审查修复 #1）：四渠道 HTTP 最坏 ~40s 不阻塞调度 tick
                    // 循环（app=Some 恢复桌面通知），渠道失败静默，绝不影响调度循环
                    // 审查修复（major）：成功推送仅限奖励型任务（success_pushable 白名单，
                    // Daily 语义 mark_run 保证每任务至多 1 次/日，全开 ≤6 条/日）——
                    // 快照/续期/目录同步类恒开任务最高每 2h 一轮，全量推送每日可达
                    // 90+ 条，会在故障发生前耗尽 Server酱免费档每日 5 条额度，
                    // 失败告警反被成功侧挤占发不出去
                    // P1 审查修复：skipped 双语义放行——字符串 skipped = 整轮幂等跳过
                    // （busy/空池/暂停，无执行事实，不推送保持原口径）；数字型 skipped
                    // = 批内确定性跳过账号计数（豆包 run_batch 常规出口，本轮已真实
                    // 执行并有 success/already 落库，此前被 is_none() 恒 false 永久
                    // 抑制推送）。数字型仍要求任务在 success_pushable 白名单内，
                    // 推送频次约束不变
                    let whole_round_skipped = v
                        .get("skipped")
                        .map(|s| s.is_string())
                        .unwrap_or(false);
                    if !whole_round_skipped && success_pushable(t.key) {
                        crate::commands::workbuddy::push_notify_bg(
                            Some(app.clone()),
                            st.data_dir.clone(),
                            &format!("{} 完成", t.name),
                            &summary,
                            crate::notify::NotifyEvent::TaskSuccess,
                        );
                    }
                    // 看板数据同步成功 → 通知前端重读缓存（issue #61 前端联动：
                    // Dashboard listen 后按 platform 匹配静默 refresh(false)，零额外网络）
                    if let Some(p) = board_platform(t.key) {
                        crate::events::emit_logged(
                            app,
                            "board-data-synced",
                            json!({ "platform": p, "task": t.key }),
                            Some(&st.data_dir),
                        );
                    }
                } else {
                    // skipped_empty_pool 落空到此处：本轮已真实执行（空轮，无账号参与）
                    // ——连击复位，防与 busy 轮交错累积达封顶误关当日
                    transient_skip_streak_reset(t.key);
                }
            }
            Err(summary) => {
                // 当日首败判定（在 mark_fail 覆盖前读旧值）：上次失败不在今天 → 今天首次失败。
                // 只有当日首败才推送渠道通知，30 分钟冷却后的重试失败只落日志，
                // 避免全天故障时单任务刷 ~30 条通知（Server酱免费档每日仅 5 条）
                let first_fail_today = match last_fail_ts(st, t.key) {
                    None => true,
                    Some(ts) => {
                        let prev_date = chrono::DateTime::from_timestamp_millis(ts)
                            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string());
                        prev_date.as_deref() != Some(today.as_str())
                    }
                };
                mark_fail(st, t.key, &summary);
                // Err 路径已回归退避链（重试按 30→60→120min 冷却）——瞬时补打计数复位
                transient_skip_streak_reset(t.key);
                // 退避窗口按实际分钟数展示（连续失败 30→60→120 分钟封顶；
                // 随机签到模式固定 30 分钟不指数化，见 fail_cooldown_ms）
                let cooldown_min = (fail_cooldown_ms(st, t.key) / 60_000).max(1);
                fs_utils::app_log(&st.data_dir, &format!("[调度器] {}（{}）失败，{cooldown_min} 分钟后重试：{}", t.name, trigger, summary));
                // 调度任务失败通知（通知渠道面板）：推 Bark/Webhook/Server酱（无 AppHandle，仅渠道；
                // 渠道失败静默，绝不影响调度循环）
                if first_fail_today {
                    crate::commands::workbuddy::push_notify(
                        None,
                        &st.data_dir,
                        &format!("{} 失败", t.name),
                        &format!("{summary}（{cooldown_min} 分钟后自动重试）"),
                        crate::notify::NotifyEvent::TaskFail,
                    );
                }
            }
        }
    }
}

/// 任务生效触发时刻：trae-checkin / wb-growth / wb-checkin 跟随设置页时刻
/// （环境配置页 / 任务配置页可改），看板同步与模型同步跟随各自 settings 时刻；
/// 其余任务用内置默认；配置非法（非 HH:MM 格式）时回退默认值。
/// 注：trae-renew 已改 EveryHours(6) 调度（sched_plan 短路，不走 Daily），此处
/// 不再读取 jwt_renew_hhmm（历史配置字段保留兼容旧落盘 JSON）
fn effective_hhmm(st: &AppState, t: &SchedTask) -> String {
    let configured = match t.key {
        "trae-checkin" => Some(st.settings().trae_checkin_hhmm),
        "wb-growth" => Some(st.settings().wb_growth_hhmm),
        "wb-checkin" => Some(st.settings().wb_checkin_hhmm),
        "wb-credits-snapshot" => Some(st.settings().wb_credits_sync_hhmm),
        "trae-credits-snapshot" => Some(st.settings().trae_credits_sync_hhmm),
        "qoder-checkin" => Some(st.settings().qoder_checkin_hhmm),
        "codearts-checkin" => Some(crate::commands::codearts::load_settings(st).checkin_hhmm),
        "codearts-usage-sync" => Some(crate::commands::codearts::load_settings(st).usage_sync_hhmm),
        "buddy-ai-checkin" => Some(st.settings().buddy_ai_checkin_hhmm),
        "buddy-ai-renew" => Some(st.settings().buddy_ai_renew_hhmm),
        "buddy-ai-credits-sync" => Some(st.settings().buddy_ai_credits_sync_hhmm),
        "buddy-ai-catalog-sync" => Some(st.settings().buddy_ai_catalog_sync_hhmm),
        "qoder-credits-snapshot" => Some(st.settings().qoder_credits_sync_hhmm),
        "wb-catalog-sync" => Some(st.settings().wb_catalog_sync_hhmm),
        "trae-models-sync" => Some(st.settings().trae_models_sync_hhmm),
        "qoder-catalog-sync" => Some(st.settings().qoder_catalog_sync_hhmm),
        "codearts-catalog-sync" => Some(st.settings().codearts_catalog_sync_hhmm),
        "doubao-checkin" => Some(st.settings().doubao_checkin_hhmm),
        "doubao-sync" => Some(st.settings().doubao_sync_hhmm),
        _ => None,
    };
    let Some(v) = configured else {
        return t.hhmm.to_string();
    };
    // 合法性：严格 HH:MM（小时 00–23，分钟 00–59），非法回退内置默认
    let ok = |s: &str| match s.split_once(':') {
        Some((h, m)) => {
            h.len() == 2
                && m.len() == 2
                && h.bytes().all(|c| c.is_ascii_digit())
                && m.bytes().all(|c| c.is_ascii_digit())
                && h.parse::<u32>().map(|x| x < 24).unwrap_or(false)
                && m.parse::<u32>().map(|x| x < 60).unwrap_or(false)
        }
        None => false,
    };
    let v = v.trim();
    if ok(v) {
        v.to_string()
    } else {
        t.hhmm.to_string()
    }
}

/// 任务启用判定：快照/巡检/续期类恒开（补齐数据时序），签到类跟随各自设置开关
fn enabled(st: &AppState, key: &str) -> bool {
    match key {
        // WorkBuddy 签到跟随「启动自动补签」开关（F-55 同源设置）
        "wb-checkin" => crate::commands::workbuddy::wb_auto_checkin_enabled(st),
        // Trae JWT 定时续期（issue #27）：跟随环境配置页开关（默认开）
        "trae-renew" => st.settings().jwt_renew_enabled,
        // WorkBuddy 每日成长（任务配置页）：跟随成长调度开关（默认开）
        "wb-growth" => st.settings().wb_growth_enabled,
        // F-80 Qoder：签到跟随环境配置开关（qoder_settings.auto_checkin 默认开）
        "qoder-checkin" => crate::commands::qoder::load_settings(st).auto_checkin,
        // CodeArts：签到跟随 codearts_settings.auto_checkin（默认开）
        "codearts-checkin" => crate::commands::codearts::load_settings(st).auto_checkin,
        // CodeArts 积分快照：每日一次恒开（无独立模式开关）
        "codearts-credits-snapshot" => true,
        // CodeArts 凭证兜底续期：每 6h 惰性刷新（默认开，环境配置页任务配置可关；
        // 空池空转，永久失败落 needs_relogin）
        "codearts-refresh" => crate::commands::codearts::load_settings(st).token_renew_enabled,
        // CodeArts 官方用量数据同步：usage_sync_mode=off 即关闭（默认 daily）
        "codearts-usage-sync" => credits_sync_mode(st, key) != "off",
        // Buddy 国际版每日活跃打卡（阶段 3b）：独立开关（默认关，国际档显式开启制）
        "buddy-ai-checkin" => crate::commands::workbuddy::buddy_ai_checkin_enabled(st),
        // Buddy 国际版凭证兜底续期（2026-10-16，默认开，任务配置页可关）
        "buddy-ai-renew" => st.settings().buddy_ai_renew_enabled,
        // Qoder 凭证定时续期（环境配置页可关；默认开，每 6h 兜底刷新）
        "qoder-refresh" => st.settings().qoder_token_renew_enabled,
        // Qoder 会话流水定时合并（环境配置页可关；默认开，每日 04:30）
        "qoder-sessions-compact" => st.settings().qoder_sessions_compact_enabled,
        // 豆包会话每日续期（issue #147）：环境配置页可关（默认开）
        "doubao-keepalive" => st.settings().doubao_keepalive_enabled,
        // 豆包会员额度每日巡检（issue #147）：环境配置页可关（默认开）
        "doubao-quota" => st.settings().doubao_quota_enabled,
        // 豆包每日签到：环境配置页可关（默认开）
        "doubao-checkin" => st.settings().doubao_checkin_enabled,
        // Trae 每日签到：环境配置页可关（issue #255，默认开；CLI 计划任务同款判定）
        "trae-checkin" => st.settings().trae_checkin_enabled,
        // 看板数据同步（积分/Token/消耗明细）：mode=off 即关闭（其余模式均视为启用；
        // buddy-ai 旧 enabled 布尔已由 state 归一化派生进 mode）
        "wb-credits-snapshot" | "trae-credits-snapshot" | "trae-usage-sync" | "qoder-credits-snapshot"
        | "buddy-ai-credits-sync" | "doubao-sync" => {
            credits_sync_mode(st, key) != "off"
        }
        // 模型同步开关（默认开；无账号时任务内部静默跳过不计失败）
        "wb-catalog-sync" => st.settings().wb_catalog_sync_enabled,
        "buddy-ai-catalog-sync" => st.settings().buddy_ai_catalog_sync_enabled,
        "trae-models-sync" => st.settings().trae_models_sync_enabled,
        "qoder-catalog-sync" => st.settings().qoder_catalog_sync_enabled,
        // CodeArts 模型目录同步（CodeArts 资源调度页可改；空池内部静默跳过）
        "codearts-catalog-sync" => st.settings().codearts_catalog_sync_enabled,
        // 其余任务幂等且低风险，恒开（Trae 签到 run_round 自带状态核验）
        _ => true,
    }
}

/// 执行单个任务（复用 CLI 任务同款实现，进度静默、结果汇总落日志）。
/// `runtime`：GUI 进程内的网关运行态句柄（tick 经 AppHandle 取得），
/// 供积分类任务运行中回写池快照（issue #67）；CLI 侧传 None。
/// `buddy_acct_streaks`：buddy-ai 打卡逐账号连击内存态（审查 #14，仅调度线程读写）
/// `app`：GUI 进程 AppHandle（issue #134 方案1：wb-checkin/wb-growth 后台轮次
/// 同步转发 wb-checkin-progress 事件，前端运行态可见）；测试传 None
fn run_task(
    key: &str,
    st: &AppState,
    runtime: Option<&std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    buddy_acct_streaks: &mut BuddyAiAcctFailStreaks,
    app: Option<&AppHandle>,
) -> Result<Value, String> {
    match key {
        // Trae 每日签到：与 `--task-run checkin` 同款（vault 全账号单轮，状态核验幂等）。
        // 审查 P2：存在可重试失败时返 Err，交调度器 30 分钟冷却重试（对齐 qoder-checkin）；
        // 永久/当日不可恢复失败从重试判定剔除——否则全天 ~28 轮无效重试 + 当日首败误报
        //（口径对齐 UI 重试筛选：未配置 jwt（历史口径 message 匹配）+ SessionDead=401 吊销 /
        //  AuthRejected=服务端拒绝认证（issue #128）/ DeviceSigned=设备当日去重）
        "trae-checkin" => {
            let accounts = crate::vault::load_accounts(st);
            // 奖励型签到空池豁免（审查修复，对齐 doubao/buddy-ai 口径）：签到漏跑
            // =丢积分，mark_run 固化「当日已跑」会让当日导入账号失去调度补打——
            // 空池提前返回 skipped_empty_pool，tick 不 mark_run、下一 tick 补打
            if accounts.accounts.is_empty() {
                return Ok(json!({ "ok": true, "skipped": "无 Trae 账号", "skipped_empty_pool": true }));
            }
            // 随机签到模式（tasks/random_checkin.rs）：按「已到期 && 今日未终态」过滤
            // 账号后只跑到期子集（无到期账号不进入轮次，留待后续 tick）
            let mut round_accounts: Vec<crate::models::RawAccount> = accounts.accounts.clone();
            let mut random_pending = 0usize;
            if crate::tasks::random_checkin::random_enabled(st, "trae-checkin") {
                let uids: Vec<String> = accounts
                    .accounts
                    .iter()
                    .map(|a| a.user_id.clone().unwrap_or_default())
                    .filter(|s| !s.is_empty())
                    .collect();
                // 全空 user_id（异常导入形态）改跳过（审查修复）：此前 fail-open
                // 全量轮次——空 uid 账号在结果表永不落行（record_today 过滤空 uid）、
                // 无终态可判，午夜后首个 tick 整池真实签到且零日志。跳过本轮 + 补
                // skipped_empty_pool 豁免键：tick 静默不 mark_run（不误报「每日签到
                // 完成」）、每 60s 重试，当日修复导入即恢复（与空池豁免
                // 「漏跑=丢收益」口径一致）
                if uids.is_empty() {
                    log_empty_uid_defect_daily(
                        st,
                        &format!(
                            "Trae 随机签到: {} 个账号 user_id 全空（结果表无法跟踪），随机模式跳过；请检查账号导入",
                            accounts.accounts.len()
                        ),
                    );
                    return Ok(json!({
                        "ok": true,
                        "skipped": "Trae 账号 user_id 全空（导入数据缺陷），本轮跳过",
                        "skipped_empty_pool": true,
                    }));
                }
                {
                    let plan = crate::tasks::random_checkin::filter_due(
                        st,
                        crate::tasks::random_checkin::PLAT_TRAE,
                        &uids,
                        true,
                    );
                    if plan.due.is_empty() {
                        return Ok(crate::tasks::random_checkin::skip_payload("Trae", &plan, plan.pending_cooldown));
                    }
                    random_pending = plan.pending;
                    // 审查修复（M）：混合形态（部分账号 user_id 为空）下空 uid 账号被
                    // retain 剔除且结果表永不落行——随机模式全天不会签它们且此前无
                    // 任何痕迹。落日志说明（按日去重，审查修复：每 tick 刷屏），便于
                    // 发现导入数据缺陷
                    let empty_uid = accounts
                        .accounts
                        .iter()
                        .filter(|a| a.user_id.as_deref().map(str::is_empty).unwrap_or(true))
                        .count();
                    if empty_uid > 0 {
                        log_empty_uid_defect_daily(
                            st,
                            &format!("Trae 随机签到: {empty_uid} 个账号 user_id 为空（结果表无法跟踪），随机模式跳过；请检查账号导入"),
                        );
                    }
                    let due: std::collections::HashSet<&str> =
                        plan.due.iter().map(String::as_str).collect();
                    round_accounts.retain(|a| due.contains(a.user_id.as_deref().unwrap_or("")));
                }
            }
            let retry = st.settings().retry.max(0) as u32;
            // 审查修复 M2：调度轮跳过冷却中账号（until > now）——冷却账号每轮真实
            // 请求只会再失败再冷却，对齐 UI 签到路径「冷却中跳过」口径。
            // M2 收窄（审查修复）：按冷却类型分流——仅长/永久冷却（SessionDead 吊销/
            // AuthRejected 拒绝/DeviceSigned 当日去重/PlanLimit 12h）静默跳过；
            // 瞬时冷却（SoftRate 60s/BusinessError 300s/Server 600s 等 ≤10min 自愈）
            // 同样不参与本轮真实请求（避免无效失败再冷却），但以 skipped_transient_
            // cooldown 标记交 tick 不 mark_run——否则 mark_run 固化「当日已跑」关闭
            // 当日重试链，UI/CLI 手动尝试产生的瞬时冷却账号当日签到丢失（旧逻辑
            // Err 重试自愈）。冷却 ≤10min，60s tick 重跑时自然到期补打
            const LONG_COOLDOWN_TYPES: [&str; 6] =
                ["SessionDead", "AuthRejected", "DeviceSigned", "PlanLimit", "NoJwt", "BadJwt"];
            let now_ts = chrono::Utc::now().timestamp();
            // 冷却表读取（三审对齐 random_checkin 同口径）：严格版 Err（读库失败/
            // 损坏行）落日志后降级宽松读——宽松读会静默折掉损坏行的永久冷却账号，
            // 本轮被真实重签一次（失败后写回冷却自愈，代价是多打一次真实请求）；
            // 只读判定点不写回，降级不破坏写链，一次瞬态读失败不停止整轮调度
            let cooled: std::collections::HashMap<String, crate::models::CooldownEntry> =
                match crate::store::docs::account_cooldowns_load_checked(&crate::store::db(&st.data_dir)) {
                    Ok(f) => f.cooldowns,
                    Err(e) => {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("[调度器] Trae 冷却表严格读取失败（降级宽松读，损坏行将被丢弃）: {e}"),
                        );
                        crate::store::docs::account_cooldowns_load(&crate::store::db(&st.data_dir))
                            .cooldowns
                    }
                };
            let mut skipped_cooldown = 0usize;
            let mut skipped_transient = 0usize;
            // 第四轮审查 M-1：PlanLimit 取早修复（min(12h, 次日北京04:00)）使长冷却
            // 可能落在**当日**内到期（白天命中 12h 上限生效 → until≈当日22:00）。
            // 这类「当日可自愈」冷却不能按 LONG 静默剔除——若剔除后 active 为空，
            // 空轮 Ok 载荷无 skipped 键会被 tick mark_run 关当日，冷却到期后的
            // 重试窗口被关死、当日积分丢失（与「PlanLimit 取早」修复相互抵消）。
            // 判定边界 = 北京时**下一个自然日零点**（调度日结束点），不能用
            // next_0400：北京 00:00–03:59 深夜命中时 until=当日04:00 恰等于翻牌点，
            // 仍属当日窗口内到期；按日终算必须再等一整轮——次日轮 PlanLimit 已
            // 翻牌重签，04:00 前 3.5h 的等待是正确行为非漏签。
            let next_local_midnight = {
                // 东八固定偏移（与 pool::next_0400 同源口径，不依赖宿主时区）
                let local = now_ts + 8 * 3600;
                let day_start = local - (local % 86_400);
                (day_start + 86_400) - 8 * 3600
            };
            let mut skipped_today_heal = 0usize;
            let active: Vec<_> = round_accounts
                .into_iter()
                .filter(|a| match a.user_id.as_deref().and_then(|uid| cooled.get(uid)) {
                    Some(e) if e.until > now_ts => {
                        skipped_cooldown += 1;
                        if !LONG_COOLDOWN_TYPES.contains(&e.error_type.as_str()) {
                            skipped_transient += 1;
                            false
                        } else if e.error_type == "PlanLimit" && e.until <= next_local_midnight {
                            // 当日可到期 PlanLimit：计入「待补打」，防空轮 mark_run
                            skipped_today_heal += 1;
                            false
                        } else {
                            false
                        }
                    }
                    _ => true,
                })
                .collect();
            if skipped_cooldown > 0 {
                // L2（2026-12 合并审查）：skipped_today_heal（当日可到期 PlanLimit）
                // 也计入 skipped_cooldown，但其恰为「当日待补打」——日志分段如实
                // 归因，防巡检把待补打账号误判为「本轮不参与待补打」
                fs_utils::app_log(
                    &st.data_dir,
                    &format!("Trae 签到：跳过 {skipped_cooldown} 个冷却中账号（其中瞬时冷却 {skipped_transient}，本轮不参与待补打；当日可到期 PlanLimit 待补打 {skipped_today_heal}）"),
                );
            }
            let mut events: Vec<Value> = Vec::new();
            let mut done =
                super::trae_checkin::run_round(st, &active, retry, &mut |ev| events.push(ev.clone()));
            // 随机模式仍有未到期账号 → skipped_pending_random（tick 不 mark_run、静默）
            attach_random_pending(&mut done, random_pending, "Trae");
            // 签到后刷新积分快照并回写运行池：签到成功当天新增 100 积分包，其到期
            // 时间（次日 08:40）晚于旧快照的 credits_expire_at——不刷新的话，旧快照
            // 到期后 selectable() 会按「积分过期」把全池账号过滤掉（账号余额明明 >0），
            // 调度归因 credit_blocked/credit_reserve 恒 503（2026-12-14 故障）。
            // 此前只有每天 23:40 的 trae-credits-snapshot 才会回写，白天白等。
            if done.get("ok").and_then(Value::as_i64).unwrap_or(0) > 0
                || done.get("already").and_then(Value::as_i64).unwrap_or(0) > 0
            {
                if let Err(e) =
                    crate::commands::accounts::refresh_remaining_credits_impl(st, runtime)
                {
                    fs_utils::app_log(
                        &st.data_dir,
                        &format!("Trae 签到后积分快照刷新失败: {e}"),
                    );
                }
            }
            let failed = done.get("failed").and_then(Value::as_i64).unwrap_or(0);
            let failed_permanent = events
                .iter()
                .filter(|e| {
                    if e.get("status").and_then(Value::as_str) != Some("fail") {
                        return false;
                    }
                    if e.get("message").and_then(Value::as_str) == Some("未配置 jwt") {
                        return true;
                    }
                    // 审查修复（第六轮 M1）：损坏 JWT（存在但无法解析 user id）同属
                    // 永久类——重抓凭证前重试必然无效，排除出可重试计数防全天 8 轮
                    // 无效重试 + 每轮失败推送噪声
                    matches!(
                        e.get("error_type").and_then(Value::as_str),
                        Some("BadJwt") | Some("SessionDead") | Some("AuthRejected")
                            | Some("DeviceSigned") | Some("NoJwt")
                    )
                })
                .count() as i64;
            let retryable = (failed - failed_permanent).max(0);
            if retryable > 0 {
                let ok = done.get("ok").and_then(Value::as_i64).unwrap_or(0);
                let already = done.get("already").and_then(Value::as_i64).unwrap_or(0);
                return Err(format!(
                    "Trae 签到：{ok} 成功 / {already} 已签 / {retryable} 失败（稍后自动重试）"
                ));
            }
            // 第四轮审查 M-1：当日可到期 PlanLimit（取早修复的同日窗口）待补打——
            // 不 mark_run 防空轮关当日（连击复位，冷却到期后自然补签）、静默
            // （与 pending_random 同理，白天窗口会持续数小时），到达期后下一
            // tick 正常补打。skipped_pending_random 键走 tick 既有分支。
            // 分支次序（2026-12 合并审查 M）：必须先于瞬时冷却封顶分支——混合形态
            //（同轮既有瞬时冷却又有当日到期 PlanLimit）若被 skipped_transient_
            // cooldown 遮蔽，瞬时侧非自愈时连续 10 轮达 TRANSIENT_SKIP_ROUND_CAP
            // 会 mark_run 关当日，PlanLimit 账号的当日补打窗口被关死，恰是 M-1
            // 要防的形态。pending 键在 tick 链首位复位连击，两侧标记互不干扰；
            // 代价（与 tick 侧 pending+busy 已声明代价同族）：pending+瞬时混合形态
            // 下瞬时封顶不生效且 tick 侧无瞬时汇总/连击积累——run_task 的 L2 冷却
            // 日志（:904）在该形态每 tick 仍输出瞬时计数，可观测面保留；可接受，
            // PlanLimit 至多当日 heals、封顶防的「零工作全天重跑」只在无待补打形态
            // 出现。retryable>0 已提前 Err 上抛，此处恒 0（防御性判定已删）
            if skipped_today_heal > 0 {
                let mut v = done.clone();
                v["skipped"] = json!(format!(
                    "{skipped_today_heal} 个账号套餐额度冷却中（次日零点前到期），本轮跳过待补打{}",
                    // 混合形态（L3 复审）：attach_random_pending 先注入的随机 pending
                    // 文案不得被整体覆盖——未到随机时刻的账号数保留在载荷中可观测
                    (random_pending > 0)
                        .then(|| format!("；另有 {random_pending} 个账号未到随机时刻"))
                        .unwrap_or_default()
                ));
                v["skipped_pending_random"] = json!(true);
                return Ok(v);
            }
            // M2 收窄（审查修复）：存在瞬时冷却账号（本轮未参与）时不 mark_run——
            // 打 skipped_transient_cooldown 标记交 tick 仅落日志，下一 tick 冷却
            // 到期后补打（避免误触发当日首败通知，对齐 skipped_busy 口径）
            if skipped_transient > 0 {
                let mut v = done.clone();
                v["skipped"] = json!(format!(
                    "{skipped_transient} 个账号瞬时冷却中（≤10min 自愈），本轮跳过待补打"
                ));
                v["skipped_transient_cooldown"] = json!(true);
                return Ok(v);
            }
            Ok(done)
        }
        // WorkBuddy 每日签到：与 `--task-run wb-checkin` 同款；抢完整轮次锁（进程内 +
        // 跨进程，issue #134 方案2+4）与 UI 路径/CLI 计划任务互斥。
        // 审查 P2：同 trae-checkin——可重试失败返 Err 交 30 分钟冷却重试；
        // 永久性凭证失败（需重新登录 / 无可用凭证，30 分钟内不会自愈）剔除出重试判定
        "wb-checkin" => {
            // 奖励型签到空池豁免（审查修复，对齐 doubao/buddy-ai 口径）：空池提前
            // 返回 skipped_empty_pool（tick 不 mark_run，当日导入账号下一 tick 补打）。
            // 分支级早退而非任务层打标：wb 调度轮次会向前端转发 start/done 事件
            //（issue #134 方案1），空池若仍每 tick 走整轮会向前端刷「成功 0」toast；
            // 早退置于抢轮次锁之前——空轮不占锁，连击统计不动（空轮本就不变）
            // 审查 M-4：可失败口径读池——rows_all 读取失败走 Err 重试链（mark_fail
            // 可见），不再被 unwrap_or_default 吞成空池静默 skipped_empty_pool
            let pool = crate::store::docs::wb_pool_load_checked(&crate::store::db(&st.data_dir))
                .map_err(|e| format!("WorkBuddy 账号池读取失败：{e}"))?;
            if pool.get("accounts").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) {
                return Ok(json!({ "ok": true, "skipped": "无 WorkBuddy 账号", "skipped_empty_pool": true }));
            }
            // 随机签到模式（tasks/random_checkin.rs）：按「已到期 && 今日未终态」过滤
            // 账号（无到期账号不占轮次锁；opts.uids 只跑到期子集）
            let mut opts = super::wb_checkin::CheckinOpts::daily();
            let mut random_pending = 0usize;
            if crate::tasks::random_checkin::random_enabled(st, "wb-checkin") {
                let all_uids: Vec<String> = pool
                    .get("accounts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|x| x.get("id").and_then(Value::as_str).unwrap_or("").to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                // 审查修复：空池/池读取失败（all_uids 空）不过滤、全量轮次 fail-open
                //——空池由轮次自身 skipped_empty_pool 豁免（不 mark_run）；此处若
                // 直接 skip_payload(all_done) 会 mark_run 误关当日，当日导入账号
                // 失去调度补打机会
                if !all_uids.is_empty() {
                    let plan = crate::tasks::random_checkin::filter_due(
                        st,
                        crate::tasks::random_checkin::PLAT_WB,
                        &all_uids,
                        true,
                    );
                    if plan.due.is_empty() {
                        return Ok(crate::tasks::random_checkin::skip_payload("WorkBuddy", &plan, plan.pending_cooldown));
                    }
                    random_pending = plan.pending;
                    opts.uids = plan.due;
                }
            }
            let _round = match crate::commands::workbuddy::try_acquire_wb_round("调度器签到", &st.data_dir) {
                Ok(g) => g,
                Err(why) => {
                    // skipped_busy：抢不到轮次锁（UI 路径/CLI 在跑）= 幂等跳过而非失败（对齐
                    // qoder-checkin）——返 Err 会触发当日首败误报通知 + 白耗 Server酱 额度
                    return Ok(json!({ "ok": true, "skipped": why, "skipped_busy": true }));
                }
            };
            // issue #134 方案3：当日连续整轮全败门禁（疑似凭证级失效，重试注定失败）——
            // 达阈值当日暂停，mark_run 记「今日已处理」终止全天退避重试链，次日自动恢复
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let prev_streak = wb_round_fail_streak(st, WB_CHECKIN_STREAK_KEY, &today);
            if prev_streak >= WB_ROUND_FAIL_STREAK_LIMIT {
                return Ok(json!({
                    "ok": true,
                    "skipped": "连续多轮全部失败（疑似凭证失效），当日暂停签到，次日自动恢复",
                    "skipped_fail_streak": true,
                }));
            }
            let mut events: Vec<Value> = Vec::new();
            // issue #134 方案1：后台轮次同步转发进度事件（此前空闭包，前端运行态
            // 零显示，用户点击必撞锁且不可见原因）
            let mut done = super::wb_checkin::run_checkin_round(
                st,
                &opts,
                &mut |ev| {
                    if let Some(a) = app {
                        crate::commands::workbuddy::emit_wb_event(a, ev);
                    }
                    events.push(ev.clone());
                },
            );
            // 随机模式仍有未到期账号 → skipped_pending_random（tick 不 mark_run、静默）
            attach_random_pending(&mut done, random_pending, "WB");
            let ok = done.get("ok").and_then(Value::as_i64).unwrap_or(0);
            let already = done.get("already").and_then(Value::as_i64).unwrap_or(0);
            let failed = done.get("failed").and_then(Value::as_i64).unwrap_or(0);
            // issue #134 方案3：轮末更新连击（复用 buddy_ai_streak_next 纯函数：
            // 任一成功含 already 清零 / 全败 +1 / 空轮不动），值不变不落库
            let new_streak = buddy_ai_streak_next(prev_streak, ok + already, failed);
            if new_streak != prev_streak {
                wb_round_fail_streak_save(st, WB_CHECKIN_STREAK_KEY, &today, new_streak);
            }
            let failed_permanent = events
                .iter()
                .filter(|e| {
                    e.get("status").and_then(Value::as_str) == Some("fail")
                        // 永久性按事件显式 permanent 字段归类（wb_checkin 产出点按
                        // RefreshFail 类型定格）；缺字段旧事件回退 message 子串口径
                        && super::wb_checkin::event_permanent(e)
                })
                .count() as i64;
            let retryable = (failed - failed_permanent).max(0);
            if retryable > 0 {
                return Err(format!(
                    "WB 签到：{ok} 成功 / {already} 已签 / {retryable} 失败（稍后自动重试）"
                ));
            }
            Ok(done)
        }
        // WorkBuddy 每日成长（任务配置页）：成长三开关驱动，抢完整轮次锁（issue #134
        // 方案2+4）与 UI 路径/CLI 计划任务互斥
        "wb-growth" => {
            let _round = match crate::commands::workbuddy::try_acquire_wb_round("调度器成长", &st.data_dir) {
                Ok(g) => g,
                Err(why) => {
                    // skipped_busy：对齐 qoder-checkin/wb-checkin 的幂等跳过（防误报通知）
                    return Ok(json!({ "ok": true, "skipped": why, "skipped_busy": true }));
                }
            };
            // issue #134 方案3：当日连续整轮全败门禁（同 wb-checkin，独立连击键）
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let prev_streak = wb_round_fail_streak(st, WB_GROWTH_STREAK_KEY, &today);
            if prev_streak >= WB_ROUND_FAIL_STREAK_LIMIT {
                return Ok(json!({
                    "ok": true,
                    "skipped": "连续多轮全部失败（疑似凭证失效），当日暂停成长任务，次日自动恢复",
                    "skipped_fail_streak": true,
                }));
            }
            let s = crate::commands::workbuddy::load_settings(st);
            let flags = super::wb_checkin::GrowthOpts {
                travel: s.growth_travel,
                lottery: s.growth_lottery,
                tasks: s.growth_tasks,
            };
            // run_growth_round 为 NDJSON 推进式输出（无汇总返回值）。审查修复：失败事件
            // 此前被空回调丢弃（恒 Ok：当日不重试不通知）——现累计事件，可重试失败返
            // Err 交 30 分钟冷却重试；永久性凭证失败剔除（对齐 wb-checkin 口径）。
            // main 侧改进：按 type=="growth" 精确过滤，非 growth 的 fail 事件不误计入；
            // issue #134 方案1：后台轮次同步转发进度事件（同 wb-checkin）
            let mut events: Vec<Value> = Vec::new();
            super::wb_checkin::run_growth_round(st, &flags, &[], &mut |ev| {
                if let Some(a) = app {
                    crate::commands::workbuddy::emit_wb_event(a, ev);
                }
                events.push(ev.clone());
            });
            let is_growth_fail = |e: &&Value| {
                e.get("type").and_then(Value::as_str) == Some("growth")
                    && e.get("status").and_then(Value::as_str) == Some("fail")
            };
            let failed = events.iter().filter(is_growth_fail).count() as i64;
            let ok_count = events
                .iter()
                .filter(|e| {
                    e.get("type").and_then(Value::as_str) == Some("growth")
                        && e.get("status").and_then(Value::as_str) == Some("ok")
                })
                .count() as i64;
            // issue #134 方案3：轮末更新连击（复用 buddy_ai_streak_next 纯函数）
            let new_streak = buddy_ai_streak_next(prev_streak, ok_count, failed);
            if new_streak != prev_streak {
                wb_round_fail_streak_save(st, WB_GROWTH_STREAK_KEY, &today, new_streak);
            }
            let failed_permanent = events
                .iter()
                .filter(|e| {
                    // 永久性按事件显式 permanent 字段归类（with_retry 按刷新类型
                    // 定格）；缺字段旧事件回退 message 子串口径
                    is_growth_fail(e) && super::wb_checkin::event_permanent(e)
                })
                .count() as i64;
            let retryable = (failed - failed_permanent).max(0);
            if retryable > 0 {
                return Err(format!("WB 成长：{retryable} 个账号失败（稍后自动重试）"));
            }
            Ok(json!({ "ok": true, "failed": failed }))
        }
        // Trae JWT 定时续期（issue #27）：与 `--task-run trae-renew` 同款（lazy 48h 惰性门）
        "trae-renew" => crate::commands::accounts::renew_due_accounts_impl(st),
        // WorkBuddy token 兜底续期：与 `--task-run wb-renew` 同款（lazy 24h）
        "wb-renew" => Ok(super::wb_checkin::run_renew_only(st, 24)),
        // Buddy 国际版每日签到（阶段 3b）：抢轮次锁与 UI 路径互斥（skipped_busy
        // 幂等跳过同 wb-checkin）；失败返 Err 交 30 分钟冷却重试（401 可经网关自愈，
        // 不判永久剔除，见下方 T7/BL-5 定调注释）。
        // 审查修复（第6项；#14 改按账号粒度）：瞬时失效之外还存在不可自愈的永久失效
        //（封禁/会话失效/refresh 永久拒绝）——原「整轮连击」在混合轮（失效账号混在
        // 健康账号中）永不达阈值，全天 30min 重试空转；#14 起逐账号累计（内存态），
        // 任一账号连击达阈值当日暂停（复用整轮暂停标记）
        "buddy-ai-checkin" => {
            // 随机签到模式（tasks/random_checkin.rs）：按「已到期 && 今日未终态」过滤
            // 账号（先于轮次锁，无到期账号不占锁、不空转）
            let mut uids_filter: Option<Vec<String>> = None;
            let mut random_pending = 0usize;
            if crate::tasks::random_checkin::random_enabled(st, "buddy-ai-checkin") {
                // 花名册口径与 run_checkin_round 内部一致：仅含凭证账号（无凭证账号
                // 永不产生结果、不会到终态，混入会令当日永不关闭且每 tick 空轮）
                let store = crate::tasks::wb_common::buddy_ai_token_store_load(&st.data_dir);
                let tokens = store.get("tokens").and_then(Value::as_object).cloned().unwrap_or_default();
                let all_uids: Vec<String> = crate::commands::workbuddy::buddy_pool_roster(st)
                    .into_iter()
                    .filter(|(id, _, _, _)| {
                        tokens
                            .get(id)
                            .and_then(|r| r.get("access_token"))
                            .and_then(Value::as_str)
                            .map(|t| !t.is_empty())
                            .unwrap_or(false)
                    })
                    .map(|(id, _, _, _)| id)
                    .filter(|id| !id.is_empty())
                    .collect();
                // 审查修复：花名册空（空池/读取失败）不过滤、全量轮次 fail-open——
                // 空池由轮次自身 skipped_empty_pool 豁免（不 mark_run），此处直接
                // skip_payload(all_done) 会 mark_run 误关当日
                if !all_uids.is_empty() {
                    let plan = crate::tasks::random_checkin::filter_due(
                        st,
                        crate::tasks::random_checkin::PLAT_BUDDY_AI,
                        &all_uids,
                        true,
                    );
                    if plan.due.is_empty() {
                        return Ok(crate::tasks::random_checkin::skip_payload("Buddy 国际版", &plan, plan.pending_cooldown));
                    }
                    random_pending = plan.pending;
                    uids_filter = Some(plan.due);
                }
            }
            let Ok(_round) = crate::commands::workbuddy::try_acquire_buddy_ai_round() else {
                return Ok(json!({ "ok": true, "skipped": "已有 buddy-ai 签到任务在执行中，本轮跳过", "skipped_busy": true }));
            };
            // 审查修复（第6项）：门禁置于轮次锁之后（对齐「通过开关与轮次锁检查后」）。
            // skipped_fail_streak 不设 skipped_busy → 走 tick 通用 mark_run 分支记
            // 「今日已处理」，后续 tick 经 Daily last_run_date 判定静默 continue——与
            // skipped_busy「不 mark_run 保留当日重试机会」的意图相反：此处正是要终止
            // 当日重试链，必须 mark_run（连击值在独立 kv，不受 mark_run 覆盖影响）
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let prev_streak = buddy_ai_checkin_streak(st, &today);
            if prev_streak >= BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT {
                return Ok(json!({
                    "ok": true,
                    "skipped": "连续多轮全部失败（疑似凭证永久失效），当日暂停签到，次日自动恢复",
                    "skipped_fail_streak": true,
                }));
            }
            // 审查 #14：内存态连击跨日清零（kv 门禁靠 date 字段惰性归零，内存态
            // 以轮次起点日期为准；date == 今日表示连击延续自本轮次之前）
            if buddy_acct_streaks.date != today {
                buddy_acct_streaks.date = today.clone();
                buddy_acct_streaks.map.clear();
            }
            let mut events: Vec<Value> = Vec::new();
            let mut done = super::buddy_ai_checkin::run_checkin_round(st, runtime, uids_filter, &mut |ev| events.push(ev.clone()));
            // 随机模式仍有未到期账号 → skipped_pending_random（tick 不 mark_run、静默）
            attach_random_pending(&mut done, random_pending, "Buddy 国际版");
            // 审查 #15：空池空轮透传 skipped_empty_pool——tick 据此不 mark_run 且
            // 静默（当日新增账号保留调度补打机会）；连击统计无需更新（ok/already/
            // failed 全 0，buddy_ai_streak_next 原值返回），提前返回省一次判定
            if done.get("skipped_empty_pool").is_some() {
                return Ok(done);
            }
            let ok_count = done.get("ok").and_then(Value::as_i64).unwrap_or(0);
            let already_count = done.get("already").and_then(Value::as_i64).unwrap_or(0);
            let failed = done.get("failed").and_then(Value::as_i64).unwrap_or(0);
            // 审查 #14：逐账号连击——本轮事件中该账号既无 success 也无 already 则
            // +1，有则清零；任一账号达阈值 → 当日暂停（复用整轮暂停标记：kv 连击置
            // 为阈值，后续 tick 门禁 skipped_fail_streak 生效），日志注明失效账号
            let dead = buddy_ai_acct_streaks_apply(
                &mut buddy_acct_streaks.map,
                &events,
                BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT as u32,
            );
            if !dead.is_empty() {
                buddy_ai_checkin_streak_save(st, &today, BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT);
                let uids = dead.join(", ");
                crate::fs_utils::app_log(
                    &st.data_dir,
                    &format!(
                        "buddy-ai: 账号 {uids} 连续 {BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT} 轮打卡失败（疑似永久失效），当日暂停打卡，次日自动恢复"
                    ),
                );
                return Ok(json!({
                    "ok": true,
                    "skipped": format!("账号 {uids} 连续多轮打卡失败（疑似永久失效），当日暂停打卡，次日自动恢复"),
                    "skipped_fail_streak": true,
                }));
            }
            // 逐账号失败明细落 app_log（与 UI 路径 buddy_ai_checkin_start 同口径）：
            // 定时路径此前只记计数——「2 失败」无原因，180s 超时/401/ACP 挂死不可辨
            //（2026-10-17 09:20 定时轮 2/2 失败排查教训）
            if failed > 0 {
                crate::fs_utils::app_log(
                    &st.data_dir,
                    &format!(
                        "buddy-ai: 定时签到失败明细——{}",
                        events
                            .iter()
                            .filter(|e| e.get("status").and_then(Value::as_str) == Some("fail"))
                            .map(|e| format!(
                                "{}({})",
                                e.get("name").and_then(Value::as_str).unwrap_or("?"),
                                e.get("message").and_then(Value::as_str).unwrap_or("")
                            ))
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                );
            }
            // 审查复审修复（T7/BL-5 冲突定调）：T7 已把 fail 文案中「HTTP 401/403」
            // 统一改写为「凭证401/403」（buddy_ai_checkin.rs fail 闭包），此处旧
            // contains("HTTP 401") 过滤恒不命中，且原注释与 T7 语义矛盾。定调采纳
            // T7 语义：buddy-ai 凭证失效可经网关 401 自愈/续期轮换新值，30 分钟冷却
            // 重试可能成功——不再有「永久剔除」类失败，全部失败交冷却重试（一旦
            // 自愈即停；无凭证账号本就被花名册过滤，不会全天空转）
            let retryable = failed;
            if retryable > 0 {
                return Err(format!(
                    "buddy-ai 签到：{ok_count} 成功 / {already_count} 已完成 / {retryable} 失败（稍后自动重试）"
                ));
            }
            Ok(done)
        }
        // F-80 Qoder 每日签到：与 `--task-run qoder-checkin` 同款；抢轮次锁与 UI 路径互斥
        "qoder-checkin" => {
            // 奖励型签到空池豁免（审查修复，对齐 doubao/buddy-ai 口径）：空池提前
            // 返回 skipped_empty_pool（tick 不 mark_run，当日导入账号下一 tick 补打）；
            // 早退置于抢轮次锁之前——空轮不占锁，连击/重试判定均不触及
            // 审查 M-4：可失败口径读池——rows_all 读取失败走 Err 重试链（mark_fail
            // 可见），不再被 unwrap_or_default 吞成空池静默 skipped_empty_pool
            let pool = crate::store::docs::qoder_pool_load_checked(&crate::store::db(&st.data_dir))
                .map_err(|e| format!("Qoder 账号池读取失败：{e}"))?;
            if pool.get("accounts").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) {
                return Ok(json!({ "ok": true, "skipped": "无 Qoder 账号", "skipped_empty_pool": true }));
            }
            // 随机签到模式（tasks/random_checkin.rs）：按「已到期 && 今日未终态」过滤
            // 账号（无到期账号不占轮次锁；opts.uids 只跑到期子集）
            let mut random_pending = 0usize;
            let mut uids_filter: Vec<String> = Vec::new();
            if crate::tasks::random_checkin::random_enabled(st, "qoder-checkin") {
                let all_uids: Vec<String> = pool
                    .get("accounts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|x| x.get("id").and_then(Value::as_str).unwrap_or("").to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                // 审查修复：空池/池读取失败（all_uids 空）不过滤、全量轮次 fail-open
                //（同 wb-checkin：skip_payload(all_done) 会 mark_run 误关当日）
                if !all_uids.is_empty() {
                    let plan = crate::tasks::random_checkin::filter_due(
                        st,
                        crate::tasks::random_checkin::PLAT_QODER,
                        &all_uids,
                        true,
                    );
                    if plan.due.is_empty() {
                        return Ok(crate::tasks::random_checkin::skip_payload("Qoder", &plan, plan.pending_cooldown));
                    }
                    random_pending = plan.pending;
                    uids_filter = plan.due;
                }
            }
            // 抢不到轮次锁（UI 路径正在签到）= 幂等跳过而非失败：返 Err 会被调度器记
            // 当日首败并推送「签到失败」误报通知（签到本身未失败，UI 路径会照常完成）
            let Ok(_round) = crate::tasks::qoder_checkin::try_acquire_qoder_round() else {
                // skipped_busy：tick 据此跳过 mark_run（保留当日后续 tick 重试机会）
                return Ok(json!({ "ok": true, "skipped": "已有 Qoder 签到任务在执行中，本轮跳过", "skipped_busy": true }));
            };
            let mut opts = super::qoder_checkin::QoderCheckinOpts::daily();
            if !uids_filter.is_empty() {
                opts.uids = uids_filter;
            }
            let mut done = super::qoder_checkin::run_checkin_round(st, &opts, runtime, &mut |_| {});
            // 随机模式仍有未到期账号 → skipped_pending_random（tick 不 mark_run、静默）
            attach_random_pending(&mut done, random_pending, "Qoder");
            // 审查 M-1：存在失败账号时返 Err，交调度器 30 分钟冷却重试（暂态失败自愈）。
            // P2 重试口径：永久性认证失败与 BLOCKED 从重试判定剔除；empty_campaigns
            //（无签到任务）2026-11-21 起归类 skip、不计入 failed，天然豁免重试
            //（对照 qoder_checkin::run_checkin_round 的设计注释）
            let failed = done.get("failed").and_then(serde_json::Value::as_i64).unwrap_or(0);
            // 审查 minor：永久性认证失败（pat_rejected/expired_needs_relogin/auth_dead）
            // 重试注定失败，从重试判定剔除——否则失效账号
            // 会拖动整轮全天约 28 次冷却重试（含每轮必败的刷新请求）
            // issue #223：未满足活动资格（体验版 skip）不计入 failed，自然豁免
            let failed_permanent = done
                .get("failed_permanent")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            // 风控信任未建立（issue #190）：BLOCKED 恢复需用户操作（切换账号 +
            // 客户端建信任），自动重试注定失败且徒增风控暴露——一并剔除
            let failed_blocked = done
                .get("failed_blocked")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            if failed - failed_permanent - failed_blocked > 0 {
                let ok = done.get("ok").and_then(serde_json::Value::as_i64).unwrap_or(0);
                let already = done.get("already").and_then(serde_json::Value::as_i64).unwrap_or(0);
                return Err(format!(
                    "Qoder 签到：{ok} 成功 / {already} 已领 / {failed} 失败（稍后自动重试）"
                ));
            }
            Ok(done)
        }
        // F-80 Qoder 积分快照：与 `--task-run qoder-credits-snapshot` 同款（空池空转）；
        // runtime 传入网关运行态，成功行快照三键拨新进 qoder_pool（issue #102
        // 运行期保鲜，对齐 trae-credits-snapshot 的 issue #67 口径）
        "qoder-credits-snapshot" => super::qoder_credits::run_snapshot_task(st, runtime),
        // CodeArts 每日签到：与 CLI 同款；空池豁免 + 暂态失败返 Err 交冷却重试，
        // 永久认证失败与"未到刷新时间"剔除（重试注定失败/无意义）
        "codearts-checkin" => {
            let pool = crate::store::docs::codearts_pool_load_checked(&crate::store::db(&st.data_dir))
                .map_err(|e| format!("CodeArts 账号池读取失败：{e}"))?;
            if pool.get("accounts").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) {
                return Ok(json!({ "ok": true, "skipped": "无 CodeArts 账号", "skipped_empty_pool": true }));
            }
            // 随机签到模式（tasks/random_checkin.rs）：按「已到期 && 今日未终态」过滤
            // 账号（opts.user_ids 只跑到期子集）
            let mut opts = super::codearts_checkin::CodeartsCheckinOpts::daily();
            let mut random_pending = 0usize;
            if crate::tasks::random_checkin::random_enabled(st, "codearts-checkin") {
                let all_uids: Vec<String> = pool
                    .get("accounts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|x| x.get("id").and_then(Value::as_str).unwrap_or("").to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                // 审查修复：空池/池读取失败（all_uids 空）不过滤、全量轮次 fail-open
                //（同 wb-checkin：skip_payload(all_done) 会 mark_run 误关当日）
                if !all_uids.is_empty() {
                    let plan = crate::tasks::random_checkin::filter_due(
                        st,
                        crate::tasks::random_checkin::PLAT_CODEARTS,
                        &all_uids,
                        true,
                    );
                    if plan.due.is_empty() {
                        return Ok(crate::tasks::random_checkin::skip_payload("CodeArts", &plan, plan.pending_cooldown));
                    }
                    random_pending = plan.pending;
                    opts.user_ids = Some(plan.due);
                }
            }
            let mut done = super::codearts_checkin::run_checkin_round(st, &opts, &mut |_| {});
            // 随机模式仍有未到期账号 → skipped_pending_random（tick 不 mark_run、静默）
            attach_random_pending(&mut done, random_pending, "CodeArts");
            let failed = done.get("failed").and_then(serde_json::Value::as_i64).unwrap_or(0);
            let failed_empty = done.get("failed_empty_campaigns").and_then(serde_json::Value::as_i64).unwrap_or(0);
            let failed_perm = done.get("failed_permanent").and_then(serde_json::Value::as_i64).unwrap_or(0);
            if failed - failed_empty - failed_perm > 0 {
                return Err(format!("CodeArts 签到：{failed} 个账号失败（稍后自动重试）"));
            }
            Ok(done)
        }
        // CodeArts 积分快照（与 CLI 同款；空池空转）；runtime 传入网关运行态，
        // 成功行快照三键拨新进 codearts_pool（issue #102 同族运行期保鲜）
        "codearts-credits-snapshot" => super::codearts_credits::run_snapshot_task(st, runtime),
        // CodeArts 官方用量数据同步（每日拉官网用量明细落库，积分看板官方源数据源；
        // 空池空转，全失败返 Err 冷却重试）
        "codearts-usage-sync" => super::codearts_usage::run_usage_sync_task(st),
        // CodeArts OAuth 凭证 6h 兜底刷新（与 CLI 同款；跨进程锁防 refresh_token 争抢，
        // 暂态失败返 Err 交调度器 30 分钟冷却重试，永久失败落 needs_relogin 徽标）
        "codearts-refresh" => super::codearts_refresh::run_task(st),
        // Qoder Token 定时刷新：与 `--task-run qoder-refresh` 同款（6h 周期，lazy 7h 惰性门；
        // 有账号刷新失败时返 Err，交由调度器 30 分钟冷却重试）
        "qoder-refresh" => super::qoder_refresh::run_task(st),
        // Qoder 会话流水定时合并：早于保留窗（settings.qoder_sessions_compact_days，
        // 解析与 CLI 手工触发同源 super::qoder_sessions_compact_days，审查 F12）的
        // 请求行按 (date, uid, preview) 合并单行（幂等自愈；纯本地 SQLite 无网络
        // 依赖，失败返 Err 交 30 分钟冷却重试）
        "qoder-sessions-compact" => {
            let days = super::qoder_sessions_compact_days(st);
            let (merged, deleted) = crate::store::docs::qoder_sessions_compact(
                &crate::store::db(&st.data_dir),
                days,
            )?;
            Ok(json!({ "ok": true, "merged": merged, "deleted": deleted, "days": days }))
        }
        // Qoder 模型目录同步：与 `--task-run qoder-catalog-sync` 同款（真签名拉
        // model/list → adopt_remote；空池/无凭证空转，网络失败返 Err 冷却重试）
        "qoder-catalog-sync" => super::qoder_catalog::run_task(st),
        // CodeArts 模型目录同步：签名 GET /v1/model/builtin → 原子替换 kv 缓存
        //（空池/无凭证空转，网络失败返 Err 冷却重试）
        "codearts-catalog-sync" => super::codearts_catalog::run_task(st),
        // Buddy 国际版凭证兜底续期（lazy 48h）：无临期账号空转，全失败返 Err 冷却重试。
        // 审查 #16：Intl 刷新失败有意不标 needs_relogin（防误杀真实凭证），永久失效
        // 账号会每日 + 每 30 分钟重试——调度侧熔断：连续 3 轮全败当日暂停（kv 与打卡
        // 连击同款 {streak, date} 文档，跨日自动归零），成功/空转轮清零连击
        "buddy-ai-renew" => {
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let prev = day_scoped_streak(st, BUDDY_AI_RENEW_STREAK_KEY, &today);
            if prev >= BUDDY_AI_RENEW_FAIL_STREAK_LIMIT {
                return Ok(json!({
                    "ok": true,
                    "skipped": "buddy-ai 续期连续多轮全部失败，当日暂停续期，次日自动恢复",
                    "skipped_fail_streak": true,
                }));
            }
            match crate::commands::workbuddy::buddy_ai_renew_task(st) {
                Err(e) => {
                    let next = prev + 1;
                    day_scoped_streak_save(st, BUDDY_AI_RENEW_STREAK_KEY, &today, next);
                    if next >= BUDDY_AI_RENEW_FAIL_STREAK_LIMIT {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!(
                                "buddy-ai: 凭证续期连续 {next} 轮全部失败（{e}），当日暂停续期，次日自动恢复"
                            ),
                        );
                    }
                    Err(e)
                }
                Ok(v) => {
                    // 成功（含「无临期账号」空转轮）清零连击；值不变不写库
                    if prev != 0 {
                        day_scoped_streak_save(st, BUDDY_AI_RENEW_STREAK_KEY, &today, 0);
                    }
                    Ok(v)
                }
            }
        }
        // Buddy 国际版积分数据同步（get-user-resource 全池取数 → 池回写 + 快照）：
        // 空池自然空转；runtime 传网关运行态（运行池三键拨新，issue #109 同类）。
        // 顺带官网用量聚合刷新（force 跳过 10min 缓存，国内 wb-credits-snapshot 同款）——
        // 聚合拉取随路落盘请求级行明细（buddy_ai_usage_sessions_cache），
        // 会话明细 Tab 的定时保鲜数据源；统计尽力而为不上抛
        "buddy-ai-credits-sync" => {
            let credits = crate::commands::workbuddy::buddy_ai_credits_sync_impl(st, runtime)?;
            let usage = match crate::commands::workbuddy::buddy_ai_usage_official_all_impl(st, true) {
                Ok(_) => "已刷新",
                Err(_) => "跳过（无可用凭证或拉取失败）",
            };
            // 本地 Token 统计重扫（对齐国内 wb-credits-snapshot 配套）：fresh=false 走
            // 10min 结果缓存——每日任务时刻缓存必然过期，实际执行重扫；过期短缓存直接命中
            let token_files = crate::commands::workbuddy_stats::buddy_ai_token_stats_impl(st, false)
                .get("files_scanned")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(json!({
                "ok": true,
                "accounts": credits.len(),
                "fetched": credits.iter().filter(|a| a.get("credits_balance").map(|b| !b.is_null()).unwrap_or(false)).count(),
                "usage": usage,
                "token_files": token_files,
            }))
        }
        // Buddy 国际版模型目录同步（/v3/config 直连 → 动态替换）：空池/无凭证静默跳过
        "buddy-ai-catalog-sync" => {
            let pool = crate::commands::workbuddy::buddy_ai_pool_size(st);
            if pool == 0 {
                Ok(json!({ "ok": true, "skipped": "无 buddy-ai 账号" }))
            } else {
                crate::commands::workbuddy::buddy_ai_catalog_sync_impl(st)
                    .map(|n| json!({ "ok": true, "models": n }))
            }
        }
        // 豆包会话每日续期：与 `--task-run doubao-keepalive` 同款
        "doubao-keepalive" => {
            // 前置检查（issue #147）：无账号/客户端缺失时静默跳过。3.8.5 审查修复
            // （M-D）：透传 skipped_empty_pool（对齐 #15 空池豁免口径）——普通
            // skipped 语义会 mark_run 吞掉当日补装客户端/导入账号的补打窗口
            if let Some(reason) = super::doubao_keepalive_skip_reason(st) {
                return Ok(json!({ "ok": true, "skipped_empty_pool": reason }));
            }
            let sink = crate::switcher::CliSink::new(&st.data_dir);
            match crate::switcher::run_action(
                crate::switcher::RunArgs {
                    action: crate::switcher::Action::KeepAlive,
                    target_app: crate::switcher::TargetApp::Doubao,
                    user_id: None,
                    proxy_port: None,
                    include_indexeddb: false,
                    expected_current_uid: String::new(),
                    machine_id_override: None,
                    device_id_override: None,
                    data_dir: st.data_dir.clone(),
                },
                &sink,
            ) {
                Ok(_) => Ok(json!({ "ok": true })),
                // 审查修复（M5/M15）：互斥忙态特判转 skipped_busy（对齐 wb-checkin/
                // qoder/buddy-ai-checkin/wb-growth 等任务的幂等跳过口径）——切换互斥忙
                // （action_gate 被占）是幂等跳过而非任务失败，原样上抛会按失败收场，
                // 当日首败误推 Server酱；带 skipped_busy 标志让调度器不 mark_run，
                // 保留当日后续 tick 重试机会
                Err(e) if e.contains("已有切换/备份操作进行中") => Ok(json!({ "ok": true, "skipped": "已有切换/备份操作进行中，本轮跳过", "skipped_busy": true })),
                Err(e) => Err(e),
            }
        }
        // 豆包会员额度每日巡检：与 `--task-run doubao-quota` 同款
        "doubao-quota" => super::doubao_quota::run_batch(st),
        // 豆包额度数据同步：同 run_batch（quota + detail 探针 → 池回写）；
        // 页面读本地池，远端刷新收敛到本任务（2026-10-28 性能专项）
        "doubao-sync" => super::doubao_quota::run_batch(st),
        // 豆包每日签到：与 `--task-run doubao-checkin` 同款（空池跳过不计失败）；
        // 随机签到模式按「已到期 && 今日未终态」过滤账号后只跑到期子集
        "doubao-checkin" => {
            let mut uids_filter: Option<Vec<String>> = None;
            let mut random_pending = 0usize;
            if crate::tasks::random_checkin::random_enabled(st, "doubao-checkin") {
                let pool: Value = match serde_json::to_value(crate::commands::doubao::load_pool(st)) {
                    Ok(v) => v,
                    // 留痕（审查修复，对齐 CLI doubao-checkin 臂口径）：序列化失败静默
                    // 折空池会退化全量连签——正是随机化要防的场景，无日志则无回查线索
                    Err(e) => {
                        crate::fs_utils::app_log(
                            &st.data_dir,
                            &format!("[scheduler doubao-checkin] 豆包池序列化失败，随机规划退化全量: {e}"),
                        );
                        json!({})
                    }
                };
                let all_uids: Vec<String> = pool
                    .get("accounts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|x| x.get("user_id").and_then(Value::as_str).unwrap_or("").to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                // 审查修复：空池/池读取失败（all_uids 空）不过滤、全量轮次 fail-open
                //（run_batch 内部空池 skipped_empty_pool 豁免不 mark_run；skip_payload
                // (all_done) 会 mark_run 误关当日）
                if !all_uids.is_empty() {
                    let plan = crate::tasks::random_checkin::filter_due(
                        st,
                        crate::tasks::random_checkin::PLAT_DOUBAO,
                        &all_uids,
                        true,
                    );
                    if plan.due.is_empty() {
                        return Ok(crate::tasks::random_checkin::skip_payload("豆包", &plan, plan.pending_cooldown));
                    }
                    random_pending = plan.pending;
                    uids_filter = Some(plan.due);
                }
            }
            let mut done = super::doubao_checkin::run_batch(st, app, uids_filter)?;
            // 随机模式仍有未到期账号 → skipped_pending_random（tick 不 mark_run、静默）
            attach_random_pending(&mut done, random_pending, "豆包");
            Ok(done)
        }
        // WorkBuddy 积分与 Token 数据同步（看板定时同步）：积分 fresh 拉取+池回写+快照为主目标
        // （空池自然空转不报错）；顺带 Token 统计重扫（本地增量缓存）与官方请求用量刷新——
        // 统计尽力而为不上抛（页面打开时本就有各自缓存/降级链路）；用量刷全账号聚合缓存
        // （看板 Dashboard 唯一消费源 workbuddy_usage_official_all_cache，force 跳过 10min
        // 缓存；原单账号缓存分支前端无调用方，属刷错目标，issue #61 同类缺口一并修复）
        "wb-credits-snapshot" => {
            // runtime 句柄：网关运行池三键拨新（issue #109 同类，CLI 进程 runtime=None 跳过）
            let parsed = crate::commands::workbuddy::wb_credits_snapshot_task(st, runtime)?;
            // token 统计同步沿用结果级缓存（fresh=false，2026-10-07 性能优化）：
            // 原传 true 会绕过 10 分钟结果缓存，每天（hourly 档）强制一次全量
            // walk+stat；当日数据本就有 10 分钟 TTL 兜底，无需强制重扫。
            let token_files = crate::commands::workbuddy_stats::workbuddy_token_stats_impl(st, false)
                .get("files_scanned")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let usage = match crate::commands::workbuddy::workbuddy_usage_official_all_impl(st, true) {
                Ok(_) => "已刷新",
                Err(_) => "跳过（无可用凭证或拉取失败）",
            };
            Ok(json!({
                "ok": true,
                "accounts": parsed.get("accounts").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
                "token_files": token_files,
                "usage": usage,
            }))
        }
        // Trae 积分数据同步：与 `--task-run refresh-credits` 同款（无账号返回 refreshed=0）；
        // GUI 进程内把 runtime 句柄传入，网关运行中同步回写池内积分快照（issue #67）
        "trae-credits-snapshot" => crate::commands::accounts::refresh_remaining_credits_impl(st, runtime)
            .map(|n| json!({ "ok": true, "refreshed": n })),
        // Trae 消耗明细同步（issue #61）：与 `--task-run trae-usage-sync` 同款（fresh=true 增量拉取）；
        // 无账号静默跳过（对齐 trae-models-sync 惯例）；全部账号拉取失败返 Err 交 30 分钟冷却重试
        "trae-usage-sync" => {
            let accounts = crate::vault::load_accounts(st);
            if accounts.accounts.is_empty() {
                Ok(json!({ "ok": true, "skipped": "无 Trae 账号" }))
            } else {
                crate::commands::usage_history::usage_history_fetch_impl(st, true)
                    .map(|r| json!({ "ok": true, "accounts": r.accounts.len() }))
            }
        }
        // Trae 模型列表同步：官网配置接口（batch_get_detail_param，不消耗积分）；
        // 无账号时静默跳过不计失败（对齐 models-sync 惯例）
        "trae-models-sync" => {
            let accounts = crate::vault::load_accounts(st);
            if accounts.accounts.is_empty() {
                Ok(json!({ "ok": true, "skipped": "无 Trae 账号" }))
            } else {
                crate::api_server::models_sync::fetch_official(&st.data_dir, accounts)
                    .map(|list| json!({ "ok": true, "models": list.len() }))
            }
        }
        // WorkBuddy 上游模型目录同步：wb_upstream_accounts 取一次共用（判空跳过 +
        // impl 逐号顺延）；无凭证账号静默跳过不计失败
        "wb-catalog-sync" => {
            let accounts = crate::commands::workbuddy::wb_upstream_accounts(st);
            if accounts.is_empty() {
                Ok(json!({ "ok": true, "skipped": "无可用 WB 账号凭证" }))
            } else {
                crate::commands::api_server::wb_catalog_sync_impl(st, &accounts)
                    .map(|n| json!({ "ok": true, "models": n }))
            }
        }
        other => Err(format!("未知调度任务: {other}")),
    }
}

// ── 状态持久化 ───────────────────────────────────────────────────────────────

fn load_state(st: &AppState) -> Value {
    // SQLite 化（P2）：scheduler_state.json → kv `scheduler_state`
    let v: Value = crate::store::db(&st.data_dir).kv_get("scheduler_state");
    if v.is_object() { v } else { json!({}) }
}

fn last_run_date(st: &AppState, key: &str) -> Option<String> {
    load_state(st)
        .pointer(&format!("/tasks/{key}/last_run_date"))
        .and_then(Value::as_str)
        .map(String::from)
}

fn last_fail_ts(st: &AppState, key: &str) -> Option<i64> {
    load_state(st)
        .pointer(&format!("/tasks/{key}/last_fail_ts"))
        .and_then(Value::as_i64)
}

/// 退避冷却时长：cooldown = 30 分钟 << min(streak-1, 2)，连续失败 30→60→120 分钟封顶
/// （streak=0/缺字段兼容旧条目回 30 分钟；mark_run 成功整体覆盖条目自然清零计数）
/// shift 用显式分支求值：saturating_sub(1).min(2) 在 streak=0 时得 -1（0-1=-1 是
/// 合法语义，min 只夹上界不夹下界），-1 as u32 = u32::MAX 触发移位溢出 panic——
/// 显式比较同时夹上下界，语义等价且边界自明。
fn retry_cooldown_ms(st: &AppState, key: &str) -> i64 {
    let streak = load_state(st)
        .pointer(&format!("/tasks/{key}/fail_streak"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let streak = if streak < 0 { 0 } else { streak };
    let shift: u32 = if streak <= 1 { 0 } else if streak >= 3 { 2 } else { 1 };
    RETRY_COOLDOWN_MS << shift
}

/// 失败冷却的统一入口（tick 触发判定与失败日志共用，二者必须同口径）：
/// 随机签到模式固定 30 分钟不指数化——随机模式的整轮失败通常是部分账号个体
/// 故障（风控/登录失效），不代表任务级故障；指数退避会把后续健康账号的随机
/// 窗口整体推迟 60/120 分钟，破坏当日随机时间线（且随机模式本就靠
/// skipped_pending_random 在 tick 间持续推进，30 分钟粒度足够防抖）。
/// 普通任务维持 retry_cooldown_ms 的 30→60→120 分钟指数退避。
fn fail_cooldown_ms(st: &AppState, key: &str) -> i64 {
    if crate::tasks::random_checkin::random_enabled(st, key) {
        RETRY_COOLDOWN_MS
    } else {
        retry_cooldown_ms(st, key)
    }
}

// ── 审查修复（第6项）+ #14/#16：buddy-ai 打卡/续期失败连击 ──────────────────
// scheduler_state 的 fail_streak 服务于退避冷却且被 mark_run 整体覆盖清零，无法表达
// 「跨冷却周期的连续失败」，故用独立 kv 文档承载（阈值见
// BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT / BUDDY_AI_RENEW_FAIL_STREAK_LIMIT）。
// #14 起打卡连击改为逐账号内存态累计（BuddyAiAcctFailStreaks），kv 文档退化为
// 「当日暂停闩锁」：任一账号连击达阈值时置为 LIMIT，后续 tick 门禁据此跳过

/// 逐账号连击内存态（审查 #14）：uid → 连续失败轮数；date 门槛跨日清零
///（内存态无日期字段，以最近一次打卡轮的日期为准；仅调度线程访问，无需加锁）
#[derive(Default)]
struct BuddyAiAcctFailStreaks {
    date: String,
    map: std::collections::HashMap<String, u32>,
}

/// 通用当日连击 kv：`{ "streak": 连续失败次数, "date": 计数日期 }`——计数与日期
/// 同文档单次 kv_set 写入（无半写分叉）；跨日（date ≠ 今日）读时惰性归零
const BUDDY_AI_CHECKIN_STREAK_KEY: &str = "buddy_ai_checkin_fail_streak";
/// 审查 #16：buddy-ai-renew 全败轮连击 kv 键（与打卡连击同款文档，独立计数互不干扰）
const BUDDY_AI_RENEW_STREAK_KEY: &str = "buddy_ai_renew_fail_streak";

/// 读当日连击：date ≠ 今日（跨日/无记录/损坏）→ 从 0 起；date == 今日 → 计数值
fn day_scoped_streak(st: &AppState, kv_key: &str, today: &str) -> i64 {
    let v: Value = crate::store::db(&st.data_dir).kv_get(kv_key);
    if v.get("date").and_then(Value::as_str) != Some(today) {
        return 0;
    }
    v.get("streak").and_then(Value::as_i64).unwrap_or(0).max(0)
}

/// 持久化当日连击（计数与日期同一把 kv 写入）。落库失败静默：连击丢失仅回到
/// 多试几轮的自愈起点，无重试风暴/重复执行风险（严重度远低于 write_entry 的 C6）
fn day_scoped_streak_save(st: &AppState, kv_key: &str, today: &str, streak: i64) {
    let _ = crate::store::db(&st.data_dir).kv_set(
        kv_key,
        &json!({ "streak": streak, "date": today }),
    );
}

/// buddy-ai 打卡连击 kv 门禁读写包装（沿用旧键名，升级前的持久化数据自然延续）
fn buddy_ai_checkin_streak(st: &AppState, today: &str) -> i64 {
    day_scoped_streak(st, BUDDY_AI_CHECKIN_STREAK_KEY, today)
}

fn buddy_ai_checkin_streak_save(st: &AppState, today: &str, streak: i64) {
    day_scoped_streak_save(st, BUDDY_AI_CHECKIN_STREAK_KEY, today, streak);
}

/// 纯函数（审查 #14）：按本轮事件聚合逐账号连击表，返回达阈值的失效账号 uid。
/// 事件中该账号既无 success 也无 already → +1，有则清零；不在本轮事件中的账号
/// 不动。原「整轮连击任一成功清零」语义（buddy_ai_streak_next）在混合轮失效：
/// 永久失效账号混在健康账号中时连击永不累计，全天 30 分钟重试空转、当日暂停
/// 永不触发——故改按账号粒度（独立纯函数便于单测）
fn buddy_ai_acct_streaks_apply(
    map: &mut std::collections::HashMap<String, u32>,
    events: &[Value],
    limit: u32,
) -> Vec<String> {
    let mut dead: Vec<String> = Vec::new();
    for e in events {
        let Some(uid) = e.get("id").and_then(Value::as_str) else {
            continue;
        };
        if uid.is_empty() {
            continue;
        }
        let ok = matches!(
            e.get("status").and_then(Value::as_str),
            Some("success") | Some("already")
        );
        let next = buddy_ai_acct_streak_next(map.get(uid).copied().unwrap_or(0), ok);
        if next == 0 {
            map.remove(uid);
        } else {
            map.insert(uid.to_string(), next);
            if next >= limit {
                dead.push(uid.to_string());
            }
        }
    }
    dead
}

/// 纯函数（审查 #14）：单账号连击推导——本轮 success/already 清零，否则 +1
fn buddy_ai_acct_streak_next(prev: u32, ok: bool) -> u32 {
    if ok {
        0
    } else {
        prev + 1
    }
}

/// 整轮粒度连击推导纯函数（issue #134 方案3，wb-checkin/wb-growth 共用）：
/// 任一成功（含 already）→ 清零；混合轮不计数（随任一成功一并清零，绝不 +1）；
/// 全轮失败 → +1；两者皆 0（空池空转）→ 原值不动
fn buddy_ai_streak_next(prev: i64, ok_count: i64, failed_count: i64) -> i64 {
    if ok_count > 0 {
        0
    } else if failed_count > 0 {
        prev + 1
    } else {
        prev
    }
}

// ── issue #134 方案3：wb-checkin / wb-growth 当日连续整轮全败连击 ──────────────
// 仿 buddy-ai streak 模式（BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT）：调度器对可重试
// 失败 30→60→120 分钟退避全天重试，凭证级失效时每轮占轮次锁数分钟且反复撞锁
//（用户点「开始签到」必被拒）。连续 ≥3 整轮全败当日暂停（mark_run 记「今日已处理」
// 终止重试链），任一成功清零，次日自动恢复。

/// 当日全败暂停阈值（对齐 buddy-ai；wb-checkin 与 wb-growth 共用同一阈值）
const WB_ROUND_FAIL_STREAK_LIMIT: i64 = 3;
/// 独立 kv 键：签到与成长各自计数（互不影响；计数与日期同文档单次写入防半写分叉）
const WB_CHECKIN_STREAK_KEY: &str = "wb_checkin_fail_streak";
const WB_GROWTH_STREAK_KEY: &str = "wb_growth_fail_streak";

/// 读当前连击数：date ≠ 今日（跨日/无记录/损坏）→ 从 0 起（对齐 buddy_ai_checkin_streak）
fn wb_round_fail_streak(st: &AppState, kv_key: &str, today: &str) -> i64 {
    let v: Value = crate::store::db(&st.data_dir).kv_get(kv_key);
    if v.get("date").and_then(Value::as_str) != Some(today) {
        return 0;
    }
    v.get("streak").and_then(Value::as_i64).unwrap_or(0).max(0)
}

/// 持久化连击数。落库失败静默：连击丢失仅回到多试几轮的自愈起点（对齐 buddy-ai 同款注释）
fn wb_round_fail_streak_save(st: &AppState, kv_key: &str, today: &str, streak: i64) {
    let _ = crate::store::db(&st.data_dir).kv_set(kv_key, &json!({ "streak": streak, "date": today }));
}

/// 最近一次成功执行时间戳（hourly 模式节流用；mark_run 写入）
fn last_run_ts(st: &AppState, key: &str) -> Option<i64> {
    load_state(st)
        .pointer(&format!("/tasks/{key}/last_run_ts"))
        .and_then(Value::as_i64)
}

/// 成功：记「今天已跑」（整体覆盖条目，同时清掉 last_fail_ts）
fn mark_run(st: &AppState, key: &str, date: &str, summary: &str) {
    write_entry(
        st,
        key,
        json!({
            "last_run_date": date,
            "last_run_ts": chrono::Utc::now().timestamp_millis(),
            "last_ok": true,
            "last_summary": summary,
        }),
    );
}

/// 失败：记失败时间戳 + 连续失败计数（退避用），不写 last_run_date（冷却后当天自动重试）。
/// 距上次失败 ≥24h 视为跨天新鲜失败，streak 重置为 1（昨日残留不抬高今日首败冷却）
fn mark_fail(st: &AppState, key: &str, summary: &str) {
    let state = load_state(st);
    let prev_ts = state
        .pointer(&format!("/tasks/{key}/last_fail_ts"))
        .and_then(Value::as_i64);
    let prev_streak = state
        .pointer(&format!("/tasks/{key}/fail_streak"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let streak = if prev_ts
        .map(|ts| chrono::Utc::now().timestamp_millis() - ts >= 24 * 3_600_000)
        .unwrap_or(true)
    {
        1
    } else {
        prev_streak + 1
    };
    write_entry(
        st,
        key,
        json!({
            "last_fail_ts": chrono::Utc::now().timestamp_millis(),
            "fail_streak": streak,
            "last_ok": false,
            "last_summary": summary,
        }),
    );
}

/// 关闭态摘要落盘（issue #220 P1）：wb-checkin 关闭不再完全静默，状态页/排查
/// 日志可见原因。仅在摘要变化时写（tick 每 60s 一轮，原样重写是无谓落库）；
/// 合并写入（审查修复）——last_fail_ts 等既有字段保留，重新开启后冷却语义
/// 连续；缺失条目场景由 write_entry 落整对象，mark_run/mark_fail 仍会自然重建
fn mark_skip_note(st: &AppState, key: &str, summary: &str) {
    let state = load_state(st);
    let cur = state
        .pointer(&format!("/tasks/{key}/last_summary"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if cur == summary {
        return;
    }
    // 审查修复：write_entry 是 tasks[key]=entry 整体覆盖（C6 注释明言字段丢失
    // 风险），直接写 {last_summary} 会抹掉 last_fail_ts（失败冷却）/last_ok/
    // last_run_ts——关→开后会绕过冷却重试、当日已签重复跑。改为读现有 entry
    // 合并写回，其余字段原样保留
    let mut entry = state
        .pointer(&format!("/tasks/{key}"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = entry.as_object_mut() {
        obj.insert("last_summary".to_string(), json!(summary));
    }
    write_entry(st, key, entry);
}

fn write_entry(st: &AppState, key: &str, entry: Value) {
    let mut root = load_state(st);
    if let Some(obj) = root.as_object_mut() {
        let tasks = obj.entry("tasks".to_string()).or_insert_with(|| json!({}));
        tasks[key] = entry;
    }
    // C6（审查）：落库失败补日志不静默——last_run_date 丢失 → 当日任务重复执行；
    // last_fail_ts 丢失 → 失败冷却失效引发重试风暴。保持不 panic
    if let Err(e) = crate::store::db(&st.data_dir).kv_set("scheduler_state", &root) {
        fs_utils::app_log(&st.data_dir, &format!("[调度器] 状态落库失败({key}): {e}"));
    }
}

/// 定时任务完成推送（issue #222）白名单：仅奖励型任务（漏跑=丢收益的签到/成长）。
/// Daily 语义 mark_run 关闭当日重复触发，保证每任务至多推送 1 次/日（全开 ≤6 条）；
/// 恒开的快照/续期/同步类任务频率高（credits 类默认每 2h、续期每 6h）且无用户
/// 可操作收益，成功推送纯噪声且挤占渠道免费额度（Server酱 每日 5 条），不推。
fn success_pushable(task_key: &str) -> bool {
    matches!(
        task_key,
        "trae-checkin" | "wb-checkin" | "qoder-checkin" | "buddy-ai-checkin" | "doubao-checkin" | "codearts-checkin" | "wb-growth"
    )
}

/// 空 uid 导入缺陷日志按日去重（审查修复）：trae-checkin 每 60s 一 tick 且随机
/// 模式 fix 任务每 tick 都触发，不 dedup 会刷屏；每日首见落一行
fn log_empty_uid_defect_daily(st: &AppState, msg: &str) {
    static LAST: std::sync::Mutex<Option<(String,)>> = std::sync::Mutex::new(None);
    let today = crate::checkin_results::today_key();
    let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().map(|(d,)| d.as_str()) != Some(today.as_str()) {
        *g = Some((today,));
        fs_utils::app_log(&st.data_dir, msg);
    }
}

/// 随机签到模式（tasks/random_checkin.rs）：轮次完成后仍有未到期账号 →
/// 附加 skipped_pending_random（tick 据此不 mark_run、静默，下一 tick 继续
/// 处理后续时段账号）；pending=0 不动载荷（最后一轮正常 mark_run 关闭当日）
fn attach_random_pending(v: &mut Value, pending: usize, label: &str) {
    if pending == 0 {
        return;
    }
    if let Some(obj) = v.as_object_mut() {
        obj.insert("skipped_pending_random".to_string(), json!(true));
        obj.insert(
            "skipped".to_string(),
            json!(format!("{label}随机签到：到期账号已处理，{pending} 个账号未到随机时刻")),
        );
    }
}

/// 结果 JSON → 单行摘要（签到轮次取 ok/already/failed 计数，其余截断展示；
/// mac 保留 2 参（task_key）形态：豆包布尔 ok 轮次分支与 buddy-ai「已签」
/// 文案按任务收窄（macos_main 合并审查 Low），上游单参调用点已适配）
fn summarize(v: &Value, task_key: &str) -> String {
    if v.is_object() {
        let get = |k: &str| v.get(k).and_then(Value::as_i64);
        if let (Some(o), Some(a), Some(f)) = (get("ok"), get("already"), get("failed")) {
            // 上游「打卡」→「签到」文案统一后 buddy-ai 与国内口径一致，不再分支
            let unit = "已签";
            // 审查修复：skip（体验版未满足资格，issue #223）单列展示——否则
            // skip-only 轮次推送「成功 0，已签 0，失败 0」全 0 数字误导
            let mut s = format!("成功 {o}，{unit} {a}，失败 {f}");
            // 跳过合计（未满足资格 + 无签到任务，均为确定性跳过非失败）
            let sk = get("skipped_ineligible").unwrap_or(0) + get("skipped_empty_campaigns").unwrap_or(0);
            if sk > 0 {
                s.push_str(&format!("，跳过 {sk}"));
            }
            return s;
        }
        // 豆包每日签到（ok 为 bool、计数为 success/already/failed，与额度巡检同构但
        // 无 exhausted 且多 already/reward_total——须先于巡检分支匹配，否则误标
        // 「巡检/额度耗尽」且 already 计数丢失）
        if task_key == "doubao-checkin" {
            if let (Some(true), Some(succ), Some(alr), Some(fail)) = (
                v.get("ok").and_then(Value::as_bool),
                get("success"),
                get("already"),
                get("failed"),
            ) {
                let reward = get("reward_total").unwrap_or(0);
                return format!("签到成功 {succ}，已签 {alr}，失败 {fail}，新增额度 +{reward}");
            }
        }
        // 豆包额度巡检（ok 为 bool、计数为 success/failed/exhausted，3.8.5 审查 L2：
        // 旧逻辑只认 i64 ok 三元组，巡检轮次落入 JSON 截断展示、明细不可读）。
        // macos_main：本分支须先于 key=value 摘要（main 3.9.4 引入）——布尔 ok 轮次
        // 有计数字段，中文可读摘要优于 key=value 罗列；无计数字段对象仍走 key=value
        // macos_main 合并审查 Low：加 task_key 收窄（与上方 doubao-checkin 分支同法）
        // ——防未来任务结果恰好含 bool ok=true + i64 success/failed 组合被误捕为巡检
        if task_key == "doubao-quota" {
            if let (Some(true), Some(succ), Some(fail)) = (
                v.get("ok").and_then(Value::as_bool),
                get("success"),
                get("failed"),
            ) {
                // exhausted 兼容计数与明细数组两种形态（审查修复：run_batch 落
                // Vec<Value> 明细数组，as_i64 取不到 → 摘要恒显「额度耗尽 0」）
                let exh = v.get("exhausted").map_or(0, |e| {
                    e.as_i64()
                        .unwrap_or_else(|| e.as_array().map_or(0, |a| a.len() as i64))
                });
                return format!("巡检成功 {succ}，失败 {fail}，额度耗尽 {exh}");
            }
        }
        // 审查修复：无计数字段的对象改用 key=value 摘要（原实现 JSON 序列化截断
        // 120 字符推送到手机不可读）；嵌套/数组值收窄为 …，整体仍截断 120
        let parts: Vec<String> = v
            .as_object()
            .map(|obj| {
                obj.iter()
                    .take(6)
                    .map(|(k, val)| match val {
                        Value::String(s) => format!("{k}={s}"),
                        Value::Number(n) => format!("{k}={n}"),
                        Value::Bool(b) => format!("{k}={b}"),
                        Value::Null => format!("{k}=null"),
                        _ => format!("{k}=…"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !parts.is_empty() {
            let s = parts.join("，");
            return s.chars().take(120).collect();
        }
    }
    let s = serde_json::to_string(v).unwrap_or_default();
    s.chars().take(120).collect()
}

/// 调度器状态查询（前端/排查用）：任务定义 + 最近一次执行情况
#[tauri::command]
pub fn scheduler_status(st: tauri::State<AppState>) -> Value {
    let raw = load_state(&st);
    let tasks: Vec<Value> = TASKS
        .iter()
        .map(|t| {
            let e = raw.pointer(&format!("/tasks/{}", t.key)).cloned().unwrap_or(Value::Null);
            // 展示时刻：hourly → 「每小时」；EveryHours(h) → 「每h小时」；关闭 → 「已关闭」；其余 HH:MM
            let time = match sched_plan(&st, t) {
                SchedPlan::Hourly => "每小时".to_string(),
                SchedPlan::EveryHours(h) => format!("每{h}小时"),
                SchedPlan::EveryDays(d) => format!("每{d}天"),
                SchedPlan::Daily(hhmm) => hhmm,
                SchedPlan::Skip => "已关闭".to_string(),
            };
            json!({
                "key": t.key,
                "name": t.name,
                "time": time,
                "last_run_date": e.get("last_run_date").cloned().unwrap_or(Value::Null),
                "last_run_ts": e.get("last_run_ts").cloned().unwrap_or(Value::Null),
                "last_fail_ts": e.get("last_fail_ts").cloned().unwrap_or(Value::Null),
                "last_ok": e.get("last_ok").cloned().unwrap_or(Value::Null),
                "last_summary": e.get("last_summary").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    json!({ "tasks": tasks })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state(tag: &str) -> AppState {
        let dir = std::env::temp_dir()
            .join(format!("aiwork_sched_renew_test_{tag}_{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("data"));
        AppState {
            data_dir: dir,
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            doubao_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    fn renew_task() -> &'static SchedTask {
        TASKS.iter().find(|t| t.key == "trae-renew").unwrap()
    }

    fn seed_settings(st: &AppState, enabled: bool, hhmm: &str) {
        crate::store::db(&st.data_dir)
            .kv_set("app_settings", &json!({ "jwt_renew_enabled": enabled, "jwt_renew_hhmm": hhmm }))
            .unwrap();
    }

    /// 成长调度配置种子（wb_growth_enabled/wb_growth_hhmm → app_settings kv）
    fn seed_growth_settings(st: &AppState, enabled: bool, hhmm: &str) {
        crate::store::db(&st.data_dir)
            .kv_set("app_settings", &json!({ "wb_growth_enabled": enabled, "wb_growth_hhmm": hhmm }))
            .unwrap();
    }

    /// 默认（无 kv）：零值回填链路保证「默认开」（issue #27 语义）；
    /// P2（issue #201）：kind 改 "renew" → 每 6 小时（hhmm 不再参与调度判定）
    #[test]
    fn renew_plan_default_enabled_every_hours() {
        let st = temp_state("dflt");
        assert!(matches!(sched_plan(&st, renew_task()), SchedPlan::EveryHours(6)));
        assert!(enabled(&st, "trae-renew"), "默认应启用续期任务");
    }

    /// 瞬时冷却补打计数：bump/reset 必须共享同一张表（审查教训——usage.rs 曾因
    /// 两函数各持函数局部 static 导致写者与读者分表、节流恒失效），且 reset 后
    /// 重新从 1 起算
    #[test]
    fn transient_skip_streak_bump_reset_share_one_registry() {
        let key = "transient-streak-test";
        transient_skip_streak_reset(key);
        assert_eq!(transient_skip_streak_bump(key), 1);
        assert_eq!(transient_skip_streak_bump(key), 2);
        assert_eq!(transient_skip_streak_bump(key), 3);
        transient_skip_streak_reset(key);
        assert_eq!(transient_skip_streak_bump(key), 1, "reset 后应重新起算");
        transient_skip_streak_reset(key);
    }

    /// 显式配置开关与时刻：开关仍生效（hhmm 不影响 EveryHours 判定，保留 kv 兼容）
    #[test]
    fn renew_plan_ignores_hhmm_setting() {
        let st = temp_state("cfg");
        seed_settings(&st, true, "07:30");
        assert!(matches!(sched_plan(&st, renew_task()), SchedPlan::EveryHours(6)));
    }

    /// 非法配置不致命：enabled 走默认；hhmm 已不参与调度判定，非法值不影响计划
    #[test]
    fn renew_plan_invalid_hhmm_still_every_hours() {
        for bad in ["24:00", "9:00", "07:60", "abc", "0730"] {
            let st = temp_state("bad");
            seed_settings(&st, true, bad);
            assert!(matches!(sched_plan(&st, renew_task()), SchedPlan::EveryHours(6)), "非法值 {bad:?} 不影响 EveryHours 计划");
        }
    }

    /// 前后空白容忍：trim 后 enabled 语义不变（hhmm 不再参与判定，保留用例防回归）
    #[test]
    fn renew_plan_whitespace_hhmm_still_every_hours() {
        let st = temp_state("trim");
        seed_settings(&st, true, " 08:15 ");
        assert!(matches!(sched_plan(&st, renew_task()), SchedPlan::EveryHours(6)));
    }

    /// 续期时刻配置不外溢：其他任务（wb-checkin）仍用内置 09:10
    #[test]
    fn other_tasks_ignore_renew_settings() {
        let st = temp_state("other");
        seed_settings(&st, true, "07:30");
        let wb = TASKS.iter().find(|t| t.key == "wb-checkin").unwrap();
        assert_eq!(effective_hhmm(&st, wb), "09:10");
    }

    /// WorkBuddy 每日成长：默认 09:00 + 默认开；合法覆盖生效；非法回退；显式关闭
    #[test]
    fn wb_growth_default_and_settings() {
        let st = temp_state("wbg");
        let growth = || TASKS.iter().find(|t| t.key == "wb-growth").unwrap();
        assert_eq!(effective_hhmm(&st, growth()), "09:00");
        assert!(enabled(&st, "wb-growth"), "成长调度默认启用");
        seed_growth_settings(&st, true, "08:20");
        assert_eq!(effective_hhmm(&st, growth()), "08:20");
        seed_growth_settings(&st, true, "25:00");
        assert_eq!(effective_hhmm(&st, growth()), "09:00", "非法时刻回退默认");
    }

    #[test]
    fn wb_growth_disabled_skipped() {
        let st = temp_state("wgoff");
        seed_growth_settings(&st, false, "09:00");
        assert!(!enabled(&st, "wb-growth"));
    }

    /// 夜间重任务窗口错峰（卡死修复）：23:30–23:55 用 NIGHT_STAGGER_SECS，
    /// 其余时段用 TICK_STAGGER_SECS。边界取左闭右开（23:55 起恢复正常间隔）。
    #[test]
    fn stagger_secs_night_window() {
        assert_eq!(stagger_secs("23:29"), TICK_STAGGER_SECS);
        assert_eq!(stagger_secs("23:30"), NIGHT_STAGGER_SECS);
        assert_eq!(stagger_secs("23:45"), NIGHT_STAGGER_SECS);
        assert_eq!(stagger_secs("23:54"), NIGHT_STAGGER_SECS);
        assert_eq!(stagger_secs("23:55"), TICK_STAGGER_SECS);
        assert_eq!(stagger_secs("00:05"), TICK_STAGGER_SECS);
        assert_eq!(stagger_secs("09:00"), TICK_STAGGER_SECS);
    }

    /// Qoder 会话流水定时合并：默认开 + 每 6 小时（compact 档，hhmm 不参与判定）；
    /// 显式关闭后 Skip
    #[test]
    fn qoder_sessions_compact_plan() {
        let st = temp_state("qcompact");
        let t = || TASKS.iter().find(|t| t.key == "qoder-sessions-compact").unwrap();
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(6)));
        let set = |v: Value| crate::store::db(&st.data_dir).kv_set("app_settings", &v).unwrap();
        set(json!({ "qoder_sessions_compact_enabled": false }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::Skip));
        set(json!({ "qoder_sessions_compact_enabled": true, "qoder_sessions_compact_hhmm": "03:10" }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(6)), "hhmm 不参与 EveryHours 判定");
    }

    /// 显式关闭：enabled() 返回 false（环境配置页开关关闭后调度器跳过）
    #[test]
    fn enabled_false_when_disabled() {
        let st = temp_state("off");
        seed_settings(&st, false, "09:00");
        assert!(!enabled(&st, "trae-renew"));
    }

    /// 豆包调度开关（issue #147）：无 kv 回填链路默认开；显式关闭后 enabled=false 且计划 Skip
    #[test]
    fn doubao_switches_default_on_and_disabled_skips() {
        let st = temp_state("doubao_sw");
        assert!(enabled(&st, "doubao-keepalive"), "豆包续期调度默认启用");
        assert!(enabled(&st, "doubao-quota"), "豆包额度巡检默认启用");
        let keep = || TASKS.iter().find(|t| t.key == "doubao-keepalive").unwrap();
        let quota = || TASKS.iter().find(|t| t.key == "doubao-quota").unwrap();
        assert!(matches!(sched_plan(&st, keep()), SchedPlan::Daily(_)));
        crate::store::db(&st.data_dir)
            .kv_set("app_settings", &json!({ "doubao_keepalive_enabled": false, "doubao_quota_enabled": false }))
            .unwrap();
        assert!(!enabled(&st, "doubao-keepalive"));
        assert!(!enabled(&st, "doubao-quota"));
        assert!(matches!(sched_plan(&st, keep()), SchedPlan::Skip));
        assert!(matches!(sched_plan(&st, quota()), SchedPlan::Skip));
    }

    /// Trae 签到开关（issue #255）：无 kv 回填链路默认开；显式关闭后 enabled=false
    /// 且计划 Skip（CLI 计划任务 run_cli_task 同源判定，本用例守住调度器侧）
    #[test]
    fn trae_checkin_enabled_default_on_and_disabled_skips() {
        let st = temp_state("trae_sw");
        assert!(enabled(&st, "trae-checkin"), "Trae 签到调度默认启用");
        let task = || TASKS.iter().find(|t| t.key == "trae-checkin").unwrap();
        assert!(matches!(sched_plan(&st, task()), SchedPlan::Daily(_)));
        crate::store::db(&st.data_dir)
            .kv_set("app_settings", &json!({ "trae_checkin_enabled": false }))
            .unwrap();
        assert!(!enabled(&st, "trae-checkin"));
        assert!(matches!(sched_plan(&st, task()), SchedPlan::Skip));
        // 用户显式关闭后 hhmm 保持非空（"09:00"），零值回填不会重新打开开关
        let s = st.settings();
        assert!(!s.trae_checkin_enabled && s.trae_checkin_hhmm == "09:00");
    }

    /// 豆包保活前置检查（issue #147）：空账号池 → 返回跳过原因，不触发六级 exe 发现
    #[test]
    fn doubao_keepalive_skip_reason_empty_pool() {
        let st = temp_state("doubao_sk");
        assert_eq!(
            crate::tasks::doubao_keepalive_skip_reason(&st).as_deref(),
            Some("无豆包账号")
        );
    }

    /// CodeArts 官方用量同步调度计划：默认 daily 23:50；模式存 codearts_settings——
    /// off 关闭 / every_hours 每 N 小时 / daily 时刻可改；非法模式回退 every_hours
    #[test]
    fn codearts_usage_sync_plan() {
        let st = temp_state("ca_usage");
        let t = || TASKS.iter().find(|t| t.key == "codearts-usage-sync").unwrap();
        let set = |v: Value| {
            crate::store::db(&st.data_dir).kv_set("codearts_settings", &v).unwrap();
        };
        // 默认（无 kv）：daily 模式，时刻取任务默认 23:50
        assert!(matches!(sched_plan(&st, t()), SchedPlan::Daily(hhmm) if hhmm == "23:50"));
        assert!(enabled(&st, "codearts-usage-sync"));
        // off → Skip 且 enabled=false
        set(json!({ "usage_sync_mode": "off" }));
        assert!(!enabled(&st, "codearts-usage-sync"));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::Skip));
        // every_hours 每 2 小时（默认间隔，本任务未提供 hours 配置）；非法模式回退 every_hours
        set(json!({ "usage_sync_mode": "every_hours", "usage_sync_hhmm": "09:00" }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(2)));
        set(json!({ "usage_sync_mode": "weekly" }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(2)));
        // daily 时刻可改；非法时刻回退任务默认
        set(json!({ "usage_sync_mode": "daily", "usage_sync_hhmm": "06:30" }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::Daily(hhmm) if hhmm == "06:30"));
        set(json!({ "usage_sync_mode": "daily", "usage_sync_hhmm": "99:99" }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::Daily(hhmm) if hhmm == "23:50"));
    }

    /// CodeArts 凭证续期开关（codearts_settings.token_renew_enabled）：默认开；
    /// 显式关闭后 Skip 且 enabled=false
    #[test]
    fn codearts_refresh_plan() {
        let st = temp_state("ca_refresh");
        let t = || TASKS.iter().find(|t| t.key == "codearts-refresh").unwrap();
        // 默认间隔 1h（issue #236：STS 有效期约 2h，1h 保证过期前必被 tick 覆盖）
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(1)));
        assert!(enabled(&st, "codearts-refresh"));
        crate::store::db(&st.data_dir)
            .kv_set("codearts_settings", &json!({ "token_renew_enabled": false }))
            .unwrap();
        assert!(!enabled(&st, "codearts-refresh"));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::Skip));
    }

    /// CodeArts 续期调度间隔可配（issue #236）：codearts_settings.token_renew_interval_hours
    /// 默认 1h（STS 有效期约 2h）；非法值 clamp 回 1..=6，且只影响 codearts-refresh，
    /// 不波及同 kind 的 qoder-refresh（mac 侧可配 1..=24h，不受 codearts_settings 影响）
    #[test]
    fn codearts_refresh_interval_configurable() {
        let st = temp_state("ca_refresh_iv");
        let t = || TASKS.iter().find(|t| t.key == "codearts-refresh").unwrap();
        let qoder = || TASKS.iter().find(|t| t.key == "qoder-refresh").unwrap();
        let set = |v: Value| {
            crate::store::db(&st.data_dir).kv_set("codearts_settings", &v).unwrap();
        };
        // 默认 1 小时
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(1)));
        // 合法值生效（6 = 旧行为上限）
        set(json!({ "token_renew_interval_hours": 6 }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(6)));
        // 越界 clamp（0 → 1；99 → 6）
        set(json!({ "token_renew_interval_hours": 0 }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(1)));
        set(json!({ "token_renew_interval_hours": 99 }));
        assert!(matches!(sched_plan(&st, t()), SchedPlan::EveryHours(6)));
        // 隔离性：qoder-refresh 不受 codearts_settings 影响——mac 侧走
        // app_settings.qoder_token_renew_interval_hours（默认 6h）
        crate::store::db(&st.data_dir)
            .kv_set("app_settings", &json!({ "qoder_token_renew_enabled": true }))
            .unwrap();
        assert!(matches!(sched_plan(&st, qoder()), SchedPlan::EveryHours(6)));
    }

    /// 豆包额度巡检空池跳过（issue #147）：`{"ok":true,"skipped":...}` 惯例，不返 Err
    #[test]
    fn doubao_quota_empty_pool_skips() {
        let st = temp_state("doubao_qsk");
        let out = crate::tasks::doubao_quota::run_batch(&st).unwrap();
        assert_eq!(out.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(
            out.get("skipped_empty_pool").and_then(Value::as_str),
            Some("无豆包账号")
        );
    }

    /// 3.8.5 审查修复（L2）：豆包巡检结果（bool ok + success/failed/exhausted）
    /// 走可读摘要分支，不再落入 JSON 截断展示；签到类 i64 三元组不受影响
    #[test]
    fn summarize_doubao_quota_bool_ok() {
        let v = json!({ "ok": true, "mode": "all", "total": 4, "success": 3, "failed": 1, "exhausted": 2 });
        assert_eq!(summarize(&v, "doubao-quota"), "巡检成功 3，失败 1，额度耗尽 2");
        let v2 = json!({ "ok": true, "success": 1, "failed": 0 });
        assert_eq!(summarize(&v2, "doubao-quota"), "巡检成功 1，失败 0，额度耗尽 0");
        // exhausted 为明细数组时取长度计数（审查修复：数组 as_i64 取不到曾恒显 0）
        let v4 = json!({ "ok": true, "success": 2, "failed": 0, "exhausted": [{"user_id": "u1"}, {"user_id": "u2"}] });
        assert_eq!(summarize(&v4, "doubao-quota"), "巡检成功 2，失败 0，额度耗尽 2");
        // 签到类 ok/already/failed（i64）仍走第一分支
        let v3 = json!({ "ok": 2, "already": 1, "failed": 0 });
        assert_eq!(summarize(&v3, "trae-checkin"), "成功 2，已签 1，失败 0");
    }

    /// 看板同步/模型同步的调度计划：默认 every_hours 每2小时（issue #82）；
    /// hourly/daily 生效；off 关闭；非法值回退 every_hours；间隔小时数可手工设置并 clamp；
    /// 模型同步默认开、时刻可改、关闭后 Skip
    #[test]
    fn sched_plan_credits_and_models() {
        let st = temp_state("plan");
        let wb_credits = || TASKS.iter().find(|t| t.key == "wb-credits-snapshot").unwrap();
        let trae_models = || TASKS.iter().find(|t| t.key == "trae-models-sync").unwrap();
        let set = |v: Value| crate::store::db(&st.data_dir).kv_set("app_settings", &v).unwrap();
        // 默认（无 kv）：every_hours 每 2 小时；模型同步仍 daily + 内置时刻
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::EveryHours(2)), "Buddy 默认每2小时");
        assert!(matches!(sched_plan(&st, trae_models()), SchedPlan::Daily(h) if h == "05:40"));
        // hourly 生效
        set(json!({ "wb_credits_sync_mode": "hourly" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::Hourly));
        // every_hours 显式 + 手工间隔
        set(json!({ "wb_credits_sync_mode": "every_hours", "wb_credits_sync_hours": "6" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::EveryHours(6)));
        // 间隔非法回退 2；越界经 state clamp 到 24
        set(json!({ "wb_credits_sync_mode": "every_hours", "wb_credits_sync_hours": "abc" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::EveryHours(2)));
        set(json!({ "wb_credits_sync_mode": "every_hours", "wb_credits_sync_hours": "99" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::EveryHours(24)));
        // daily 模式走配置时刻
        set(json!({ "wb_credits_sync_mode": "daily" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::Daily(h) if h == "23:30"));
        // off 关闭（enabled=false → Skip）
        set(json!({ "wb_credits_sync_mode": "off" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::Skip));
        // 非法模式回退 every_hours（credits_sync_mode 兜底）
        set(json!({ "wb_credits_sync_mode": "weekly" }));
        assert!(matches!(sched_plan(&st, wb_credits()), SchedPlan::EveryHours(2)));
        // Trae 看板同步（issue #82）：默认 every_hours——积分快照与消耗明细（trae-usage-sync）均每2小时
        let trae_credits = || TASKS.iter().find(|t| t.key == "trae-credits-snapshot").unwrap();
        let trae_usage = || TASKS.iter().find(|t| t.key == "trae-usage-sync").unwrap();
        assert!(matches!(sched_plan(&st, trae_credits()), SchedPlan::EveryHours(2)), "Trae 默认每2小时");
        assert!(
            matches!(sched_plan(&st, trae_usage()), SchedPlan::EveryHours(2)),
            "消耗明细跟随 every_hours"
        );
        // daily 模式：积分快照走配置时刻（23:40），消耗明细内置 23:50 错峰
        set(json!({ "trae_credits_sync_mode": "daily" }));
        assert!(matches!(sched_plan(&st, trae_credits()), SchedPlan::Daily(h) if h == "23:40"));
        assert!(matches!(sched_plan(&st, trae_usage()), SchedPlan::Daily(h) if h == "23:50"));
        // Trae 手工间隔
        set(json!({ "trae_credits_sync_mode": "every_hours", "trae_credits_sync_hours": "3" }));
        assert!(matches!(sched_plan(&st, trae_usage()), SchedPlan::EveryHours(3)));
        // off 同时关闭积分快照与消耗明细
        set(json!({ "trae_credits_sync_mode": "off" }));
        assert!(matches!(sched_plan(&st, trae_credits()), SchedPlan::Skip));
        assert!(matches!(sched_plan(&st, trae_usage()), SchedPlan::Skip));
        // 非法模式回退 Trae 默认 every_hours
        set(json!({ "trae_credits_sync_mode": "weekly" }));
        assert!(matches!(sched_plan(&st, trae_usage()), SchedPlan::EveryHours(2)));
        // Qoder 积分数据同步（同款四模式）：默认（无 kv mode 字段→state 按旧 enabled=true 派生）
        // every_hours 每2小时；hourly/daily/every_hours/off 显式生效
        let qoder_credits = || TASKS.iter().find(|t| t.key == "qoder-credits-snapshot").unwrap();
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::EveryHours(2)), "Qoder 默认每2小时");
        set(json!({ "qoder_credits_sync_mode": "hourly" }));
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::Hourly));
        set(json!({ "qoder_credits_sync_mode": "every_hours", "qoder_credits_sync_hours": "5" }));
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::EveryHours(5)));
        set(json!({ "qoder_credits_sync_mode": "daily" }));
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::Daily(h) if h == "23:40"));
        set(json!({ "qoder_credits_sync_mode": "daily", "qoder_credits_sync_hhmm": "06:30" }));
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::Daily(h) if h == "06:30"));
        set(json!({ "qoder_credits_sync_mode": "off" }));
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::Skip));
        // 旧数据迁移：无 mode 字段 + enabled=false → state 派生 off（关闭态不丢失）
        set(json!({ "qoder_credits_sync_enabled": false }));
        assert!(matches!(sched_plan(&st, qoder_credits()), SchedPlan::Skip), "旧关闭态迁移为 off");
        // 模型同步时刻覆盖 + 显式关闭
        set(json!({ "trae_models_sync_hhmm": "06:10" }));
        assert!(matches!(sched_plan(&st, trae_models()), SchedPlan::Daily(h) if h == "06:10"));
        set(json!({ "trae_models_sync_enabled": false }));
        assert!(matches!(sched_plan(&st, trae_models()), SchedPlan::Skip));
    }

    /// 看板联动平台映射（issue #61 + 审查修复）：四个看板数据任务分别 emit
    /// buddy/trae/qoder/buddy-ai；凭证刷新与签到类任务不属于看板数据同步，不得误 emit
    #[test]
    fn board_platform_maps_board_tasks_only() {
        assert_eq!(board_platform("wb-credits-snapshot"), Some("buddy"));
        assert_eq!(board_platform("trae-credits-snapshot"), Some("trae"));
        assert_eq!(board_platform("trae-usage-sync"), Some("trae"));
        assert_eq!(board_platform("qoder-credits-snapshot"), Some("qoder"));
        assert_eq!(board_platform("buddy-ai-credits-sync"), Some("buddy-ai"));
        assert_eq!(board_platform("codearts-credits-snapshot"), Some("codearts"));
        assert_eq!(board_platform("codearts-usage-sync"), Some("codearts"));
        assert_eq!(board_platform("qoder-refresh"), None);
        assert_eq!(board_platform("qoder-checkin"), None);
        assert_eq!(board_platform("buddy-ai-checkin"), None);
        assert_eq!(board_platform("buddy-ai-renew"), None);
        assert_eq!(board_platform("codearts-refresh"), None);
        assert_eq!(board_platform("codearts-checkin"), None);
    }

    /// 失败退避（issue #66 健壮性④）：无记录/首败 30 分钟起步，连续失败 ×2
    /// 30→60→120 封顶；负值 streak 兜底按 0；mark_run 成功整体覆盖条目清零计数
    #[test]
    fn retry_cooldown_backoff_and_streak_reset() {
        let st = temp_state("backoff");
        let key = "qoder-checkin";
        // 无记录：30 分钟起步
        assert_eq!(retry_cooldown_ms(&st, key), 30 * 60_000);
        // 连续失败 1/2/3/4 次：30/60/120/120（封顶）
        let mut total = 0;
        for (n, expect_min) in [(1, 30), (2, 60), (3, 120), (4, 120)] {
            while total < n {
                mark_fail(&st, key, "模拟失败");
                total += 1;
            }
            assert_eq!(
                retry_cooldown_ms(&st, key),
                expect_min * 60_000,
                "连续失败 {n} 次后冷却应为 {expect_min} 分钟"
            );
        }
        // streak 确实持久化到状态
        assert_eq!(
            load_state(&st).pointer(&format!("/tasks/{key}/fail_streak")).and_then(Value::as_i64),
            Some(4)
        );
        // 成功 mark_run 整体覆盖条目 → fail_streak 消失，冷却回 30 分钟
        mark_run(&st, key, "2026-10-07", "成功 1，已签 0，失败 0");
        assert_eq!(retry_cooldown_ms(&st, key), 30 * 60_000);
        assert_eq!(
            load_state(&st).pointer(&format!("/tasks/{key}/last_fail_ts")).and_then(Value::as_i64),
            None,
            "mark_run 应清掉 last_fail_ts"
        );
        // 手写负值 streak（脏数据）：兜底按 0 → 30 分钟
        let mut root = load_state(&st);
        root["tasks"][key]["fail_streak"] = json!(-7);
        crate::store::db(&st.data_dir).kv_set("scheduler_state", &root).unwrap();
        assert_eq!(retry_cooldown_ms(&st, key), 30 * 60_000);
    }

    /// 跨天新鲜失败（审查修复）：距上次失败 ≥24h 时 streak 重置为 1，
    /// 昨日残留不抬高今日首败冷却；24h 内连续失败照旧累计
    #[test]
    fn mark_fail_resets_streak_after_24h() {
        let st = temp_state("backoff24h");
        let key = "wb-checkin";
        // 伪造昨日失败残留：streak=3 + 25h 前的失败时间戳
        let mut root = load_state(&st);
        root["tasks"][key]["fail_streak"] = json!(3);
        root["tasks"][key]["last_fail_ts"] =
            json!(chrono::Utc::now().timestamp_millis() - 25 * 3_600_000);
        crate::store::db(&st.data_dir).kv_set("scheduler_state", &root).unwrap();
        // 跨天首败：streak 重置为 1 → 30 分钟起步
        mark_fail(&st, key, "跨天后首次失败");
        assert_eq!(retry_cooldown_ms(&st, key), 30 * 60_000);
        assert_eq!(
            load_state(&st).pointer(&format!("/tasks/{key}/fail_streak")).and_then(Value::as_i64),
            Some(1)
        );
        // 24h 内连续失败：照旧累计（2 → 60 分钟）
        mark_fail(&st, key, "同日二连失败");
        assert_eq!(retry_cooldown_ms(&st, key), 60 * 60_000);
    }

    // ── 审查修复（第6项）+ #14/#16：buddy-ai 打卡/续期失败连击 ──────────────────

    /// 连击纯函数（issue #134 方案3，整轮粒度）：全轮失败 +1；任一成功清零；
    /// 混合轮不计数；两者皆 0（空池空转）原值不动
    #[test]
    fn buddy_ai_streak_next_rules() {
        // 全轮失败：+1
        assert_eq!(buddy_ai_streak_next(0, 0, 2), 1);
        assert_eq!(buddy_ai_streak_next(2, 0, 1), 3);
        // 任一成功（含 already）：清零
        assert_eq!(buddy_ai_streak_next(2, 1, 0), 0);
        // 混合（部分成功）：不计数——按「任一成功清零」归零，绝不 +1
        assert_eq!(buddy_ai_streak_next(2, 1, 1), 0);
        assert_eq!(buddy_ai_streak_next(2, 3, 2), 0);
        // 两者皆 0（空池空转）：原值不动
        assert_eq!(buddy_ai_streak_next(4, 0, 0), 4);
        assert_eq!(buddy_ai_streak_next(0, 0, 0), 0);
    }

    /// 连击纯函数（#14 新语义）：单账号粒度——本轮 success/already 清零，否则 +1。
    /// 原 buddy_ai_streak_next（整轮粒度、任一成功即清零）单测固化「混合轮清零」，
    /// 但该语义使永久失效账号混在健康账号中时连击永不达阈值（全天 30 分钟重试
    /// 空转、当日暂停永不触发）——按账号粒度重写：混合轮中失效账号照常累计，
    /// 健康账号照常清零，互不影响
    #[test]
    fn buddy_ai_acct_streak_next_rules() {
        // 失败：+1
        assert_eq!(buddy_ai_acct_streak_next(0, false), 1);
        assert_eq!(buddy_ai_acct_streak_next(2, false), 3);
        // 本轮 success/already：清零
        assert_eq!(buddy_ai_acct_streak_next(2, true), 0);
        assert_eq!(buddy_ai_acct_streak_next(0, true), 0);
    }

    /// 连击聚合（#14）：混合轮中失效账号逐轮累计至阈值并列入 dead，健康账号
    /// 同轮清零互不影响；连击中断（恢复成功）后重新从 0 累计
    #[test]
    fn buddy_ai_acct_streaks_apply_mixed_rounds() {
        let mut map = std::collections::HashMap::new();
        let ev = |id: &str, status: &str| {
            json!({ "id": id, "status": status })
        };
        // 第 1 轮：A 失败、B 成功 → A=1、B 移除
        let dead = buddy_ai_acct_streaks_apply(
            &mut map,
            &[ev("A", "fail"), ev("B", "success")],
            BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT as u32,
        );
        assert!(dead.is_empty());
        assert_eq!(map.get("A"), Some(&1));
        assert!(!map.contains_key("B"), "健康账号不留在连击表");
        // 第 2 轮：A 再失败 → A=2；同轮 C already（混合轮失效账号仍累计——旧
        // 整轮语义在此轮清零，正是 #14 修复点）
        let dead = buddy_ai_acct_streaks_apply(
            &mut map,
            &[ev("A", "fail"), ev("C", "already")],
            BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT as u32,
        );
        assert!(dead.is_empty());
        assert_eq!(map.get("A"), Some(&2));
        // 第 3 轮：A 三连败达阈值 → 进 dead；B 成功事件照常清零
        let dead = buddy_ai_acct_streaks_apply(
            &mut map,
            &[ev("A", "fail"), ev("B", "success")],
            BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT as u32,
        );
        assert_eq!(dead, vec!["A".to_string()]);
        // 恢复成功：连击清零，不再进 dead
        let dead = buddy_ai_acct_streaks_apply(&mut map, &[ev("A", "success")], 3);
        assert!(dead.is_empty());
        assert!(!map.contains_key("A"));
        // 事件缺 id / 空 id：跳过不计
        let dead = buddy_ai_acct_streaks_apply(
            &mut map,
            &[json!({ "status": "fail" }), ev("", "fail")],
            1,
        );
        assert!(dead.is_empty());
    }

    /// 连击 kv 持久化 + 跨日重置：date == 今日读回计数值；date ≠ 今日（跨日）从 0 起；
    /// 无记录/损坏文档兜底 0（打卡与 renew 各自独立键位，#16）
    #[test]
    fn buddy_ai_checkin_streak_persist_and_day_reset() {
        let st = temp_state("buddy_streak");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        // 无记录：0
        assert_eq!(buddy_ai_checkin_streak(&st, &today), 0);
        // 写入后同日读回；计数与日期同一把写入（文档双字段齐备）
        buddy_ai_checkin_streak_save(&st, &today, 2);
        assert_eq!(buddy_ai_checkin_streak(&st, &today), 2);
        let raw: Value = crate::store::db(&st.data_dir).kv_get(BUDDY_AI_CHECKIN_STREAK_KEY);
        assert_eq!(raw.get("streak").and_then(Value::as_i64), Some(2));
        assert_eq!(raw.get("date").and_then(Value::as_str), Some(today.as_str()));
        // 跨日：日期 ≠ 今日 → 从 0 起（昨日残留不计入今日）
        buddy_ai_checkin_streak_save(&st, "2026-01-01", 3);
        assert_eq!(buddy_ai_checkin_streak(&st, &today), 0);
        // 损坏文档（非 JSON）：兜底 0
        crate::store::db(&st.data_dir)
            .kv_set_raw(BUDDY_AI_CHECKIN_STREAK_KEY, "not-json")
            .unwrap();
        assert_eq!(buddy_ai_checkin_streak(&st, &today), 0);
    }

    /// 调度分支门禁：连续 ≥3 整轮全败 → run_task 返回 skipped_fail_streak 当日暂停，
    /// 不再执行打卡轮（门禁在 run_checkin_round 之前返回，测试无网络调用）
    #[test]
    fn buddy_ai_checkin_gate_skips_at_streak_limit() {
        let st = temp_state("buddy_gate");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        buddy_ai_checkin_streak_save(&st, &today, BUDDY_AI_CHECKIN_FAIL_STREAK_LIMIT);
        let v = run_task("buddy-ai-checkin", &st, None, &mut BuddyAiAcctFailStreaks::default(), None)
            .expect("门禁跳过应为 Ok");
        assert_eq!(v.get("skipped_fail_streak").and_then(Value::as_bool), Some(true));
        assert!(
            v.get("skipped").and_then(Value::as_str).unwrap_or("").contains("当日暂停"),
            "跳过文案应说明当日暂停语义"
        );
    }

    /// 审查 #16：buddy-ai-renew 全败轮连击熔断——Err 轮逐次累计，达阈值后门禁
    /// 返回 skipped_fail_streak 当日暂停（不执行续期轮）；成功/空转轮清零连击
    #[test]
    fn buddy_ai_renew_streak_circuit_breaker() {
        let st = temp_state("buddy_renew_cb");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        // 前两轮全败（模拟：直接写连击值，覆盖 Err 分支的 save 语义）
        day_scoped_streak_save(&st, BUDDY_AI_RENEW_STREAK_KEY, &today, 2);
        // 第 3 轮全败：Err 分支累计至 3（门禁阈值）——此后暂停
        //（不实际执行续期轮：空池 renew 返回 Ok(skipped)，此处仅验连击语义）
        day_scoped_streak_save(&st, BUDDY_AI_RENEW_STREAK_KEY, &today, 3);
        assert_eq!(day_scoped_streak(&st, BUDDY_AI_RENEW_STREAK_KEY, &today), 3);
        // 达阈值 → 门禁跳过（Ok + skipped_fail_streak，不执行任务体）
        let v = run_task("buddy-ai-renew", &st, None, &mut BuddyAiAcctFailStreaks::default(), None)
            .expect("熔断门禁应为 Ok");
        assert_eq!(v.get("skipped_fail_streak").and_then(Value::as_bool), Some(true));
        // 成功/空转轮清零：Ok 分支 prev != 0 时写 0
        day_scoped_streak_save(&st, BUDDY_AI_RENEW_STREAK_KEY, &today, 0);
        assert_eq!(day_scoped_streak(&st, BUDDY_AI_RENEW_STREAK_KEY, &today), 0);
        // 与打卡连击键位隔离：renew 连击不影响打卡门禁读数
        day_scoped_streak_save(&st, BUDDY_AI_RENEW_STREAK_KEY, &today, 3);
        assert_eq!(buddy_ai_checkin_streak(&st, &today), 0);
    }

    /// 奖励型签到空池豁免（审查修复，对齐 doubao/buddy-ai 口径）：trae/wb/qoder
    /// 签到空池时 run_task 返回 skipped_empty_pool——tick 据此不 mark_run，当日
    /// 导入账号下一 tick 正常补打；早退在轮次锁/网络请求之前，测试无副作用
    #[test]
    fn reward_checkin_empty_pool_exemption() {
        for key in ["trae-checkin", "wb-checkin", "qoder-checkin"] {
            let st = temp_state("reward_empty_pool");
            let v = run_task(key, &st, None, &mut BuddyAiAcctFailStreaks::default(), None)
                .expect("空池应为 Ok 跳过");
            assert_eq!(
                v.get("skipped_empty_pool").and_then(Value::as_bool),
                Some(true),
                "{key} 空池须打 skipped_empty_pool（否则 mark_run 固化当日已跑，当日导入账号丢补打）"
            );
            assert!(v.get("skipped").and_then(Value::as_str).is_some(), "{key} 空池须带跳过原因");
            assert_eq!(v.get("ok").and_then(Value::as_bool), Some(true));
        }
    }
}
