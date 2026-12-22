//! 每日签到随机时刻规划 + 今日状态过滤（启动补签风控防呆）。
//!
//! ## 需求 1：随机签到
//!
//! per-app 开启「随机签到」后，每天为每个账号**确定性**规划一个随机签到时刻：
//! `FNV-1a hash(平台, uid, 当日日期) → 窗口内分钟`。同一天内重启应用规划不变
//! （无需持久化），跨日自动重排。分布策略：
//!
//! - 白天窗口 08:30–18:00 容纳绝大多数账号；
//! - 账号数 ≥5 时固定安排 1 个账号落在晚间窗口 19:00–22:30（「少数账号晚上」）；
//! - 相邻账号规划时刻最小错峰 5 分钟（按 hash 序顺延，避免同分钟扎堆）。
//!
//! 调度器随机模式下每 tick 允许进入任务，任务分支按「已到期 && 今日未完成」
//! 过滤账号后再跑轮次；全部账号到达终态后由调度器 mark_run 关闭当日
//!（仍有账号未到期时不 mark_run，留给后续 tick）。
//!
//! ## 需求 2：启动补签按今日状态过滤
//!
//! 启动补签（及随机模式到期筛选）前查当日结果：已签（success/already/skip）
//! 直接跳过不发网络请求；失败且命中风控类失败（[`is_risk_control_failure`]，
//! 各平台不同逻辑集中判定）当日忽略不再重试；只重试未签到与普通失败账号。
//!
//! 接入面为五个启动链路：Trae 静默签到（main.rs）/ WorkBuddy / Qoder / CodeArts /
//! buddy-ai（各自 startup_auto_checkin）。**豆包无启动补签系有意设计**——豆包签到
//! 仅调度器 tick 与手动触发两路，由「随机模式到期筛选 + 服务端 already 幂等」兜底，
//! 无需接入本过滤（防止后人当半成品误补）。
//!
//! 复用现有按日落库（`checkin_results` / `doubao_checkin_results` /
//! `wb_checkin_results` / `buddy_ai_checkin_results` / `qoder_checkin_results` /
//! `codearts_checkin_results`），不动表结构；日期键与本机时区 `today_key()`
//! 及调度器 `chrono::Local` 口径一致。

use std::collections::HashMap;

use serde_json::Value;

use crate::state::AppState;
use crate::fs_utils;

// ── 平台标识 ────────────────────────────────────────────────────────────────

pub const PLAT_TRAE: &str = "trae";
pub const PLAT_WB: &str = "wb";
pub const PLAT_DOUBAO: &str = "doubao";
pub const PLAT_QODER: &str = "qoder";
pub const PLAT_CODEARTS: &str = "codearts";
pub const PLAT_BUDDY_AI: &str = "buddy-ai";

/// 随机签到开关（按调度任务 key 读取对应设置）
pub fn random_enabled(st: &AppState, task_key: &str) -> bool {
    let s = st.settings();
    match task_key {
        "trae-checkin" => s.trae_checkin_random,
        "wb-checkin" => s.wb_checkin_random,
        "doubao-checkin" => s.doubao_checkin_random,
        "buddy-ai-checkin" => s.buddy_ai_checkin_random,
        "qoder-checkin" => crate::commands::qoder::load_settings(st).checkin_random,
        "codearts-checkin" => crate::commands::codearts::load_settings(st).checkin_random,
        _ => false,
    }
}

// ── 确定性随机时刻规划 ──────────────────────────────────────────────────────

/// 白天窗口起点 08:30（分钟数）
const DAY_START_MIN: u32 = 8 * 60 + 30;
/// 白天窗口终点 18:00（开区间上界）
const DAY_END_MIN: u32 = 18 * 60;
/// 晚间窗口起点 19:00
const EVE_START_MIN: u32 = 19 * 60;
/// 晚间窗口终点 22:30（开区间上界）
const EVE_END_MIN: u32 = 22 * 60 + 30;
/// 账号数达到该值时安排 1 个晚间时段账号（用户决策：账号 ≥5 固定 1 个晚上）
const EVENING_MIN_ACCOUNTS: usize = 5;
/// 相邻账号规划时刻的最小错峰分钟数（防同分钟扎堆触发风控）
const MIN_SPREAD_MIN: u32 = 5;

/// FNV-1a 64 位确定性哈希（本仓无 rand crate；std DefaultHasher 的 SipHash
/// 键虽固定但跨 Rust 版本不保证稳定，自实现保证「同平台+同账号+同日期」
/// 跨进程/跨版本规划一致）
fn fnv1a(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // 分隔符防拼接歧义（"ab","c" 与 "a","bc"）
        h ^= 0x1f as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 分钟数 → "HH:MM"（零填充）
fn hhmm(min: u32) -> String {
    format!("{:02}:{:02}", min / 60, min % 60)
}

/// 为当日账号集合规划随机签到时刻（分钟数），确定性：
/// 同（平台, uid 集合, 日期）输入恒得同输出。
///
/// - 晚间名额：账号数 ≥ [`EVENING_MIN_ACCOUNTS`] 时固定 1 个（hash 最大者）；
/// - 白天时刻：各账号独立 `hash % 窗口宽度`，按 hash 序顺延保证相邻错峰；
///   白天窗口排满（账号 >114 极端形态）时回卷放弃错峰约束。
/// 输出顺序不保证按时刻排序（调用方按需比对 HH:MM 字符串序）。
pub fn plan_today_minutes(platform: &str, uids: &[String], date: &str) -> Vec<(String, u32)> {
    let mut items: Vec<(u64, String)> = uids
        .iter()
        .map(|u| (fnv1a(&[platform, u, date]), u.clone()))
        .collect();
    // hash 序：决定晚间名额归属与碰撞顺延顺序
    items.sort_by_key(|(h, _)| *h);
    let n = items.len();
    let evening_n = if n >= EVENING_MIN_ACCOUNTS { 1 } else { 0 };
    let day_n = n - evening_n;
    let day_len = DAY_END_MIN - DAY_START_MIN;
    let eve_len = EVE_END_MIN - EVE_START_MIN;
    let mut out: Vec<(String, u32)> = Vec::with_capacity(n);
    let mut last: Option<u32> = None;
    for (h, uid) in items.iter().take(day_n) {
        let mut m = DAY_START_MIN + (*h as u32) % day_len;
        if let Some(prev) = last {
            if m < prev + MIN_SPREAD_MIN {
                m = prev + MIN_SPREAD_MIN;
            }
        }
        if m >= DAY_END_MIN {
            // 白天窗口排满（账号数超过 窗口/错峰 极端形态）：回卷到窗口头部。
            // 取模回卷（审查修复）：原单次回卷在顺延累计超过窗口宽（>114 账号极端
            // 分布）时产物仍越界，hhmm 产出 "28:xx" 使 filter_due 字符串比较恒
            // 「未到时刻」，账号当日永不签到且零日志
            m = DAY_START_MIN + (m - DAY_START_MIN) % day_len;
        }
        last = Some(m);
        out.push((uid.clone(), m));
    }
    for (h, uid) in items.iter().skip(day_n) {
        out.push((uid.clone(), EVE_START_MIN + (*h as u32) % eve_len));
    }
    out
}

/// 当日 uid → "HH:MM" 规划表
pub fn plan_today(platform: &str, uids: &[String], date: &str) -> HashMap<String, String> {
    plan_today_minutes(platform, uids, date)
        .into_iter()
        .map(|(u, m)| (u, hhmm(m)))
        .collect()
}

// ── 今日结果读取 ────────────────────────────────────────────────────────────

/// 单账号今日最终签到状态（重试轮以最后一条为准）
#[derive(Clone, Debug)]
pub struct TodayStatus {
    pub status: String,
    pub message: String,
    /// qoder/codearts 结构化失败归因（其余平台空串）
    pub fail_kind: String,
    /// wb 显式永久性标记（M16 回提配套：失败行按 RefreshFail 类型在产出点落
    /// permanent 字段）。Some 值优先于 message 子串回退判定——签到业务失败文案
    /// 透传上游文本可能恰好含「需重新登录/无可用凭证」子串，若仅靠子串回退会把
    /// 可重试业务失败误判当日终态；None（buddy-ai 行/旧版本无该字段）回退子串口径
    pub permanent: Option<bool>,
    /// 结果行更新时间（"YYYY-MM-DD HH:MM:SS"）。全平台接入（审查修复：此前仅
    /// trae 填充，其余平台空串使 failed_recently 恒 false、随机窗口内每 60s
    /// 真实重签）：trae/doubao 取自带时间戳字段，wb/qoder/codearts 取结果行
    /// time 字段（now_ts 全格式），buddy-ai 行 time 仅 "%H:%M:%S" 由读取侧
    /// 拼当日日期补全（行已按 date==today 过滤，拼接恒正确）
    pub updated_at: String,
}

/// 今日签到结果：uid → 最终状态（多轮重试取最后一条）
pub fn today_outcomes(st: &AppState, platform: &str) -> HashMap<String, TodayStatus> {
    let today = crate::checkin_results::today_key();
    let db = crate::store::db(&st.data_dir);
    let mut map: HashMap<String, TodayStatus> = HashMap::new();
    let put = |map: &mut HashMap<String, TodayStatus>, uid: &str, r: TodayStatus| {
        if uid.is_empty() {
            return;
        }
        map.insert(uid.to_string(), r);
    };
    match platform {
        // Trae：checkin_results（无 message 字段，风控判定不适用）
        PLAT_TRAE => {
            let f = crate::checkin_results::load(&st.data_dir);
            if let Some(day) = f.days.get(&today) {
                for (uid, a) in &day.accounts {
                    put(
                        &mut map,
                        uid,
                        TodayStatus {
                            status: a.status.clone(),
                            message: String::new(),
                            fail_kind: String::new(),
                            permanent: None,
                            updated_at: a.updated_at.clone(),
                        },
                    );
                }
            }
        }
        // WorkBuddy / buddy-ai：数组按追加序，遍历覆盖 = 最后一条为准
        //（前提固化：wb/buddy-ai 结果写入路径均为末尾追加、无乱序合并——若未来
        // 出现乱序写入形态，需改为按 time 字段取最大者，否则终态判定可能失真）
        PLAT_WB | PLAT_BUDDY_AI => {
            let root = if platform == PLAT_WB {
                crate::store::docs::wb_checkin_results_load(&db)
            } else {
                crate::store::docs::buddy_ai_checkin_results_load(&db)
            };
            if let Some(rows) = root.get("results").and_then(Value::as_array) {
                for r in rows {
                    if r.get("date").and_then(Value::as_str) != Some(today.as_str()) {
                        continue;
                    }
                    put(
                        &mut map,
                        r.get("user_id").and_then(Value::as_str).unwrap_or(""),
                        TodayStatus {
                            status: r.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
                            message: r.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                            // wb 行按 RefreshFail 类型落结构化归因（permanent_auth，
                            // M16 回提配套）；buddy-ai 行无该字段 → 空串口径不变
                            fail_kind: r.get("fail_kind").and_then(Value::as_str).unwrap_or("").to_string(),
                            // wb 失败行落显式 permanent 字段（M16 回提配套）；
                            // buddy-ai 行无该字段 → None 回退子串口径
                            permanent: r.get("permanent").and_then(Value::as_bool),
                            // wb 行 time 恒 now_ts() 全格式；buddy-ai 行 time 仅
                            // "%H:%M:%S"（buddy_ai_checkin 落库口径）——按长度分流，
                            // 仅时刻拼当日 date 补全（行已按 date==today 过滤）
                            updated_at: full_ts_or_prepend_date(
                                r.get("time").and_then(Value::as_str).unwrap_or(""),
                                &today,
                            ),
                        },
                    );
                }
            }
        }
        // Qoder / CodeArts：行文档（rowid 追加序），含 fail_kind
        PLAT_QODER | PLAT_CODEARTS => {
            let rows: Vec<Value> = if platform == PLAT_QODER {
                crate::store::docs::qoder_checkin_results_load(&db)
                    .get("results")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            } else {
                crate::store::docs::codearts_checkin_results_load(&db)
            };
            for r in &rows {
                if r.get("date").and_then(Value::as_str) != Some(today.as_str()) {
                    continue;
                }
                put(
                    &mut map,
                    r.get("user_id").and_then(Value::as_str).unwrap_or(""),
                    TodayStatus {
                        status: r.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
                        message: r.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                        fail_kind: r.get("fail_kind").and_then(Value::as_str).unwrap_or("").to_string(),
                        permanent: None,
                        // 行 time 恒 now_ts() 全格式（qoder/codearts 落库口径）
                        updated_at: r.get("time").and_then(Value::as_str).unwrap_or("").to_string(),
                    },
                );
            }
        }
        // 豆包：按日 ResultsFile（uid → status/message）
        PLAT_DOUBAO => {
            let f = crate::store::docs::doubao_checkin_results_load(&db);
            if let Some(day) = f.days.get(&today) {
                for (uid, a) in &day.accounts {
                    put(
                        &mut map,
                        uid,
                        TodayStatus {
                            status: a.status.clone(),
                            message: a.message.clone().unwrap_or_default(),
                            fail_kind: String::new(),
                            permanent: None,
                            updated_at: a.updated_at.clone(),
                        },
                    );
                }
            }
        }
        _ => {}
    }
    map
}

/// 结果行 time 归一为 "YYYY-MM-DD HH:MM:SS"：完整格式原样；仅时刻（len ≤ 8，
/// 如 buddy-ai 的 "%H:%M:%S"）拼当日日期补全；空串保持空（failed_recently 按
/// 缺失不节流处理，宁多勿漏）
fn full_ts_or_prepend_date(t: &str, today: &str) -> String {
    if t.len() > 8 {
        t.to_string()
    } else if !t.is_empty() {
        format!("{today} {t}")
    } else {
        String::new()
    }
}

// ── 风控类失败判定（各平台不同逻辑，集中实现）───────────────────────────────

/// 失败是否为风控/限流类（当日停手不重试）。仅匹配明确的平台风控信号，
/// 保守口径：识别不了的一律返回 false（照常重试，宁多勿漏）。
pub fn is_risk_control_failure(platform: &str, r: &TodayStatus) -> bool {
    if r.status != "fail" {
        return false;
    }
    let m = r.message.to_ascii_lowercase();
    match platform {
        // Trae：结果表无 message，风控类失败由调度器既有 error_type 分类兜底
        PLAT_TRAE => false,
        // WorkBuddy / buddy-ai：封禁/限制类关键词（对齐 wb_common::refresh_fail_hint
        // 口径，不含 forbidden——WAF 403 拦截页误报）。「频率」「频繁」不收入终态
        // （2026-12 审查 H-1）：典型的 429 暂态限流文案，固定模式下走调度器退避冷却
        // 后重试大概率自愈；随机模式若按终态当日停手则漏签——账号级封禁词才终态
        PLAT_WB | PLAT_BUDDY_AI => {
            m.contains("disabled")
                || m.contains("banned")
                || m.contains("suspended")
                || m.contains("blocked")
                || m.contains("风控")
        }
        // 豆包：IP/设备级风控信号（is_risk_stop_signal 同口径：HTTP 429 /
        // 710022004 风控验证码）与账号级风控文案
        PLAT_DOUBAO => {
            m.contains("http 429")
                || m.contains("710022004")
                || m.contains("风控")
                || m.contains("限流")
        }
        // Qoder：风控信任未建立（issue #190 fail_kind=blocked_need_trust）。
        // fail_kind 单源判定（落库行恒带 fail_kind，qoder_checkin 随记录写入）：
        // message 子串宽匹配会把 503 RISK_DEPENDENCY_UNAVAILABLE 暂态失败（文案含
        // 「风控依赖暂不可用」但 fail_kind 无 blocked 标记、固定模式下走调度器
        // 退避冷却自动重试）误判为当日终态——两模式口径不一致且 503 持续到当日结束
        // 会漏签（审查修复）
        PLAT_QODER => r.fail_kind.contains("blocked"),
        // CodeArts：fail_kind 单源优先 + blocked 内按 message 二分（审查修复）。
        // fail_kind=blocked 覆盖两类：接口端点 429 限流（风控信号，当日停手——自拟
        // 文案恒含「上游限流」）与活动列表/claim 5xx、凭证读取及续期暂态错（服务端
        // 瞬时故障，codearts_checkin 明确归暂态，固定模式按 mark_fail 退避 30→60→120min
        // 自动重试）——后者若一并判当日终态，随机模式撞上服务端故障日的账号会当日漏签
        // （与 Qoder 503 收窄同型的两模式口径矛盾，方向相反）。注意续期端点 429/5xx
        //（codearts_oauth「续期失败（HTTP xxx）：响应体」，随凭证读取暂态臂落 blocked）
        // 是暂态而非接口限流，且 message 内嵌上游响应体前 200 字符——不得凭「限流」
        // 子串判定（响应体碰词会误判终态），仅以自拟文案锚「上游限流」判（四轮审查
        // 修复）。message 子串仅兜底旧版无 fail_kind 的存量行（口径与旧版一致）
        PLAT_CODEARTS => {
            (r.fail_kind.contains("blocked") && m.contains("上游限流"))
                || (r.fail_kind.is_empty()
                    && (m.contains("风控") || m.contains("频率") || m.contains("too many") || m.contains("rate limit")))
        }
        _ => false,
    }
}

/// 今日是否已到终态（无需再签）：成功 / 已签 / 确定性跳过 / 风控类失败当日忽略
/// / 当日永久失败
pub fn is_settled(platform: &str, r: &TodayStatus) -> bool {
    matches!(r.status.as_str(), "success" | "already" | "skip")
        || is_risk_control_failure(platform, r)
        || is_day_permanent_failure(platform, r)
}

/// 当日永久失败（重试注定失败）。口径对齐调度器各分支 failed_permanent 剔除逻辑：
/// 这些失败在 Ok 结尾分支不计入可重试 Err（当日不再冷却重试），随机模式下若不按
/// 终态处理，会让对应账号每 tick（60s）重试直到当日关闭——正是 failed_permanent
/// 设计要避免的无效重试面（审查修复）。
fn is_day_permanent_failure(platform: &str, r: &TodayStatus) -> bool {
    if r.status != "fail" {
        return false;
    }
    match platform {
        // qoder/codearts：permanent_auth（pat_rejected / expired_needs_relogin /
        // auth_dead / token 永久失效等，落库 fail_kind 可直接判定）
        PLAT_QODER | PLAT_CODEARTS => r.fail_kind == "permanent_auth",
        // WorkBuddy：显式结构化归因优先（签到行按 RefreshFail 类型落 fail_kind=
        // permanent_auth，M16 回提配套——刷新接口 401/403 拒绝等凭证级失效）；
        // 行级显式 permanent 字段次之（调度器 event_permanent 同款优先级：签到
        // 业务失败文案透传上游文本可能恰好含「需重新登录」子串，显式 false 必须
        // 压过子串误报，与调度模式口径一致）；两者均缺失（90 天滚动历史旧行/
        // 旧版本数据）才回退 message 子串口径：仅凭证级失效（需重新登录/无可用
        // 凭证）终态，刷新瞬时失败文案无子串可自愈重试
        PLAT_WB => {
            if let Some(p) = r.permanent {
                return p;
            }
            r.fail_kind == "permanent_auth"
                || r.message.contains("需重新登录")
                || r.message.contains("无可用凭证")
        }
        // trae 结果表无 message 无法分类（由随机模式失败重试节流兜底，见
        // failed_recently）；豆包确定性拒绝在复查轮自愈为 skip；其余不设永久类
        _ => false,
    }
}

/// 随机模式下失败账号的最小重试间隔秒（对齐调度器 mark_fail 首败冷却 30 分钟）。
/// 各平台结果行均带 now_ts() 时间戳并已接入 updated_at（见 TodayStatus），普通失败
/// 账号若不加节流，会在「仍有账号未到随机时刻」期间每 tick（60s）重试一次（审查修复）
const FAIL_RETRY_COOLDOWN_SECS: i64 = 30 * 60;

/// 失败记录是否落在重试节流窗口内（updated_at 缺失/解析失败按不节流处理，宁多勿漏）
fn failed_recently(r: &TodayStatus) -> bool {
    if r.status != "fail" || r.updated_at.is_empty() {
        return false;
    }
    match chrono::NaiveDateTime::parse_from_str(&r.updated_at, "%Y-%m-%d %H:%M:%S") {
        Ok(t) => {
            let elapsed = (chrono::Local::now().naive_local() - t).num_seconds();
            elapsed >= 0 && elapsed < FAIL_RETRY_COOLDOWN_SECS
        }
        Err(_) => false,
    }
}

/// CLI 计划任务臂的随机模式预检（审查修复）：`--task-run` schtasks 直调此前
/// 全量执行，GUI 关闭时段会按注册固定时刻整池连签，静默击穿随机化（随机时刻
/// 防风控正是本功能的目的）。
///
/// 返回 `Some(plan)` = 随机已开——`plan.due` 为空时调用方直接 skip 不进轮次，
/// 否则只跑 due 子集；`None` = 随机未开或花名册空（fail-open，保持原全量语义，
/// 空池由轮次自身 skipped_empty_pool 豁免）。
///
/// 注意：CLI 单次触发无 tick 补签——随机模式下若 schtasks 注册时刻早于部分账号
/// 的随机时刻且当日 GUI 未运行，这些账号当日不被签到（与「随机签到 + 计划任务
/// 相互独立」的文档口径一致，GUI 运行日由调度器逐 tick 补齐）。
pub fn cli_random_plan(
    st: &AppState,
    task_key: &str,
    plat: &str,
    all_uids: &[String],
) -> Option<DuePlan> {
    if all_uids.is_empty() || !random_enabled(st, task_key) {
        return None;
    }
    Some(filter_due(st, plat, all_uids, true))
}

/// 无到期账号时任务分支返回的 skipped 载荷：
/// - 当日内冷却可到期（含 PlanLimit 取早后落当日的形态）或未到随机时刻 →
///   `skipped_pending_random`（tick 不 mark_run、静默，下一 tick 继续）；
/// - 全部账号终态 → `skipped_all_done`（tick mark_run 关闭当日，防止后续空转 tick）。
/// 文案三分段归因（docker 批审查修复）：pending 统一计数里「当日可到期 PlanLimit
/// 待补打」与「未到随机时刻」此前共用「未到随机时刻」文案，运维看日志会把它误归因
/// 为随机调度时序，实际是冷却到期后的正常补签窗口
pub fn skip_payload(label: &str, plan: &DuePlan, pending_cooldown: usize) -> Value {
    if plan.pending > 0 {
        let extra = if pending_cooldown > 0 {
            format!(
                "（其中 {} 个为当日冷却到期待补打，非随机时刻未到）",
                pending_cooldown
            )
        } else {
            String::new()
        };
        serde_json::json!({
            "ok": true,
            "skipped": format!("{label}随机签到：{} 个账号已处理，{} 个未到随机时刻{}", plan.settled, plan.pending, extra),
            "skipped_pending_random": true,
        })
    } else {
        serde_json::json!({
            "ok": true,
            // settled 含「达当日尝试上限停手」账号（非真正完成），分两段计数如实
            // 归因：运维看文案能区分「全部签完」与「达限停手」两种形态
            "skipped": format!("{label}随机签到：今日 {} 个账号已全部完成/终态停手（含达当日尝试上限）", plan.settled),
            "skipped_all_done": true,
        })
    }
}

// ── 到期筛选（随机模式触发 + 启动补签共用）─────────────────────────────────

/// 到期筛选结果
#[derive(Default, Debug)]
pub struct DuePlan {
    /// 本轮应签到的 uid（随机模式 = 已到期且未终态；启动补签 = 全部未终态）
    pub due: Vec<String>,
    /// 未到随机时刻的账号数（仅随机模式；启动补签恒 0）
    pub pending: usize,
    /// 今日已终态账号数（成功/已签/跳过/风控忽略）
    pub settled: usize,
    /// 其中因风控类失败被当日忽略的账号数
    pub risk_skipped: usize,
    /// 其中「当日冷却可到期（稍后补签）」的账号数（随机模式）：与「未到随机时刻」
    /// 分列供 skip_payload 文案三分段归因（docker 批审查修复）
    pub pending_cooldown: usize,
}

/// 从账号全集筛出本轮需签到的 uid。
///
/// - `random_mode=true`（调度随机签到）：只取「今日随机时刻已到 && 未终态」；
/// - `random_mode=false`（启动补签）：取全部未终态（未签到 + 普通失败）；
///   风控类失败与已签账号直接跳过。
/// 冷却判定（纯函数便于单测）：`Some(true)` = 当日终态（冷却终点越过当日，
/// 永久类/拨明日，当日不再重试）、`Some(false)` = 当日内稍后重试、`None` = 未在冷却。
/// 边界 = 北京次日零点（today_end 取当日 23:59:59，等价次日零点前 1s）而非
/// next_0400——PlanLimit「取早」修复（min(12h, 次日04:00)）使深夜 00:00–03:59
/// 命中的长冷却落在当日 04:00 到期，若用 next_0400 当边界会把该形态漏判成
/// 「越过当日」终态、误关当日（2026-12 审查问题1）。当日内到期 = pending：
/// 不 mark_run（skipped_pending_random）、静默，冷却到期后自然补签。
/// `until` 单位 = UTC 秒（trae_checkin::save_cooldown）
fn cooldown_verdict(until: i64, now_s: i64, today_end_s: i64) -> Option<bool> {
    if until <= now_s {
        None
    } else {
        Some(until > today_end_s)
    }
}

// ── 随机模式当日尝试上限（2026-12 审查问题2）───────────────────────────────

/// 随机模式单账号当日真实签到尝试上限：上游对当日重复签到返回「频率/频繁」类
/// 硬限流文案（非风控终态，is_risk_control_failure 有意不收入——429 暂态限流
/// 固定模式退避冷却后大概率自愈），随机模式按 30 分钟节流（failed_recently）
/// 持续真实重试，上游若为当日硬限则单账号最多 ~28 次/日真实打上游。达上限按
/// 终态 settled（当日不再重试），次日计数随日期键惰性重置
const RANDOM_DAILY_ATTEMPT_CAP: u32 = 6;
/// 尝试计数 kv 键：{ "date": 当日, "counts": { "<platform>|<uid>": {n, ts} } }。
/// 按平台分段防跨池 uid 撞键；ts 记上次计数时的结果行 updated_at 快照
const KV_RANDOM_ATTEMPT_KEY: &str = "random_attempt_counters";

/// 尝试上限判定（纯函数便于单测）：结果行落库时间（updated_at）晚于上次计数
/// 快照 = 发生了一次真实签到尝试（成功/失败均落结果行；冷却中/未到时刻的
/// tick 不产生新结果行 → 不计数，不烧合法补签机会）。
/// 返回 (是否达限, 有效计数, 是否有新计数)；updated_at 缺失/未推进不计新数
fn attempt_cap_verdict(n: u32, last_ts: &str, updated_at: &str) -> (bool, u32, bool) {
    let fresh = !updated_at.is_empty() && updated_at > last_ts;
    let n_eff = n + u32::from(fresh);
    (n_eff >= RANDOM_DAILY_ATTEMPT_CAP, n_eff, fresh)
}

pub fn filter_due(
    st: &AppState,
    platform: &str,
    all_uids: &[String],
    random_mode: bool,
) -> DuePlan {
    let outcomes = today_outcomes(st, platform);
    let now_hm = chrono::Local::now().format("%H:%M").to_string();
    let plans = if random_mode {
        plan_today(platform, all_uids, &crate::checkin_results::today_key())
    } else {
        HashMap::new()
    };
    // Trae 冷却剔除（审查修复）：trae 结果表无 message 无法分类失败，
    // SessionDead/AuthRejected/BadJwt（永久冷却）与 DeviceSigned（拨明日 00:05）
    // 恒非终态——随机模式若不剔除，这些账号每天 08:30 起每 30min 真实重签直到
    // 午夜；启动补签若不剔除，每次开机都发一次注定失败的真实请求。冷却表即
    // 现成停手机制：
    // - 终点越过当日（永久类/拨明日）→ 按终态计（随机模式供 skip_payload
    //   skipped_all_done 正常 mark_run 关闭当日；启动补签直接跳过）；
    // - 当日内短冷却（Server/Client 600s 等）→ 随机模式计入 pending（冷却到期
    //   自然重试），启动补签保持 due（一次性入口接受重试，行为不回退）。
    // 冷却表为只读判定点（本函数不写回），读失败折空表不会破坏写链；但宽松
    // 读会把「永久冷却账号被重新探测」静默化——先走严格版，Err（读库失败/
    // 损坏行）落 app_log 可观测后降级宽松读（保留可读条目，仅丢损坏行），
    // 一次瞬态读失败不至于当日全平台停止重试
    let cooldowns = if platform == PLAT_TRAE {
        let db = crate::store::db(&st.data_dir);
        match crate::store::docs::account_cooldowns_load_checked(&db) {
            Ok(f) => f.cooldowns,
            Err(e) => {
                fs_utils::app_log(
                    &st.data_dir,
                    &format!("[随机签到] Trae 冷却表严格读取失败（降级宽松读，损坏行将被丢弃）: {e}"),
                );
                // 醒目告警（审查问题7 Low）：降级宽松读若整表折空（rows_all 失败
                // unwrap_or_default / 全部行损坏），永久哨兵（SessionDead 等永久冷却）
                // 一并丢失——恒非终态账号会被当日真实重签。空表即「全部冷却条目
                // 不可用」，单独落一条告警供巡检定位（区别于行级损坏的常规降级日志）
                let loose = crate::store::docs::account_cooldowns_load(&db).cooldowns;
                if loose.is_empty() {
                    fs_utils::app_log(
                        &st.data_dir,
                        "[随机签到] 告警: Trae 冷却表降级宽松读后仍为空——全部冷却条目不可用，永久冷却哨兵丢失，本日冷却账号可能被真实重签",
                    );
                }
                loose
            }
        }
    } else {
        Default::default()
    };
    let now_s = chrono::Local::now().timestamp();
    use chrono::TimeZone;
    // 当日边界 = 宿主本地当日 23:59:59（≈ 北京次日零点前 1s；2026-12 合并审查
    // Low 备注：scheduler trae 臂用东八固定偏移，此处用宿主本地时区——宿主非
    // UTC+8 时两口径分叉，本键面向中国区部署假设宿主=北京时区），非 next_0400：
    // PlanLimit 冷却「取早」修复后长冷却可落在当日内到期（如深夜 00:00–03:59
    // 命中 → 当日 04:00 解冻），当日内到期必须计 pending 留补签窗口（审查问题1）
    let today_end_s = chrono::Local::now()
        .date_naive()
        .and_hms_opt(23, 59, 59)
        .and_then(|t| chrono::Local.from_local_datetime(&t).single())
        .map(|t| t.timestamp())
        .unwrap_or(i64::MAX);
    // 当日尝试上限计数读取（审查问题2）：日期键不匹配 = 次日首次读取，惰性
    // 重置（无独立定时任务）。三态口径（docker 批审查修复，对齐冷却表降级告警）：
    // 读库失败 = 上限护栏放宽，落告警放行（fail-open 保持——护栏非安全闸，勿误杀
    // 合法签到）；存量行损坏 = 写侧翻牌重建自愈可修复，落提示放行；None = 首日
    // 正常静默。原宽松读把三者折叠成空表且无任何痕迹，护栏失效不可观测
    let today = crate::checkin_results::today_key();
    let attempt_doc: Value = match crate::store::db(&st.data_dir)
        .kv_get_raw_checked(KV_RANDOM_ATTEMPT_KEY)
    {
        Ok(Some(raw)) => match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                // app_log_once：同读失败分支口径，持续损坏逐 tick 去重防刷屏
                fs_utils::app_log_once(
                    &st.data_dir,
                    "random_checkin:attempt_counts_damaged",
                    &format!("[随机签到] 提示: 当日尝试计数存量行损坏（{e}），将由写侧翻牌重建自愈，本轮上限护栏按空表放行"),
                );
                Value::Null
            }
        },
        Ok(None) => Value::Null,
        Err(e) => {
            // app_log_once：随机模式逐 tick 调用，持续读失败按 key 去重防刷屏
            fs_utils::app_log_once(
                &st.data_dir,
                "random_checkin:attempt_counts_read_fail",
                &format!("[随机签到] 告警: 当日尝试计数读取失败（{e}），上限护栏放宽放行"),
            );
            Value::Null
        }
    };
    let attempt_fresh_day = attempt_doc.get("date").and_then(Value::as_str) == Some(today.as_str());
    let attempt_counts: serde_json::Map<String, Value> = if attempt_fresh_day {
        attempt_doc
            .get("counts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        Default::default()
    };
    // 本轮的新计数暂存（达限的新尝试同样记数，供尾部统一写回）
    let mut attempt_bumps: Vec<(String, u32, String)> = Vec::new();
    let mut plan = DuePlan::default();
    for uid in all_uids {
        if let Some(cd) = cooldowns.get(uid.as_str()) {
            match cooldown_verdict(cd.until, now_s, today_end_s) {
                Some(true) => {
                    plan.settled += 1;
                    continue;
                }
                Some(false) if random_mode => {
                    // 当日内冷却（含 PlanLimit 取早后落在当日的形态）：静默等待，
                    // 冷却到期后由后续 tick 自然补签——不 mark_run、不烧尝试额度
                    plan.pending += 1;
                    plan.pending_cooldown += 1;
                    continue;
                }
                _ => {}
            }
        }
        let Some(r) = outcomes.get(uid) else {
            // 今日无记录：随机模式看时刻是否已到，启动补签一律算到期
            if random_mode {
                match plans.get(uid) {
                    Some(hhmm) if hhmm.as_str() > now_hm.as_str() => plan.pending += 1,
                    _ => plan.due.push(uid.clone()),
                }
            } else {
                plan.due.push(uid.clone());
            }
            continue;
        };
        if is_settled(platform, r) {
            plan.settled += 1;
            if is_risk_control_failure(platform, r) {
                plan.risk_skipped += 1;
            }
            continue;
        }
        // 随机模式当日尝试上限（审查问题2）：结果行有推进（updated_at 变新 =
        // 真实打过上游并落了结果行）才计数；达限按终态 settled 当日停手，
        // 上游次日重置后计数随日期键惰性清零。仅随机模式生效（启动补签一次性
        // 入口无高频重试面）
        if random_mode {
            let key = format!("{platform}|{uid}");
            let entry = attempt_counts.get(&key);
            let n = entry
                .and_then(|e| e.get("n"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let last_ts = entry
                .and_then(|e| e.get("ts"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let (capped, n_eff, fresh) = attempt_cap_verdict(n, last_ts, &r.updated_at);
            if fresh {
                attempt_bumps.push((key, n_eff, r.updated_at.clone()));
            }
            if capped {
                plan.settled += 1;
                continue;
            }
        }
        // 今日有未终态记录（普通失败/无结果）：随机模式下也按时刻判定到期
        //（首次失败发生在时刻之后，重试不该抢跑后续时段；启动补签一律重试）
        if random_mode {
            if failed_recently(r) {
                // 失败重试节流（30 分钟，审查修复）：结果表无法分类失败原因的平台
                //（trae）按最小间隔重试，避免 Ok 结尾分支下 60s 高频重试
                plan.pending += 1;
                continue;
            }
            match plans.get(uid) {
                Some(hhmm) if hhmm.as_str() > now_hm.as_str() => plan.pending += 1,
                _ => plan.due.push(uid.clone()),
            }
        } else {
            plan.due.push(uid.clone());
        }
    }
    // 尝试计数写回（kv_update 写侧原子读改写）。fail-open：
    // 写失败仅损失一次计数放宽上限，不阻断签到主链路（上限是防滥用护栏而非安全
    // 闸），但失败必须落日志留痕——连续写失败会让上限护栏整体失效且无任何痕迹，
    // 与 claim_rejected_mark 等既有「尽力而为写回失败落 app_log」口径一致。
    // 并发代价声明（2026-12 复审 L1）：attempt_bumps 基于函数开头的快照读算出绝对值，
    // 「函数级读-写」间隙不在 kv_update 事务覆盖内——CLI/GUI 双进程并发 filter_due
    // 时可能丢一次计数（上限 6 实际可能打到 7），方向 fail-open 仅延迟达限一轮，
    // 可接受；若需严格上限须把 bump 计算挪进闭包内重读重算（当前不值得）
    if !attempt_bumps.is_empty() {
        let bump_n = attempt_bumps.len();
        if let Err(e) = crate::store::db(&st.data_dir).kv_update::<String>(KV_RANDOM_ATTEMPT_KEY, |v| {
            if !v.is_object() {
                *v = serde_json::json!({ "date": today, "counts": {} });
            }
            let obj = v.as_object_mut().ok_or("attempt doc not object")?;
            // 跨日惰性重置：读侧已按当日快照计算（attempt_fresh_day=false 时
            // attempt_counts 为空表），写侧同步翻牌日期键并重建 counts
            if obj.get("date").and_then(Value::as_str) != Some(today.as_str()) {
                obj.clear();
                obj.insert("date".into(), serde_json::json!(today));
                obj.insert("counts".into(), serde_json::json!({}));
            }
            let counts = obj
                .entry("counts".to_string())
                .or_insert_with(|| serde_json::json!({}));
            // counts 非对象（手工改坏/旧版本写坏）→ 重建空表再写入（2026-12 合并审查
            // Low + docker 批审查同点修复）：原实现静默跳过且返回 Ok，配合读侧把非对象
            // 折空表会让每账号恒从 0 起计、上限护栏永不生效且无痕，与上方写失败落
            // app_log 口径不一致
            if !counts.is_object() {
                *counts = serde_json::json!({});
            }
            if let Some(m) = counts.as_object_mut() {
                for (key, n, ts) in &attempt_bumps {
                    m.insert(key.clone(), serde_json::json!({ "n": n, "ts": ts }));
                }
            }
            Ok(true)
        }) {
            fs_utils::app_log(
                &st.data_dir,
                &format!("[随机签到] 告警: 当日尝试计数写回失败 {bump_n} 条（上限护栏放宽，下次命中重试）: {e}"),
            );
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("uid{i}")).collect()
    }

    /// 规划确定性：同输入恒同输出
    #[test]
    fn plan_deterministic() {
        let list = uids(6);
        let a = plan_today_minutes("wb", &list, "2026-12-07");
        let b = plan_today_minutes("wb", &list, "2026-12-07");
        assert_eq!(a, b);
        // 跨日重排：大概率不同（弱断言，仅防「日期未参与哈希」退化）
        let c = plan_today_minutes("wb", &list, "2026-12-08");
        assert_ne!(a, c);
    }

    /// 账号 ≥5 时恰 1 个晚间（19:00–22:30），其余白天（08:30–18:00）
    #[test]
    fn evening_slot_only_when_at_least_five() {
        for n in [1usize, 2, 4] {
            let plans = plan_today_minutes("wb", &uids(n), "2026-12-07");
            assert!(plans.iter().all(|(_, m)| *m >= DAY_START_MIN && *m < DAY_END_MIN), "n={n} 应全白天");
        }
        for n in [5usize, 8, 12] {
            let plans = plan_today_minutes("wb", &uids(n), "2026-12-07");
            let eve = plans.iter().filter(|(_, m)| *m >= EVE_START_MIN && *m < EVE_END_MIN).count();
            assert_eq!(eve, 1, "n={n} 应恰 1 个晚间账号");
            let day = plans.iter().filter(|(_, m)| *m >= DAY_START_MIN && *m < DAY_END_MIN).count();
            assert_eq!(day, n - 1);
        }
    }

    /// 白天相邻账号错峰 ≥5 分钟（正常规模不触窗口排满回卷）
    #[test]
    fn day_times_min_spread() {
        let mut plans = plan_today_minutes("wb", &uids(10), "2026-12-07");
        plans.retain(|(_, m)| *m < DAY_END_MIN);
        plans.sort_by_key(|(_, m)| *m);
        for w in plans.windows(2) {
            assert!(w[1].1 >= w[0].1 + MIN_SPREAD_MIN, "相邻账号应错峰 ≥{MIN_SPREAD_MIN} 分钟");
        }
    }

    /// 时刻落在窗口内且格式合法
    #[test]
    fn hhmm_format_and_bounds() {
        for n in [1usize, 5, 20] {
            for (_, m) in plan_today_minutes("qoder", &uids(n), "2026-12-07") {
                assert!(m >= DAY_START_MIN && m < DAY_END_MIN || m >= EVE_START_MIN && m < EVE_END_MIN);
            }
        }
        assert_eq!(hhmm(8 * 60 + 30), "08:30");
        assert_eq!(hhmm(22 * 60 + 30), "22:30");
    }

    /// 白天窗口排满回卷（>114 账号极端形态，声明放弃错峰）：不 panic、时刻全落界内、
    /// 无重复 uid、晚间名额仍恰 1 个（锚定回卷分支取模公式
    /// m = DAY_START_MIN + (m - DAY_START_MIN) % day_len 恒在窗口内）
    #[test]
    fn overflow_wrap_stays_in_bounds() {
        for n in [115usize, 130, 200] {
            let plans = plan_today_minutes("wb", &uids(n), "2026-12-07");
            assert_eq!(plans.len(), n);
            let mut seen = std::collections::HashSet::new();
            for (u, m) in &plans {
                assert!(seen.insert(u.clone()), "uid 不得重复: {u}");
                assert!(
                    (*m >= DAY_START_MIN && *m < DAY_END_MIN) || (*m >= EVE_START_MIN && *m < EVE_END_MIN),
                    "n={n} 时刻越界: {m}"
                );
            }
            let eve = plans.iter().filter(|(_, m)| *m >= EVE_START_MIN && *m < EVE_END_MIN).count();
            assert_eq!(eve, 1, "n={n} 应恰 1 个晚间账号");
        }
    }

    /// Trae 冷却判定（审查修复回归）：未在冷却 None；当日内短冷却稍后重试；
    /// 越过当日的长冷却（永久类 9_999_999_999 / DeviceSigned 拨明日 00:05）按终态
    #[test]
    fn cooldown_verdict_boundary() {
        let now = 1_765_000_000i64; // 任一 UTC 秒
        let today_end = now + 3600; // 当日 23:59:59
        assert_eq!(cooldown_verdict(now, now, today_end), None, "恰好到期 = 未在冷却");
        assert_eq!(cooldown_verdict(now - 1, now, today_end), None, "已过期 = 未在冷却");
        assert_eq!(cooldown_verdict(0, now, today_end), None, "计数条目 until=0 = 未在冷却");
        assert_eq!(cooldown_verdict(now + 1, now, today_end), Some(false), "当日内 = 稍后重试");
        assert_eq!(cooldown_verdict(today_end, now, today_end), Some(false), "恰好当日终点 = 稍后重试");
        assert_eq!(cooldown_verdict(today_end + 1, now, today_end), Some(true), "越过当日 = 终态");
        assert_eq!(cooldown_verdict(9_999_999_999, now, today_end), Some(true), "永久哨兵 = 终态");
    }

    /// 风控类失败判定：各平台信号命中、非 fail 不误判、识别不了不误判
    #[test]
    fn risk_control_classification() {
        let fail = |m: &str| TodayStatus { status: "fail".into(), message: m.into(), fail_kind: String::new(), permanent: None, updated_at: String::new() };
        // 豆包：429 / 710022004 / 风控文案
        assert!(is_risk_control_failure(PLAT_DOUBAO, &fail("签到提交：HTTP 429")));
        assert!(is_risk_control_failure(PLAT_DOUBAO, &fail("接口返回异常 code=710022004")));
        assert!(is_risk_control_failure(PLAT_DOUBAO, &fail("触发风控验证码")));
        // WB：封禁关键词（大小写不敏感）
        assert!(is_risk_control_failure(PLAT_WB, &fail("account blocked")));
        assert!(is_risk_control_failure(PLAT_WB, &fail("user is Banned")));
        // WB 会话失效不是风控
        assert!(!is_risk_control_failure(PLAT_WB, &fail("刷新失败（HTTP 401）：invalid_grant（服务端会话已失效）")));
        assert!(!is_risk_control_failure(PLAT_WB, &fail("需重新登录")));
        // Qoder：fail_kind=blocked_need_trust（风控信任未建立）
        let q = TodayStatus { status: "fail".into(), message: "被拦截".into(), fail_kind: "blocked_need_trust".into(), permanent: None, updated_at: String::new() };
        assert!(is_risk_control_failure(PLAT_QODER, &q));
        // Qoder：503 RISK_DEPENDENCY_UNAVAILABLE 暂态失败（文案含「风控」但
        // fail_kind 无 blocked 标记）不是风控终态——固定模式下走调度器退避冷却
        // 可自愈，随机模式不得当日停手（审查修复回归）
        let q503 = TodayStatus {
            status: "fail".into(),
            message: "服务端风控依赖暂不可用（503 RISK_DEPENDENCY_UNAVAILABLE），稍后将自动重试".into(),
            fail_kind: String::new(),
            permanent: None,
            updated_at: String::new(),
        };
        assert!(!is_risk_control_failure(PLAT_QODER, &q503));
        assert!(!is_settled(PLAT_QODER, &q503));
        // CodeArts：blocked 内二分（审查修复回归）——接口端点 429（自拟文案锚
        // 「上游限流」）=当日终态；5xx/凭证读取及续期暂态（同 fail_kind=blocked 但属
        // 服务端瞬时故障，固定模式按 mark_fail 退避自动重试）随机模式不得当日停手；
        // 空 fail_kind 存量行走 message 回退
        let c429 = TodayStatus {
            status: "fail".into(),
            message: "上游限流（HTTP 429），稍后自动重试".into(),
            fail_kind: "blocked".into(),
            permanent: None,
            updated_at: String::new(),
        };
        assert!(is_risk_control_failure(PLAT_CODEARTS, &c429));
        let c5xx = TodayStatus {
            status: "fail".into(),
            message: "claim 服务端错误（HTTP 503）".into(),
            fail_kind: "blocked".into(),
            permanent: None,
            updated_at: String::new(),
        };
        assert!(!is_risk_control_failure(PLAT_CODEARTS, &c5xx));
        assert!(!is_settled(PLAT_CODEARTS, &c5xx));
        // 真实形态锚定：活动列表 5xx 行带 blocked（codearts_checkin.rs 归因口径）
        let c502b = TodayStatus {
            status: "fail".into(),
            message: "活动列表不可用（HTTP 502）".into(),
            fail_kind: "blocked".into(),
            permanent: None,
            updated_at: String::new(),
        };
        assert!(!is_risk_control_failure(PLAT_CODEARTS, &c502b));
        // 续期端点 429 是凭证暂态错（codearts_oauth「续期失败（HTTP 429）」，随凭证
        // 读取暂态臂落 blocked）——不是接口限流，不得凭「429」字样判当日终态
        //（三轮审查修复回归）
        let c429r = TodayStatus {
            status: "fail".into(),
            message: "[codearts-transient] CodeArts 续期失败（HTTP 429）：upstream busy".into(),
            fail_kind: "blocked".into(),
            permanent: None,
            updated_at: String::new(),
        };
        assert!(!is_risk_control_failure(PLAT_CODEARTS, &c429r));
        assert!(!is_settled(PLAT_CODEARTS, &c429r));
        assert!(is_risk_control_failure(PLAT_CODEARTS, &fail("触发风控")));
        assert!(!is_risk_control_failure(PLAT_CODEARTS, &fail("活动列表不可用（HTTP 502）")));
        // Trae：无 message，恒不判定（保守不误杀）
        assert!(!is_risk_control_failure(PLAT_TRAE, &fail("任意失败")));
        // 非 fail 状态不判定
        let ok = TodayStatus { status: "success".into(), message: "HTTP 429".into(), fail_kind: String::new(), permanent: None, updated_at: String::new() };
        assert!(!is_risk_control_failure(PLAT_DOUBAO, &ok));
    }

    /// 结果行 time 归一（审查修复回归）：完整格式原样、仅时刻拼当日、空串保持空；
    /// 拼接产物必须能被 failed_recently 的 "%Y-%m-%d %H:%M:%S" 精确解析
    #[test]
    fn full_ts_or_prepend_date_formats() {
        let today = "2026-12-08";
        assert_eq!(full_ts_or_prepend_date("2026-12-08 09:15:00", today), "2026-12-08 09:15:00");
        assert_eq!(full_ts_or_prepend_date("09:15:00", today), "2026-12-08 09:15:00");
        assert_eq!(full_ts_or_prepend_date("", today), "");
        // 拼接产物可被 failed_recently 的解析格式命中（节流链路闭环）
        assert!(chrono::NaiveDateTime::parse_from_str(
            &full_ts_or_prepend_date("09:15:00", today),
            "%Y-%m-%d %H:%M:%S"
        )
        .is_ok());
    }

    /// CodeArts blocked 二分（审查修复回归）：fail_kind=blocked 内仅「限流」词为
    /// 终态；服务端 5xx / 凭证读取暂态错（续期 429 无「限流」词）同落 blocked 但
    /// 可重试，随机模式不得当日停手
    #[test]
    fn codearts_blocked_bisection() {
        let cs = |m: &str, fk: &str| TodayStatus {
            status: "fail".into(),
            message: m.into(),
            fail_kind: fk.into(), permanent: None,
            updated_at: String::new(),
        };
        // blocked + 限流（活动列表/claim 429 真实形态）= 风控终态
        assert!(is_risk_control_failure(
            PLAT_CODEARTS,
            &cs("[codearts-transient] 上游限流（HTTP 429），稍后自动重试", "blocked")
        ));
        // blocked + 5xx（真实形态：活动列表/claim 服务端错误）= 可重试非终态
        assert!(!is_risk_control_failure(
            PLAT_CODEARTS,
            &cs("活动列表不可用（HTTP 502）", "blocked")
        ));
        assert!(!is_risk_control_failure(
            PLAT_CODEARTS,
            &cs("claim 服务端错误（HTTP 502）", "blocked")
        ));
        // blocked + 凭证读取暂态错（codearts_oauth 续期端点 429，无「限流」词）= 可重试
        assert!(!is_risk_control_failure(
            PLAT_CODEARTS,
            &cs("[codearts-transient] 续期请求失败（HTTP 429）", "blocked")
        ));
        // fail_kind 缺失（存量旧行）保留 message 宽匹配兜底
        assert!(is_risk_control_failure(PLAT_CODEARTS, &cs("触发风控", "")));
        assert!(is_risk_control_failure(PLAT_CODEARTS, &cs("Too Many Requests", "")));
        assert!(!is_risk_control_failure(PLAT_CODEARTS, &cs("网络不可达（claim）", "")));
    }

    /// 当日永久失败按终态处理（审查修复）：qoder/codearts permanent_auth、
    /// wb 凭证级失效；buddy-ai/豆包/trae 不设永久类
    #[test]
    fn day_permanent_failures_settled() {
        let s = |_plat: &str, msg: &str, fk: &str| TodayStatus {
            status: "fail".into(),
            message: msg.into(),
            fail_kind: fk.into(), permanent: None,
            updated_at: String::new(),
        };
        // qoder/codearts：permanent_auth 终态；普通失败非终态
        assert!(is_settled(PLAT_QODER, &s(PLAT_QODER, "PAT 校验失败", "permanent_auth")));
        assert!(is_settled(PLAT_CODEARTS, &s(PLAT_CODEARTS, "token 失效", "permanent_auth")));
        assert!(!is_settled(PLAT_QODER, &s(PLAT_QODER, "网络超时", "")));
        // wb：需重新登录 / 无可用凭证 终态（对齐调度器 failed_permanent 口径）
        assert!(is_settled(PLAT_WB, &s(PLAT_WB, "刷新失败（HTTP 401）：会话已失效，需重新登录", "")));
        assert!(is_settled(PLAT_WB, &s(PLAT_WB, "无可用凭证", "")));
        assert!(!is_settled(PLAT_WB, &s(PLAT_WB, "网络超时", "")));
        // buddy-ai：不设永久类（全失败走 Err 冷却重试，401 自愈可成功）
        assert!(!is_settled(PLAT_BUDDY_AI, &s(PLAT_BUDDY_AI, "需重新登录", "")));
        // 非 fail 不判定
        assert!(!is_day_permanent_failure(PLAT_QODER, &TodayStatus {
            status: "success".into(), message: String::new(), fail_kind: "permanent_auth".into(), permanent: None, updated_at: String::new(),
        }));
    }

    /// WB 结构化归因优先（M16 回提配套回归）：签到行按 RefreshFail 类型落
    /// fail_kind=permanent_auth 判永久；刷新瞬时失败（无 fail_kind、M16 瞬时
    /// 文案无子串）非终态、当日保留重试窗口——不再依赖 message 子串反推
    #[test]
    fn wb_permanent_auth_fail_kind_wins_over_message() {
        let s = |msg: &str, fk: &str| TodayStatus {
            status: "fail".into(),
            message: msg.into(),
            fail_kind: fk.into(), permanent: None,
            updated_at: String::new(),
        };
        // 刷新接口明确 401/403 拒绝（凭证级失效）：fail_kind=permanent_auth 终态，
        // 即使文案不含「需重新登录」子串也判永久
        assert!(is_day_permanent_failure(PLAT_WB, &s("刷新失败（HTTP 401）：invalid_grant", "permanent_auth")));
        // 刷新瞬时失败（网络/5xx）：无 fail_kind、M16 瞬时文案无子串 → 可重试
        assert!(!is_day_permanent_failure(PLAT_WB, &s("刷新暂时失败（网络/响应异常或他方进程刷新中），稍后自动重试", "")));
        // 旧行（无 fail_kind）回退子串口径：既有 permanent 文案用例不回归
        assert!(is_day_permanent_failure(PLAT_WB, &s("登录态失效且刷新失败，需重新登录", "")));
        assert!(!is_day_permanent_failure(PLAT_WB, &s("网络不可达: head 失败", "")));
        // 显式 permanent 字段优先于子串回退（调度器 event_permanent 同款优先级）：
        // 签到业务失败文案透传上游文本可能恰好含永久子串，显式 false 必须压过
        // 子串误报，与调度模式口径一致（两模式不分叉）
        let sp = |msg: &str, fk: &str, perm: Option<bool>| TodayStatus {
            status: "fail".into(),
            message: msg.into(),
            fail_kind: fk.into(),
            permanent: perm,
            updated_at: String::new(),
        };
        assert!(!is_day_permanent_failure(
            PLAT_WB,
            &sp("签到失败：需重新登录后重试（code=10002）", "", Some(false))
        ));
        assert!(is_day_permanent_failure(
            PLAT_WB,
            &sp("登录态失效且刷新失败，需重新登录", "", Some(true))
        ));
        // 同 uid 同日多轮追加时以最后一行为准（today_outcomes 覆盖语义）：
        // 末行显式 false（重试后瞬时失败）压过早行 fail_kind=permanent_auth，
        // permanent 字段优先序与该语义一致
    }

    /// 失败重试节流（审查修复）：30 分钟窗口内失败暂缓、窗口外/缺失/解析失败不节流
    #[test]
    fn fail_retry_throttle_window() {
        let mk = |secs_ago: i64| TodayStatus {
            status: "fail".into(),
            message: "网络超时".into(),
            fail_kind: String::new(),
            permanent: None,
            updated_at: (chrono::Local::now() - chrono::Duration::seconds(secs_ago))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        };
        assert!(failed_recently(&mk(60)), "1 分钟前失败应节流");
        assert!(!failed_recently(&mk(31 * 60)), "31 分钟前失败应放行");
        // 未来时间戳（时钟回拨）不节流
        assert!(!failed_recently(&mk(-120)));
        // updated_at 缺失/解析失败不节流（宁多勿漏）
        let no_ts = TodayStatus { status: "fail".into(), message: "x".into(), fail_kind: String::new(), permanent: None, updated_at: String::new() };
        assert!(!failed_recently(&no_ts));
        let bad_ts = TodayStatus { status: "fail".into(), message: "x".into(), fail_kind: String::new(), permanent: None, updated_at: "not-a-time".into() };
        assert!(!failed_recently(&bad_ts));
        // 非 fail 不节流
        let ok = TodayStatus { status: "success".into(), message: String::new(), fail_kind: String::new(), permanent: None, updated_at: mk(60).updated_at };
        assert!(!failed_recently(&ok));
    }

    /// 终态判定：成功/已签/跳过/风控失败终态；普通失败非终态
    #[test]
    fn is_settled_rules() {
        let s = |st: &str, m: &str| TodayStatus { status: st.into(), message: m.into(), fail_kind: String::new(), permanent: None, updated_at: String::new() };
        assert!(is_settled(PLAT_WB, &s("success", "")));
        assert!(is_settled(PLAT_WB, &s("already", "")));
        assert!(is_settled(PLAT_WB, &s("skip", "体验版未满足资格")));
        assert!(is_settled(PLAT_WB, &s("fail", "account blocked")));
        assert!(!is_settled(PLAT_WB, &s("fail", "网络超时")));
    }

    /// 「频率/频繁」限流文案剔除口径（审查问题2 回归锁定，按现状 3.9.10 收窄
    /// 后的 is_risk_control_failure 断言）：429 纯限流不判终态（可重试），混合
    /// 封禁词仍判终态；「频率」「频繁」在 WB/buddy-ai 与豆包侧均不收入终态词表
    #[test]
    fn frequency_limit_wording_not_terminal() {
        let fail = |m: &str| TodayStatus { status: "fail".into(), message: m.into(), fail_kind: String::new(), permanent: None, updated_at: String::new() };
        // WB/buddy-ai：429/频率/频繁 纯限流 → 可重试非终态
        assert!(!is_risk_control_failure(PLAT_WB, &fail("请求过于频繁（HTTP 429）")));
        assert!(!is_risk_control_failure(PLAT_WB, &fail("操作频率超限，请稍后再试")));
        assert!(!is_risk_control_failure(PLAT_BUDDY_AI, &fail("签到频繁，稍后重试")));
        // WB：混合封禁词仍判终态（账号级封禁不受限流词排除影响）
        assert!(is_risk_control_failure(PLAT_WB, &fail("请求过于频繁，account disabled")));
        assert!(is_risk_control_failure(PLAT_WB, &fail("banned: 频繁请求")));
        // 豆包：「限流」是终态词（is_risk_stop_signal 同口径），「频率/频繁」不是
        assert!(is_risk_control_failure(PLAT_DOUBAO, &fail("触发限流")));
        assert!(!is_risk_control_failure(PLAT_DOUBAO, &fail("请求频率过高")));
    }

    /// 随机模式当日尝试上限（审查问题2 回归）：结果行推进才计数、达限终态、
    /// updated_at 缺失/未推进不烧额度、恰好达限边界
    #[test]
    fn attempt_cap_verdict_rules() {
        // 无历史 + 新结果行：计数 1，未达限
        assert_eq!(attempt_cap_verdict(0, "", "2026-12-16 09:00:00"), (false, 1, true));
        // 历史计数 + 结果行推进：累加
        assert_eq!(attempt_cap_verdict(3, "2026-12-16 09:00:00", "2026-12-16 09:30:00"), (false, 4, true));
        // 达限边界：第 6 次新尝试恰达上限（n=5 时计入第 6 次 → capped）
        assert_eq!(attempt_cap_verdict(5, "2026-12-16 09:00:00", "2026-12-16 09:30:00"), (true, 6, true));
        // 已达限 + 无新结果行（冷却中 tick 重读）：保持达限但不重复计数
        assert_eq!(attempt_cap_verdict(6, "2026-12-16 09:30:00", "2026-12-16 09:30:00"), (true, 6, false));
        // 冷却中/未到时刻（无结果行推进）：不计数不达限——不烧合法补签机会
        assert_eq!(attempt_cap_verdict(5, "2026-12-16 09:30:00", "2026-12-16 09:30:00"), (false, 5, false));
        // updated_at 缺失（老平台无时间戳）：不计新数、不达限（fail-open）
        assert_eq!(attempt_cap_verdict(5, "2026-12-16 09:00:00", ""), (false, 5, false));
        // 结果行时间戳回退（时钟回拨/乱序写）：不视为新尝试
        assert_eq!(attempt_cap_verdict(5, "2026-12-16 10:00:00", "2026-12-16 09:30:00"), (false, 5, false));
    }
}
