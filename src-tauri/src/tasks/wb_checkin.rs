//! WorkBuddy 一键签到（F-15/F-16/F-55）+ 成长中心（T2.5/F-17）+ token 惰性续期（F-09）。
//! 原 src-python/workbuddy_checkin.py 的 Rust 移植，逐函数对齐：
//! - 签到：checkin_status（新路径回退旧路径）→ checkin_do（域名双探测 + 已签容错 + 奖励宽容解析）
//!   → 余额差值兜底（F-17，仅差值>0 采信）→ 401 刷新一次重试（F-09，禁二次刷新）
//! - 成长：travel（status→三态：Arrived 领奖+出发 / InTransit 跳过 / Idle 空闲直接
//!   出发，issue #210）/ lottery（chances→draw 循环上限 20）/
//!   tasks（has_reward 过滤 → accept）各步独立容错，401 同款刷新重试
//! - NDJSON 事件契约（wb-checkin-progress 管线，前端逐行 JSON.parse）：
//!   start {type,total[,mode]} / account {user_id,name,status,message[,reward]
//!   [,reward_pending,pre_balance,pre_wb_credits][,checkin_streak],index} /
//!   growth {type:"growth",...,checkin_streak,index} / done {type:"done"[,mode],ok,already,failed}
//! - 结果 90 天滚动存储；刷新成功回写账号池过期时间（调度/到期日历数据源）
//! 红线：全程零 token 输出（凭证不入日志/事件）。

use serde_json::{json, Map, Value};

use crate::fs_utils;
use crate::state::AppState;

use super::{http_agent, http_agent_with_proxy};
use super::wb_common::{self, Creds};

/// 盲盒抽取循环上限（防接口异常时死循环；正常 balance 会归零）
const LOTTERY_MAX_DRAWS: usize = 20;

/// 签到间隔抖动（P4 防风控）：在配置 gap 基础上乘 0.5–1.5 的随机系数，
/// 打散固定间隔节奏（无 rand 依赖，纳秒熵源）。gap=0（关闭间隔）不抖动。
fn jittered_gap_secs(gap_secs: u64) -> u64 {
    if gap_secs == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let jittered = gap_secs * (500 + u64::from(nanos % 1000)) / 1000;
    // 下限钳制（审查修复）：小 gap 整数除法可能得 0（如 gap=1 且 nanos%1000<500），
    // 间隔失效——钳到 max(1, gap/2)，保持抖动区间 [0.5gap, 1.5gap) 的下界语义
    jittered.max(gap_secs / 2).max(1)
}

/// 签到轮次参数（对齐 python --uid/--skip-checked/--skip-expired/--lazy-hours）
#[derive(Clone, Default)]
pub struct CheckinOpts {
    pub uids: Vec<String>,
    /// 对齐 python --skip-checked 形参（python 侧同样声明未消费：
    /// 「今日已签」实际由 checkin_status 预检兜底返回 already）；保留字段维持调用方契约
    #[allow(dead_code)]
    pub skip_checked: bool,
    pub skip_expired: bool,
    pub lazy_hours: i64,
}

impl CheckinOpts {
    /// 每日计划任务默认（--json-stream --skip-checked，lazy 24h）
    pub fn daily() -> Self {
        Self {
            skip_checked: true,
            lazy_hours: 24,
            ..Default::default()
        }
    }
}

/// 成长中心开关（对齐 python --growth-travel/--growth-lottery/--growth-tasks）
#[derive(Clone, Copy, Default)]
pub struct GrowthOpts {
    pub travel: bool,
    pub lottery: bool,
    pub tasks: bool,
}

/// 区域端点表（对齐 python _urls_for；base 不带尾斜杠）
struct Urls {
    base: &'static str,
    checkin_status: String,
    checkin_status_old: String,
    checkin_do: String,
    travel_status: String,
    travel_claim: String,
    travel_config: String,
    travel_depart: String,
    lottery_chances: String,
    lottery_draw: String,
    tasks: String,
    tasks_accept: String,
    energy: String,
    streak: String,
}

fn urls_for(base: &'static str) -> Urls {
    let b = base;
    let g = format!("{b}/v2/activity/growth");
    Urls {
        base,
        checkin_status: format!("{b}/v2/billing/meter/checkin-activity-status"),
        checkin_status_old: format!("{b}/v2/billing/meter/checkin-status"),
        checkin_do: format!("{b}/v2/billing/meter/daily-checkin"),
        travel_status: format!("{g}/buddy/travel/status"),
        travel_claim: format!("{g}/buddy/travel/claim"),
        travel_config: format!("{g}/buddy/travel/config"),
        travel_depart: format!("{g}/buddy/travel/depart"),
        lottery_chances: format!("{g}/lottery/chances"),
        lottery_draw: format!("{g}/lottery/draw"),
        tasks: format!("{g}/tasks"),
        tasks_accept: format!("{g}/tasks/accept"),
        energy: format!("{g}/energy"),
        streak: format!("{g}/streak"),
    }
}

impl Urls {
    /// 备用域名端点表（§2.2 域名双探测）：主域名网络不可达时切换重试一次
    fn alt(&self) -> Urls {
        let bases = wb_common::billing_bases("");
        let alt = if bases[0] == self.base { bases[1] } else { bases[0] };
        urls_for(alt)
    }
}

// ── 解析辅助（对齐 python _num_or_none / _scalar_of / bool(v)）─────────────

/// 奖励/余额数值归一：数字或纯数字字符串 → f64，其余 None（不递归，对齐 _num_or_none）
fn num_or_none(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    match v {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// python bool() 语义（0/""/null/false → false，其余 true）
fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map_or(true, |f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(_)) => true,
    }
}

/// 嵌套对象按常用数值键归一（energy/streak 兼容 {current:..} 等对象返回，
/// 修复前端「连签 [object Object] 天」展示）
fn scalar_of(v: &Value) -> Option<f64> {
    if let Some(m) = v.as_object() {
        for k in ["current", "days", "count", "value", "num", "total", "streak", "energy"] {
            if let Some(x) = m.get(k) {
                if !x.is_null() {
                    return scalar_of(x);
                }
            }
        }
        return None;
    }
    num_or_none(Some(v))
}

/// 签到连签天数（issue #180）：checkin-activity-status 响应的 streak_days——
/// 与 growth/streak 的「活跃连签」（使用事件驱动）是两个不同指标
fn streak_days_from(body: &Value) -> Option<f64> {
    num_or_none(fs_utils::dig(body, &["streak_days", "streakDays"]))
}

/// 延迟到账判定（issue #180）：credit_delayed 真值 = 签到积分次日到账（此时
/// data.credit 常为空，不应记「奖励未识别」）
fn delayed_credit_pending(body: &Value) -> bool {
    py_truthy(fs_utils::dig(body, &["credit_delayed", "creditDelayed"]))
}

/// T+1 待入账差值回填（issue #180）：billing meter 优先、WB credits 兜底（与
/// 签到当场差值兜底同序），仅差值 >0 采信（防并发扣减负值误报）
fn backfill_diff(
    pre_billing: Option<f64>,
    post_billing: Option<f64>,
    pre_wb: Option<f64>,
    post_wb: Option<f64>,
) -> Option<f64> {
    let round2 = |d: f64| (d * 100.0).round() / 100.0;
    if let (Some(pre), Some(post)) = (pre_billing, post_billing) {
        if post > pre {
            return Some(round2(post - pre));
        }
    }
    if let (Some(pre), Some(post)) = (pre_wb, post_wb) {
        if post > pre {
            return Some(round2(post - pre));
        }
    }
    None
}

/// 递归深挖奖励数额：键名含奖励语义子串的数值字段（宽容解析，对齐 doubao_quota
/// deep dig 模式）。刻意不含 balance/total/remaining 语义——避免把账户余额误当本次奖励。
fn deep_reward_dig(v: &Value, depth: usize) -> Option<f64> {
    if depth > 8 {
        return None;
    }
    match v {
        Value::Object(m) => {
            for (k, val) in m {
                let kl = k.to_ascii_lowercase();
                let looks_reward = ["reward", "bonus", "earned", "add_integral", "add_credits", "addcredit", "integral_add", "gain", "obtain", "prize"]
                    .iter()
                    .any(|s| kl.contains(s));
                if looks_reward {
                    if let Some(n) = num_or_none(Some(val)) {
                        return Some(n);
                    }
                }
            }
            for val in m.values() {
                if val.is_object() || val.is_array() {
                    if let Some(n) = deep_reward_dig(val, depth + 1) {
                        return Some(n);
                    }
                }
            }
            None
        }
        Value::Array(a) => a.iter().find_map(|x| deep_reward_dig(x, depth + 1)),
        _ => None,
    }
}

/// 递归找余额数值字段：键名含 remain/balance（大小写不敏感，排除 total；不含
/// 裸 capacity——CapacitySize/UsedCapacity 是总量/已用键，当余额即翻倍类错误，
/// 对齐 wb_credits M3「总量不当余额」原则）。
/// 用于 billing summary 结构未知时的余额差值兜底（pre/post 同结构，首命中稳定）。
fn deep_balance_dig(v: &Value, depth: usize) -> Option<f64> {
    if depth > 8 {
        return None;
    }
    match v {
        Value::Object(m) => {
            for (k, val) in m {
                let kl = k.to_ascii_lowercase();
                if (kl.contains("remain") || kl.contains("balance")) && !kl.contains("total") {
                    if let Some(n) = num_or_none(Some(val)) {
                        return Some(n);
                    }
                }
            }
            for val in m.values() {
                if val.is_object() || val.is_array() {
                    if let Some(n) = deep_balance_dig(val, depth + 1) {
                        return Some(n);
                    }
                }
            }
            None
        }
        Value::Array(a) => a.iter().find_map(|x| deep_balance_dig(x, depth + 1)),
        _ => None,
    }
}

/// 奖励数额一律以接口返回为准，不硬编码（F-17 红线）；无奖励回退 raw 摘要
fn reward_text(body: Option<&Value>, raw: &str) -> String {
    let r = body.and_then(|b| fs_utils::dig(b, &["reward", "credits", "points", "amount", "value"]));
    match r {
        Some(v) if !v.is_null() => format!("+{v}"),
        _ => {
            let t: String = raw.chars().take(60).collect();
            if t.is_empty() { "ok".to_string() } else { t }
        }
    }
}

fn s_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

/// 取首个真值字符串（对齐 python `a or b or c`：空串视为假）
fn first_str(parts: &[Option<String>]) -> String {
    parts
        .iter()
        .flatten()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_default()
}

// ── 签到端点（对齐 python checkin_status / checkin_do / fetch_balance）─────

/// 查询今日是否已签：新路径回退旧路径；返回 (today_checked_in, streak_days, status_ok)。
/// streak_days（issue #180）：同响应携带的签到连签天数，此前被丢弃导致前端只能
/// 展示 growth/streak 的活跃连签
fn checkin_status(
    agent: &ureq::Agent,
    headers: &[(String, String)],
    urls: &Urls,
) -> (Option<bool>, Option<f64>, bool) {
    for url in [&urls.checkin_status, &urls.checkin_status_old] {
        let (status, body) = wb_common::post_json(agent, url, headers, &json!({}));
        if status == 401 {
            return (None, None, false);
        }
        if status == 200 {
            if let Some(b) = body.filter(|b| b.is_object()) {
                let mut v = fs_utils::dig(&b, &["today_checked_in", "todayCheckedIn", "checked_in", "checkedIn"]);
                if v.is_none() {
                    // 部分响应以 0/1 表达
                    v = fs_utils::dig(&b, &["checked", "is_checked"]);
                }
                if let Some(v) = v {
                    return (Some(py_truthy(Some(v))), streak_days_from(&b), true);
                }
                return (None, streak_days_from(&b), true); // 200 但字段缺失：视为未知但不失败（执行时容错）
            }
        }
        // 其它状态码尝试旧路径
    }
    (None, None, false)
}

/// 签到执行。返回 (kind, message, reward, delayed, checkin_streak, dbg_keys)：
/// success / already / fail（auth 由调用方刷新重试）；delayed = 成功但奖励为空且
/// 带 credit_delayed（积分次日到账，issue #180）；checkin_streak = 签到响应内
/// streak_days（post-checkin 口径，比预检值新——当日首签时预检值少 1）；
/// dbg_keys = 成功但奖励未识别时的响应键路径（仅键名不含值，供 app.log 诊断
/// 校准，见 process_account）
fn checkin_do(
    agent: &ureq::Agent,
    headers: &[(String, String)],
    urls: &Urls,
) -> (String, String, Option<f64>, bool, Option<f64>, Option<String>) {
    let (mut status, mut body, mut raw) =
        wb_common::post_json_raw(agent, &urls.checkin_do, headers, &json!({}));
    if status == 0 {
        // 域名双探测（§2.2）：主域名网络不可达 → 备用域名重试一次
        let alt = urls.alt().checkin_do;
        if alt != urls.checkin_do {
            let r = wb_common::post_json_raw(agent, &alt, headers, &json!({}));
            status = r.0;
            body = r.1;
            raw = r.2;
        }
    }
    if status == 401 {
        return ("auth".into(), "登录态失效（401）".into(), None, false, None, None);
    }
    let code: Option<i64> = body
        .as_ref()
        .and_then(|b| b.get("code"))
        .and_then(Value::as_i64)
        .or_else(|| body.as_ref().and_then(|b| fs_utils::dig(b, &["code"])).and_then(Value::as_i64));
    let message = body
        .as_ref()
        .and_then(|b| fs_utils::dig(b, &["message", "msg"]))
        .map(|v| s_of(Some(v)));
    if status == 0 {
        let head: String = raw.chars().take(120).collect();
        return ("fail".into(), format!("网络不可达: {head}"), None, false, None, None);
    }
    if (200..=201).contains(&status) || code.is_some_and(|c| c == 0 || c == 200) {
        // 奖励数额以接口返回为准，不硬编码（F-17）；精确键未命中走递归深挖，
        // 仍无则兜底走签到前后余额差值（process_account）。
        // issue #180：服务端奖励在 data.credit（单数）——精确键表补 credit（dig
        // 精确等值匹配不会命中 credits_packages 等余额字段；deep_reward_dig 的
        // contains 表刻意不加裸 credit，避免误命中余额类字段）
        let reward = body.as_ref().and_then(|b| {
            num_or_none(fs_utils::dig(
                b,
                &[
                    "reward", "credits", "credit", "points", "amount", "integral", "score",
                    "bonus", "reward_amount", "add_integral", "addCredits", "earned",
                ],
            ))
            .or_else(|| deep_reward_dig(b, 0))
        });
        // issue #180：credit_delayed 真值 = 积分次日到账（常伴随 credit 为空），
        // 标记待入账而非「未识别」（调用方据此区分展示与 T+1 回填）
        let delayed = reward.is_none() && body.as_ref().is_some_and(delayed_credit_pending);
        // 签到连签（post-checkin）：签到响应自带 streak_days，当日首签时比
        // 预检值新 1 天（审查修复：预检值在成功路径会少计当日）
        let checkin_streak = body.as_ref().and_then(|b| streak_days_from(b));
        // 奖励未识别时收集响应键路径（不含值）供诊断校准
        let dbg_keys = if reward.is_none() && !delayed {
            body.as_ref().map(|b| {
                let mut paths = Vec::new();
                collect_key_paths(b, "", 0, &mut paths);
                paths.join(" | ")
            })
        } else {
            None
        };
        return ("success".into(), "签到成功".into(), reward, delayed, checkin_streak, dbg_keys);
    }
    // 已签容错（F-15）：code:10001 / message 含「已签到」/「repeat」
    let msg_low = message.as_deref().unwrap_or("").to_ascii_lowercase();
    if code == Some(10001)
        || ["已签到", "repeat", "already"].iter().any(|k| msg_low.contains(k))
    {
        // already 响应同样可能带 streak_days（post-checkin 口径）
        let checkin_streak = body.as_ref().and_then(|b| streak_days_from(b));
        return ("already".into(), "今日已签到".into(), None, false, checkin_streak, None);
    }
    let head: String = raw.chars().take(120).collect();
    let shown = message
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| if head.is_empty() { format!("HTTP {status}") } else { head });
    (
        "fail".into(),
        format!("{shown}（code={}）", code.map(|c| c.to_string()).unwrap_or_else(|| "None".into())),
        None,
        false,
        None,
        None,
    )
}

/// 收集 JSON 键路径（深度/数量受限；只采集键名不采集值——诊断用，避免敏感信息入日志）
fn collect_key_paths(v: &Value, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 6 || out.len() >= 40 {
        return;
    }
    match v {
        Value::Object(m) => {
            for (k, val) in m {
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                out.push(p.clone());
                collect_key_paths(val, &p, depth + 1, out);
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate().take(3) {
                collect_key_paths(x, &format!("{prefix}[{i}]"), depth + 1, out);
            }
        }
        _ => {}
    }
}

/// 查询当前通用积分余额（get-user-resource-summary，与积分页同口径）。
/// 网络失败/解析失败返回 None——仅用于签到获得积分差值兜底，不阻塞签到。
fn fetch_balance(agent: &ureq::Agent, headers: &[(String, String)], base: &str) -> Option<f64> {
    let path = "/billing/meter/get-user-resource-summary";
    let (mut status, mut body) = wb_common::post_json(agent, &format!("{base}{path}"), headers, &json!({}));
    if status == 0 {
        let alt = if base == wb_common::BILLING_BASE_CN {
            wb_common::BILLING_BASE_GLOBAL
        } else {
            wb_common::BILLING_BASE_CN
        };
        if alt != base {
            let r = wb_common::post_json(agent, &format!("{alt}{path}"), headers, &json!({}));
            status = r.0;
            body = r.1;
        }
    }
    if status != 200 {
        return None;
    }
    let b = body?;
    // 与积分页统一解析器（wb_credits::balance_from_summary）：聚合父字段 +
    // Packages[] 明细并存时不翻倍（issue #120），pre/post 与积分页口径一致；
    // deep_balance_dig 保留为最后回退。
    crate::tasks::wb_credits::balance_from_summary(&b).or_else(|| deep_balance_dig(&b, 0))
}

/// WB credits 域余额（WorkBuddy 积分账本）：billing meter 是通用积分账本，
/// 签到奖励入 WB 积分——billing 差值恒 0 时用 credits 差值兜底
fn fetch_wb_credits_balance(state: &AppState, aid: &str) -> Option<f64> {
    let parsed = crate::tasks::wb_credits::fetch_credits(state, Some(aid), true).ok()?;
    parsed
        .get("accounts")?
        .as_array()?
        .iter()
        .find(|a| a.get("user_id").and_then(Value::as_str) == Some(aid))
        .and_then(|a| a.get("balance"))
        .and_then(Value::as_f64)
}

// ── 账号池回写 / 结果存储 ──────────────────────────────────────────────────

/// 刷新成功后回写账号池 token 过期时间（调度/到期日历数据源）
fn sync_pool_expiry(state: &AppState, aid: &str, creds: &Creds) {
    // SQLite 化（P3）：wb_accounts 表
    // 读-改-写互斥：罩住 load→改→save 段，防命令/后台/调度线程旧副本整文档覆盖
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool: Value = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
    let mut changed = false;
    if let Some(accounts) = pool.get_mut("accounts").and_then(Value::as_array_mut) {
        for a in accounts.iter_mut() {
            if a.get("id").and_then(Value::as_str) == Some(aid) {
                if let Some(exp) = creds.expires_at_ms {
                    a["access_token_expires_at"] = json!(exp.div_euclid(1000));
                }
                if let Some(rexp) = creds.refresh_expires_at_ms {
                    a["refresh_token_expires_at"] = json!(rexp.div_euclid(1000));
                }
                a["needs_relogin"] = json!(false);
                a["relogin_reason"] = json!("");
                changed = true;
            }
        }
    }
    if changed {
        let _ = crate::store::docs::wb_pool_save(&crate::store::db(&state.data_dir), &pool);
    }
}

/// wb_checkin_results 文档写互斥（2026-11-20 审查修复，Medium）：append_results /
/// try_backfill_pending 均为整文档 load→改→save 且无锁——GUI 手动签到与 schtasks
/// CLI 轮次并发时后保存方整表覆盖先保存方，本轮签到事件或 T+1 回填结果丢失
/// （pending 标记被覆盖后差值回填永久失效，pre_balance 基准随之丢失）。
/// 对齐 doubao_checkin_results::record_day_at 同款双层锁：进程内 Mutex 串行化 +
/// CrossProcLock 跨进程互斥；跨进程锁 Busy/机制性失败降级进程内锁继续写（尽力
/// 不丢——签到记录为本进程侧产出，跳过即永久丢失，与 doubao skip_on_busy 路径
/// 语义不同；残余竞态窗口由 SQLite 写原子性兜底）。权衡：try_backfill 持锁跨越
/// 余额查询网络往返（秒级），他进程写方最长等待 3s 后降级。
static RESULTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 签到结果 90 天滚动存储（趋势/日志数据源，F-55/F-22；SQLite 化 P3：wb_checkin_results 表）
fn append_results(state: &AppState, events: &[Value]) {
    let _g = RESULTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cross = match crate::tasks::qoder_common::CrossProcLock::try_acquire_ns(
        &state.data_dir,
        "wb_checkin",
        "append_results",
        3_000,
    ) {
        (Some(g), _) => Some(g),
        (None, Some(fail)) => {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "[wb_checkin] 结果落库跨进程锁未获取（{}），降级进程内锁继续写",
                    fail.describe()
                ),
            );
            None
        }
        (None, None) => None,
    };
    let store = crate::store::db(&state.data_dir);
    let mut data: Value = crate::store::docs::wb_checkin_results_load(&store);
    // P2 审查修复：降级路径保存前重读合并（对齐 doubao_checkin_results.rs:252-288
    // 口径）——降级意味着与持锁方并发，首次 load 到 save 之间持锁方可能已落盘新行
    //（签到 success+reward / T+1 回填），直接以过期快照 save 会整体覆盖丢数据。
    // 重读成功则以最新视图为基础再合并本批事件（事件均为新增 append 行，无状态
    // 覆盖语义，无需按 uid 合并；重读失败沿用首次快照尽力落库，与 doubao 口径一致）
    let degraded = _cross.is_none();
    if degraded {
        match crate::store::docs::wb_checkin_results_try_load(&store) {
            Some(fresh) => data = fresh,
            None => {
                crate::fs_utils::app_log(
                    &state.data_dir,
                    "[wb_checkin] 降级重读失败，沿用首次快照继续落库",
                );
            }
        }
    }
    let results: Vec<Value> = data
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut kept: Vec<Value> = results
        .into_iter()
        .filter(|r| r.get("date").and_then(Value::as_str).unwrap_or("") >= cutoff.as_str())
        .collect();
    for ev in events {
        let mut rec = json!({
            "date": today,
            "time": fs_utils::now_ts(),
            "user_id": ev.get("user_id").cloned().unwrap_or_default(),
            "name": ev.get("name").cloned().unwrap_or_default(),
            "status": ev.get("status").cloned().unwrap_or_default(),
            "message": ev.get("message").cloned().unwrap_or_default(),
        });
        if let Some(r) = ev.get("reward").filter(|r| !r.is_null()) {
            rec["reward"] = r.clone();
        }
        // 失败记录行显式 permanent 字段（M16 回提配套）：刷新路径按 RefreshFail
        // 类型在事件产出点定格，下游不再按 message 子串反推。同时落结构化归因
        // fail_kind=permanent_auth（对齐 qoder/codearts 口径），随机签到
        // is_day_permanent_failure 直接判型；success/already 不设字段
        if ev.get("status").and_then(Value::as_str) == Some("fail") {
            let perm = ev.get("permanent").and_then(Value::as_bool).unwrap_or(false);
            rec["permanent"] = json!(perm);
            if perm {
                rec["fail_kind"] = json!("permanent_auth");
            }
        }
        // 待入账记录（issue #180）：存 pending 标记 + 签到前余额，供 T+1 差值回填
        if ev.get("reward_pending").and_then(Value::as_bool) == Some(true) {
            rec["reward_pending"] = json!(true);
            for k in ["pre_balance", "pre_wb_credits"] {
                if let Some(v) = ev.get(k).filter(|v| !v.is_null()) {
                    rec[k] = v.clone();
                }
            }
        }
        kept.push(rec);
    }
    data["results"] = json!(kept);
    let _ = crate::store::docs::wb_checkin_results_save(&store, &data);
}

/// T+1 待入账回填入口（issue #180）：加载结果文档 → 差值回填 → 有变更则落库。
/// success/already 主流程与 already 早返回分支共用。返回回填的差值。
fn try_backfill_pending(
    state: &AppState,
    aid: &str,
    agent: &ureq::Agent,
    headers: &[(String, String)],
    base: &str,
) -> Option<f64> {
    // 与 append_results 同款双层锁（2026-11-20 审查修复）：同段 load→改→save，
    // 与 GUI/CLI 并发轮次互斥；持锁跨越余额查询网络往返（见 RESULTS_LOCK 注释权衡）
    let _g = RESULTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cross = match crate::tasks::qoder_common::CrossProcLock::try_acquire_ns(
        &state.data_dir,
        "wb_checkin",
        "append_results",
        3_000,
    ) {
        (Some(g), _) => Some(g),
        (None, Some(fail)) => {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "[wb_checkin] T+1 回填跨进程锁未获取（{}），降级进程内锁继续写",
                    fail.describe()
                ),
            );
            None
        }
        (None, None) => None,
    };
    let mut results: Value =
        crate::store::docs::wb_checkin_results_load(&crate::store::db(&state.data_dir));
    let diff = backfill_pending_reward(state, aid, agent, headers, base, &mut results)?;
    let _ = crate::store::docs::wb_checkin_results_save(&crate::store::db(&state.data_dir), &results);
    Some(diff)
}

/// T+1 待入账差值回填（issue #180）：找该账号最近一条 reward_pending 且 date < 今日的
/// 记录，用当前余额 - 记录中签到前余额（billing 优先，WB credits 兜底，仅差值>0
/// 采信）回填 reward 并清 pending 标记。无待回填记录时不发起任何网络请求。
/// 返回回填的差值（None = 无待回填记录或差值未命中）。
fn backfill_pending_reward(
    state: &AppState,
    aid: &str,
    agent: &ureq::Agent,
    headers: &[(String, String)],
    base: &str,
    results: &mut Value,
) -> Option<f64> {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let recs = results.get_mut("results")?.as_array_mut()?;
    let idx = recs.iter().rposition(|r| {
        r.get("reward_pending").and_then(Value::as_bool) == Some(true)
            && r.get("user_id").and_then(Value::as_str) == Some(aid)
            && r
                .get("date")
                .and_then(Value::as_str)
                .is_some_and(|d| d < today.as_str())
    })?;
    let rec = &recs[idx];
    let pre_b = rec.get("pre_balance").and_then(Value::as_f64);
    let pre_w = rec.get("pre_wb_credits").and_then(Value::as_f64);
    if pre_b.is_none() && pre_w.is_none() {
        return None; // 无签到前余额基准，无法差值回填（保持待入账态）
    }
    let post_b = fetch_balance(agent, headers, base);
    let post_w = fetch_wb_credits_balance(state, aid);
    let diff = backfill_diff(pre_b, post_b, pre_w, post_w)?;
    recs[idx]["reward"] = json!(diff);
    recs[idx]["reward_pending"] = json!(false);
    Some(diff)
}

// ── 签到主流程 ─────────────────────────────────────────────────────────────

/// 刷新失败 → 是否凭证级永久失效（重新登录才可解）：仅 Auth（refresh 接口 4xx/401/
/// 403 明确拒绝）与 NoRefreshToken（无刷新令牌，永不自愈）归永久；Network（含 5xx/
/// 超时/断网）/BadResponse/Busy 属瞬时失败，保留当日重试窗口。刷新路径的永久性
/// 归类走本类型判定，替代下游对错误文案的子串反推（M16 回提配套）。
pub(crate) fn refresh_fail_permanent(f: Option<&wb_common::RefreshFail>) -> bool {
    matches!(
        f,
        Some(wb_common::RefreshFail::Auth) | Some(wb_common::RefreshFail::NoRefreshToken)
    )
}

/// WB 失败事件 → 当日永久失败判定：显式 `permanent` 字段优先（刷新路径按
/// RefreshFail 类型在事件产出点定格，下游不再依赖 message 子串反推）；缺字段
/// 回退 message 子串口径（兼容旧事件与非刷新类错误，不扩大改动面）。
pub(crate) fn event_permanent(e: &Value) -> bool {
    if let Some(p) = e.get("permanent").and_then(Value::as_bool) {
        return p;
    }
    let m = e.get("message").and_then(Value::as_str).unwrap_or("");
    m.contains("需重新登录") || m.contains("无可用凭证")
}

/// 处理单账号签到（含 401 刷新一次重试）。返回 account 事件（不含 index）
fn process_account(state: &AppState, agent: &ureq::Agent, acct: &Value, opts: &CheckinOpts) -> Value {
    let aid = s_of(acct.get("id"));
    let name = first_str(&[
        acct.get("nickname").and_then(Value::as_str).map(str::to_string),
        Some(s_of(acct.get("uid")).chars().take(8).collect()),
        Some(aid.clone()),
    ]);
    let base_ev = json!({"user_id": aid, "name": name});
    if opts.skip_expired && py_truthy(acct.get("needs_relogin")) {
        return json!({ "user_id": aid, "name": base_ev["name"], "status": "fail", "permanent": true, "message": "需重新登录，已跳过" });
    }
    let (creds, refreshed, note) = wb_common::ensure_fresh(state, agent, acct, opts.lazy_hours);
    if creds.access_token.is_empty() {
        // vault_down（vault 系统性故障读出空凭证）属暂态，不得判永久当日剔除；
        // 确实无凭证（no_credential）重试无解，判永久（issue #153 同口径）
        let (msg, perm) = if note == "vault_down" {
            (
                "凭证加密存储暂时不可用（vault 故障），稍后自动恢复".to_string(),
                false,
            )
        } else {
            (format!("无可用凭证（{note}）"), true)
        };
        return json!({ "user_id": aid, "name": base_ev["name"], "status": "fail", "permanent": perm, "message": msg });
    }
    if refreshed {
        sync_pool_expiry(state, &aid, &creds);
    }
    let base = wb_common::region_billing_base(&creds.domain);
    let urls = urls_for(base);
    let mut headers = wb_common::build_auth_headers(&creds, false);
    let (checked, status_streak, ok) = checkin_status(agent, &headers, &urls);
    if ok && checked == Some(true) {
        let mut ev = json!({ "user_id": aid, "name": base_ev["name"], "status": "already", "message": "今日已签到" });
        if let Some(s) = status_streak {
            ev["checkin_streak"] = json!(s);
        }
        // T+1 待入账回填在早返回分支同样执行：今日已在别处签到时主流程不可达，
        // 漏跑会导致昨日 pending 当日不回填（审查修复）
        if let Some(diff) = try_backfill_pending(state, &aid, agent, &headers, base) {
            ev["message"] = json!(format!("今日已签到；昨日待入账积分已到账 +{diff}"));
        }
        return ev;
    }
    // 签到前余额（获得积分差值兜底数据源；两级恒取：①billing meter 通用积分
    // ②WB credits 域 WorkBuddy 积分——查询失败不阻塞签到。恒取两级的原因：
    // billing 前值可能成功但余额恰好不变（签到加的是 WB 积分账本），差值恒 0 时
    // 仍需 WB credits 差值兜底）
    let pre_balance = fetch_balance(agent, &headers, base);
    let pre_wb_credits = fetch_wb_credits_balance(state, &aid);
    let (mut kind, mut message, mut reward, mut delayed, mut do_streak, mut dbg_keys) =
        checkin_do(agent, &headers, &urls);
    // 失败事件的永久性标记（None = 非刷新类失败，构建事件时按可重试落 false）
    let mut permanent_mark: Option<bool> = None;
    if kind == "auth" {
        // 401：刷新一次仅重试失败分支（禁止二次刷新，F-09）。
        // H-1：加锁刷新 + 二次检查（他人已刷新落库直接复用）+ 内部落库
        let (new, fail_reason, fail_detail) = wb_common::refresh_token_once_locked(state, agent, &aid, &creds);
        match new {
            Some(new) => {
                sync_pool_expiry(state, &aid, &new);
                // 审查修复（2026-12-24 B）：刷新成功即凭证自愈，清除近期 401 探活标记
                //（键空间 = wb_accounts.id，与 note_wb_401 / 其他 clear_wb_401 清写点一致）
                wb_common::clear_wb_401(&aid);
                headers = wb_common::build_auth_headers(&new, false);
                let r = checkin_do(agent, &headers, &urls);
                kind = r.0;
                message = r.1;
                reward = r.2;
                delayed = r.3;
                do_streak = r.4;
                dbg_keys = r.5;
                // 二次失败（审查 P1-4）：新凭证仍 401 → 凭证实际已失效，
                // 标记重登录，归一为 fail
                if kind == "auth" {
                    wb_common::mark_needs_relogin(state, &aid, "签到重试后仍 401");
                    kind = "fail".into();
                    message = "登录态失效（刷新后仍 401），需重新登录".into();
                    permanent_mark = Some(true);
                    reward = None;
                    delayed = false;
                    do_streak = None;
                }
            }
            None => {
                // 凭证失效才标记重登录；网络故障/响应异常/他方进程刷新中不误标（审查 P1-4 + H-1）。
                // M16 同口径分流：仅 Auth/NoRefreshToken 归为登录态问题（需重新登录），
                // Network/BadResponse/Busy 属瞬时失败，如实报「稍后自动重试」——
                // 永久性按 RefreshFail 类型定格到事件 permanent 字段，下游不再
                // 对文案做子串归类（否则刷新瞬时失败文案含「需重新登录」会被判永久，
                // 健康账号一次网络抖动即当日停摆）。
                // NoRefreshToken 亦属凭证永久失效（401 后无 refreshToken 可刷，永不自愈），
                // 一并标记避免后续轮次反复白打 401。
                let auth_dead = refresh_fail_permanent(fail_reason.as_ref());
                if auth_dead {
                    // 五轮审查修复（C-L1）：主干改跨链常量——原「签到 refresh 失败: …」
                    // 与 ensure_fresh 主干分裂，跨链去重恒 miss，同一死号每轮双写池
                    // +双落日志；链路归因移入「；上游:」detail 段，不影响主干去重。
                    // issue #118：透传上游 error/error_description，便于区分会话失效与账号封禁
                    let mut reason = wb_common::RELOGIN_REASON_AUTH.to_string();
                    match fail_detail.as_deref() {
                        Some(d) => reason.push_str(&format!(
                            "；上游: {d}（{}，签到链）",
                            wb_common::refresh_fail_hint(d)
                        )),
                        None => reason.push_str("；上游: 签到链"),
                    }
                    wb_common::mark_needs_relogin(state, &aid, &reason);
                }
                kind = "fail".into();
                message = if auth_dead {
                    // 永久失效（permanent=true → 调度器闭合当日，符合事实）；
                    // issue #118：透传上游错误详情（NoRefreshToken 无上游详情可透传）
                    match fail_detail.as_deref() {
                        Some(d) => format!(
                            "登录态失效且刷新失败，需重新登录；上游: {d}（{}）",
                            wb_common::refresh_fail_hint(d)
                        ),
                        None => "登录态失效且刷新失败，需重新登录".into(),
                    }
                } else {
                    // 瞬时态（permanent=false → 不进当日闭合，进入重试队列）
                    match fail_detail.as_deref() {
                        Some(d) => format!(
                            "刷新暂时失败（网络/响应异常或他方进程刷新中），稍后自动重试；上游: {d}（{}）",
                            wb_common::refresh_fail_hint(d)
                        ),
                        None => "刷新暂时失败（网络/响应异常或他方进程刷新中），稍后自动重试".into(),
                    }
                };
                permanent_mark = Some(auth_dead);
                reward = None;
                delayed = false;
                do_streak = None;
            }
        }
    }
    // 获得积分兜底（F-17）：接口未返回奖励数额时用签到前后余额差值；
    // 仅差值>0 才采信（防并发扣减/查询时点差造成负值误报）。
    // 两级数据源都尝试：①billing meter（通用积分）②WB credits（WorkBuddy 积分）
    let mut balance_shrunk = false; // 差值兜底期间检测到余额下降（并发扣减），用于诊断区分「无奖励」与「未能核实」
    // delayed（credit_delayed 次日到账）时跳过当场差值兜底：余额未变差值恒 0，
    // 白打两次余额查询（issue #180）
    if kind == "success" && reward.is_none() && !delayed {
        if let Some(pre) = pre_balance {
            if let Some(post) = fetch_balance(agent, &headers, base) {
                if post > pre {
                    reward = Some(((post - pre) * 100.0).round() / 100.0);
                } else if post < pre {
                    balance_shrunk = true;
                }
            }
        }
        if reward.is_none() {
            if let Some(pre) = pre_wb_credits {
                if let Some(post) = fetch_wb_credits_balance(state, &aid) {
                    if post > pre {
                        reward = Some(((post - pre) * 100.0).round() / 100.0);
                    } else if post < pre {
                        balance_shrunk = true;
                    }
                }
            }
        }
    }
    let status_txt = match kind.as_str() {
        "success" => "success",
        "already" => "already",
        _ => "fail",
    };
    // 「已签」回填：签到奖励当日只发一次，今日早前成功记录若已捕获奖励则同步展示
    //（用户语义：无论成功还是已签，获取积分列都应显示当日所得）
    //（审查 P1-3：结果表为纯 append，同日同账号可能多条——取当日 success 记录中的
    // 最大 reward，防早前无奖励记录遮蔽后来的有效记录）
    if status_txt == "already" && reward.is_none() {
        let results: Value = crate::store::docs::wb_checkin_results_load(&crate::store::db(&state.data_dir));
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        reward = results
            .get("results")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .filter(|r| {
                        r.get("date").and_then(Value::as_str) == Some(today.as_str())
                            && r.get("user_id").and_then(Value::as_str) == Some(aid.as_str())
                            && r.get("status").and_then(Value::as_str) == Some("success")
                    })
                    .filter_map(|r| r.get("reward").and_then(Value::as_f64))
                    .fold(None::<f64>, |acc, v| Some(match acc {
                        Some(a) if a >= v => a,
                        _ => v,
                    }))
            });
    }
    // T+1 待入账回填（issue #180）：此前 credit_delayed 的记录积分次日才到账，
    // 当场差值恒 0——今日账号健康（success/already）时用当前余额与记录中签到前
    // 余额的差值回填并落库。已知权衡：差值窗口内其他入账（盲盒/任务等）会混入，
    // 与「仅差值>0 采信」既有口径一致；回填只写历史记录，不改今日获取积分展示
    let mut backfilled_msg = String::new();
    if matches!(status_txt, "success" | "already") {
        if let Some(diff) = try_backfill_pending(state, &aid, agent, &headers, base) {
            backfilled_msg = format!("；昨日待入账积分已到账 +{diff}");
        }
    }
    // 签到连签（issue #180）：success/already 以签到响应内 streak_days（post-checkin，
    // 当日首签时预检值少 1）优先，预检值为回退；fail 时仅预检值可用
    let checkin_streak = if matches!(kind.as_str(), "success" | "already") {
        do_streak.or(status_streak)
    } else {
        status_streak
    };
    // 诊断（脱敏红线：只输出键路径不含值）：成功但三层提取（精确键/深挖/双差值）
    // 均未命中时记录响应键路径，便于按真实结构校准奖励键；
    // delayed 属「待入账」非「未识别」，不打诊断日志
    if kind == "success" && reward.is_none() && !delayed {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "wb 签到成功但奖励数额未识别（接口回显/递归深挖/双余额差值均未命中）: {aid}，响应键路径: {}{}",
                dbg_keys.as_deref().unwrap_or("（响应非 JSON）"),
                if balance_shrunk { "；差值兜底期间余额下降（并发扣减可能抵消奖励差值）" } else { "" },
            ),
        );
    }
    let mut ev = json!({ "user_id": aid, "name": base_ev["name"], "status": status_txt, "message": message });
    if status_txt == "fail" {
        // 失败事件显式 permanent 字段：刷新路径在产出点按 RefreshFail 类型定格；
        // 非刷新类失败（签到接口业务失败）默认可重试 false——下游不再按文案反推
        ev["permanent"] = json!(permanent_mark.unwrap_or(false));
    }
    if let Some(r) = reward {
        ev["reward"] = json!(r);
    }
    if let Some(s) = checkin_streak {
        ev["checkin_streak"] = json!(s);
    }
    if delayed && reward.is_none() {
        // 待入账态（issue #180）：附带签到前余额供 T+1 差值回填；事件契约新增
        // reward_pending / pre_balance / pre_wb_credits（前端消费 reward_pending）
        ev["reward_pending"] = json!(true);
        if let Some(p) = pre_balance {
            ev["pre_balance"] = json!(p);
        }
        if let Some(p) = pre_wb_credits {
            ev["pre_wb_credits"] = json!(p);
        }
    }
    if kind == "success" && note == "refreshed" {
        ev["message"] = json!(format!("{}（凭证已续期）", ev["message"].as_str().unwrap_or("")));
    }
    if !backfilled_msg.is_empty() {
        ev["message"] = json!(format!("{}{}", ev["message"].as_str().unwrap_or(""), backfilled_msg));
    }
    ev
}

/// 签到整轮：逐账号串行处理，事件经 emit 回调逐条输出（NDJSON 管线复用）。
/// 返回 done 事件（ok/already/failed 计数），供启动补签/托盘静默路径直接消费。
pub fn run_checkin_round(state: &AppState, opts: &CheckinOpts, emit: &mut dyn FnMut(&Value)) -> Value {
    let agent = http_agent(30);
    let pool: Value = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
    let mut accounts: Vec<Value> = pool
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !opts.uids.is_empty() {
        accounts.retain(|a| opts.uids.iter().any(|u| s_of(a.get("id")) == *u));
    }
    emit(&json!({"type": "start", "total": accounts.len()}));

    // 多账号签到间隔（任务配置页可改，默认 3s，0=关闭）：防上游频控，账号间串行等待；
    // 实际等待叠加 0.5–1.5× 抖动（P4 防风控，打散固定节奏）
    let gap_secs = crate::models::effective_checkin_gap(state.settings().wb_checkin_gap_secs);
    let mut events: Vec<Value> = Vec::new();
    for (i, acct) in accounts.iter().enumerate() {
        if i > 0 && gap_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(jittered_gap_secs(gap_secs)));
        }
        // P4 防风控：账号配置了独立代理则单独构建 agent（出口隔离），否则共用直连 agent
        let proxy_url = acct.get("proxy_url").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let acct_agent = proxy_url.map(|p| http_agent_with_proxy(30, Some(p)));
        let agent = acct_agent.as_ref().unwrap_or(&agent);
        // 单账号失败不中断整轮（python try/except 语义；Rust 直调无异常路径）
        let mut ev = process_account(state, agent, acct, opts);
        ev["index"] = json!(i + 1);
        emit(&ev);
        events.push(ev);
    }

    let ok = events.iter().filter(|e| e["status"] == "success").count();
    let already = events.iter().filter(|e| e["status"] == "already").count();
    let failed = events.len() - ok - already;
    let done = json!({"type": "done", "ok": ok, "already": already, "failed": failed});
    emit(&done);
    append_results(state, &events);
    done
}

// ── 成长中心自动化（T2.5/F-17）────────────────────────────────────────────

/// 401 刷新一次重试封装（对齐 python with_retry）：f 以 headers 为参，
/// 返回 (kind, msg)；kind=auth 时刷新凭证后重试一次。
/// 第三元为失败事件的永久性标记（M16 回提配套）：凭证级失效 true、
/// 瞬时刷新失败/普通业务失败 false——成长事件直接落 permanent 字段，
/// 下游不再按文案子串反推。
fn with_retry<F>(state: &AppState, agent: &ureq::Agent, acct_id: &str, creds: &Creds, f: F) -> (String, String, bool)
where
    F: Fn(&[(String, String)]) -> (String, String),
{
    let headers = wb_common::build_auth_headers(creds, false);
    let (kind, msg) = f(&headers);
    if kind == "auth" {
        // H-1：加锁刷新 + 二次检查 + 内部落库（原 refresh_token_once_ex + 手工 save）
        let (new, fail_reason, fail_detail) = wb_common::refresh_token_once_locked(state, agent, acct_id, creds);
        if let Some(new) = new {
            sync_pool_expiry(state, acct_id, &new);
            // 审查修复（2026-12-24 B）：成长链刷新成功同样清除近期 401 探活标记
            //（键空间 = wb_accounts.id；重试语义不变——若新凭证重试仍 401，
            // 下方按需 mark_needs_relogin，不受标记清除影响）
            wb_common::clear_wb_401(acct_id);
            let h2 = wb_common::build_auth_headers(&new, false);
            let (kind2, msg2) = f(&h2);
            // 二次失败处理（审查 P1-4）：刷新成功但新凭证仍 401 → 凭证实际已失效，
            // 归一为 fail 并回写 needs_relogin（避免 auth 泄漏到上层结果）
            if kind2 == "auth" {
                wb_common::mark_needs_relogin(state, acct_id, "刷新后仍 401");
                return (
                    "fail".into(),
                    "登录态失效（刷新后仍 401），需重新登录".into(),
                    true,
                );
            }
            return (kind2, msg2, false);
        }
        // 审查修复（M16）：按 RefreshFail 枚举区分文案——仅 Auth/NoRefreshToken 归为
        // 登录态问题（前者标 needs_relogin，后者无 rt 永不自愈同样标）；Network/
        // BadResponse/Busy 属瞬时失败（下次调度自然重试），如实报瞬时失败，
        // 不再渲染成「登录态失效」误导用户去重登
        let auth_dead = refresh_fail_permanent(fail_reason.as_ref());
        if auth_dead {
            // issue #118：透传上游错误细节，便于区分会话失效与账号封禁
            let mut reason = format!("refresh 失败: {msg}");
            if let Some(d) = fail_detail.as_deref() {
                reason.push_str(&format!("；上游: {d}（{}）", wb_common::refresh_fail_hint(d)));
            }
            wb_common::mark_needs_relogin(state, acct_id, &reason);
            // main 侧 M16：auth_dead 内构造登录态失效文案并直接 return（覆盖 HEAD 侧
            // M6 意图——NoRefreshToken 已含于 auth_dead 同样标 needs_relogin，且原
            // else if 分支在 auth_dead 判定下不可达；瞬时失败文案以 refresh 真实
            // 失败原因 fail_detail 呈现，替代 HEAD 侧误用首次 401 消息 {msg} 的写法）
            let msg_fail = match fail_detail.as_deref() {
                Some(d) => format!(
                    "登录态失效且刷新失败，需重新登录；上游: {d}（{}）",
                    wb_common::refresh_fail_hint(d)
                ),
                None => "登录态失效且刷新失败，需重新登录".into(),
            };
            return ("fail".into(), msg_fail, true);
        }
        let msg_fail = match fail_detail.as_deref() {
            Some(d) => format!(
                "刷新暂时失败（网络/响应异常或他方进程刷新中），稍后自动重试；上游: {d}（{}）",
                wb_common::refresh_fail_hint(d)
            ),
            None => "刷新暂时失败（网络/响应异常或他方进程刷新中），稍后自动重试".into(),
        };
        return ("fail".into(), msg_fail, false);
    }
    (kind, msg, false)
}

/// 旅行行程三态（issue #210）：到达（领奖+出发）/ 在途（跳过）/ 空闲（直接出发）。
/// 旧行为二值化——`!arrived` 一律按在途跳过：行程结束已领走/首次使用/响应结构
/// 变化（行程字段被 record 等业务容器包裹，dig 只沿信封键下钻会漏）时喵喵永远
/// 不会再被派出，奖励也永远不会被领取。
#[derive(PartialEq, Eq, Debug)]
enum TravelState {
    Arrived,
    InTransit,
    Idle,
}

/// 在途状态串白名单（精确值匹配，防 API 信封顶层 `status:"success"` 误判在途）
const TRAVELING_STATUS: [&str; 6] =
    ["traveling", "travelling", "on_trip", "in_transit", "ongoing", "on_the_way"];

/// 明确「无行程/已结束」状态词（审查修复 2026-11-18）：行程专用键命中这些值时，
/// 覆盖残留 record_id/destination 的在途推断——旧逻辑有 record 即在途，行程结束但
/// arrived 字段名不匹配（响应结构漂移）时会「不出发不领奖」卡死且无自救
const IDLE_STATUS: [&str; 9] = [
    "idle", "none", "no_trip", "not_traveling", "finished", "completed", "done",
    "cancelled", "canceled",
];

/// 旅行字段递归深挖：精确键名命中（travel/status 的行程字段可能被 record/trip
/// 等业务容器包裹——dig 只沿信封键下钻会漏，导致 arrived/record_id 全部 miss）。
/// 与 deep_reward_dig 同模式：限深 8、精确等值匹配（不做 contains，防误命中）。
fn deep_travel_dig<'a>(v: &'a Value, keys: &[&str], depth: usize) -> Option<&'a Value> {
    if depth > 8 {
        return None;
    }
    match v {
        Value::Object(m) => {
            for k in keys {
                if let Some(hit) = m.get(*k) {
                    return Some(hit);
                }
            }
            m.values()
                .filter(|val| val.is_object() || val.is_array())
                .find_map(|val| deep_travel_dig(val, keys, depth + 1))
        }
        Value::Array(a) => a.iter().find_map(|x| deep_travel_dig(x, keys, depth + 1)),
        _ => None,
    }
}

/// 旅行状态判定：arrived 真值 → Arrived；有行程标识（record_id / 目的地 /
/// 在途状态串）→ InTransit；其余（空响应/无任何行程字段）→ Idle 按空闲出发。
/// 误判在途的代价 = 喵喵永不出发（issue #210 主症状），故无标识时宁可出发——
/// 服务端对「无行程时出发」只会拒绝，下次调度自然重试。
fn classify_travel(b: &Value) -> TravelState {
    if py_truthy(deep_travel_dig(b, &["arrived", "is_arrived", "has_arrived"], 0)) {
        return TravelState::Arrived;
    }
    // 行程标识须为「有值」：null 字段（空闲常见形状 {"record_id":null}）不算
    // 在途证据（审查 issue #1，与下方 claim 侧 record_id 的 null 过滤同口径）
    let has_record = deep_travel_dig(b, &["record_id", "recordId"], 0)
        .filter(|v| !v.is_null())
        .is_some();
    let has_dest = deep_travel_dig(b, &["destination"], 0)
        .filter(|v| !v.is_null())
        .is_some();
    // status 证据分级（审查修复 2026-11-18）：行程专用键（trip_status/travel_status）
    // 可信；泛化键 "status" 可能命中无关业务容器（如 task.status="done"），仅在前者
    // miss 时兜底读取（不影响下方 record/dest 推断）
    let travel_status = deep_travel_dig(b, &["trip_status", "travel_status"], 0)
        .map(|v| s_of(Some(v)))
        .filter(|s| !s.is_empty());
    let status_str = travel_status
        .clone()
        .or_else(|| {
            deep_travel_dig(b, &["status"], 0)
                .map(|v| s_of(Some(v)))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    // 明确「无行程/已结束」状态覆盖残留 record_id/destination 误判：行程结束但
    // arrived 字段名不匹配时，残留 record 曾把状态钉死在 InTransit（不出发不领奖
    // 无自救）。否定证据仅信任行程专用键——泛化键误覆盖会把真在途误判 Idle 触发
    // 无效出发；误判 Idle 的代价仅 depart 被服务端拒绝后下轮重试，可自纠，故宁可出发
    let idle_override = travel_status
        .map(|s| IDLE_STATUS.contains(&s.to_ascii_lowercase().as_str()))
        .unwrap_or(false);
    let traveling = !idle_override
        && (has_record || has_dest || TRAVELING_STATUS.contains(&status_str.as_str()));
    if traveling {
        TravelState::InTransit
    } else {
        TravelState::Idle
    }
}

/// JSON 键路径摘要（脱敏：只记键名不含值，与签到 dbg_keys 同红线，供诊断校准）
fn key_paths_of(b: &Value) -> String {
    let mut paths = Vec::new();
    collect_key_paths(b, "", 0, &mut paths);
    if paths.is_empty() {
        "（响应无可记键）".to_string()
    } else {
        paths.join(" | ")
    }
}

/// 查目的地配置并出发（config 失败不阻塞 depart；destinations 数组配置取首个）。
/// 返回 (depart 是否 2xx, 目的地文本, 状态码)。
fn travel_depart(
    agent: &ureq::Agent,
    headers: &[(String, String)],
    urls: &Urls,
) -> (bool, String, u16) {
    let dest = wb_common::get_json(agent, &urls.travel_config, headers)
        .1
        .filter(|b2| b2.is_object())
        .and_then(|b2| fs_utils::dig(&b2, &["destination", "destinations", "name", "target"]).cloned())
        .map(|v| match v {
            Value::Array(a) => a.into_iter().next().unwrap_or(Value::Null),
            other => other,
        });
    let depart_body = match &dest {
        Some(d) if !d.is_null() => json!({ "destination": d }),
        _ => json!({}),
    };
    let (st3, _b3, _r3) = wb_common::post_json_raw(agent, &urls.travel_depart, headers, &depart_body);
    let dest_txt = dest
        .filter(|d| !d.is_null())
        .as_ref()
        .map(|d| format!("（{}）", value_display(d)))
        .unwrap_or_default();
    ((200..=201).contains(&st3), dest_txt, st3)
}

/// Buddy 旅行（issue #210 三态）：status → Arrived 则 claim→depart / InTransit
/// 跳过 / Idle 直接出发（无奖可领）。各步独立容错。
fn growth_travel(
    state: &AppState,
    agent: &ureq::Agent,
    headers: &[(String, String)],
    urls: &Urls,
) -> (String, String) {
    let (status, body, raw) = wb_common::get_json(agent, &urls.travel_status, headers);
    if status == 401 {
        return ("auth".into(), "登录态失效（401）".into());
    }
    if status != 200 || !body.as_ref().is_some_and(|b| b.is_object()) {
        let head: String = raw.chars().take(60).collect();
        let msg = if status != 0 {
            format!("travel/status 不可用（HTTP {status}）")
        } else {
            format!("travel/status 不可达: {head}")
        };
        return ("fail".into(), msg);
    }
    let b = body.as_ref().unwrap();
    // record_id 深挖（claim 入参；可能被业务容器包裹）
    let record_id = deep_travel_dig(b, &["record_id", "recordId"], 0)
        .filter(|v| !v.is_null())
        .cloned();
    match classify_travel(b) {
        TravelState::InTransit => {
            // 在途：报告在途状态即可
            let dest = fs_utils::dig(b, &["destination", "name", "target"]).map(|v| s_of(Some(v)));
            let suffix = dest
                .filter(|d| !d.is_empty())
                .map(|d| format!("（{d}）"))
                .unwrap_or_default();
            return ("skip".into(), format!("旅行在途{suffix}"));
        }
        TravelState::Idle => {
            // 空闲（无行程）：无奖可领，直接出发。旧行为此处误判「旅行在途」致
            // 喵喵永不出发（issue #210）；未识别出任何行程字段时落键路径诊断
            //（脱敏：只记键名），供按真实响应结构校准
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "wb 旅行状态未识别出在途/到达字段（按空闲处理并出发），响应键路径: {}",
                    key_paths_of(b)
                ),
            );
            let (ok, dest_txt, st3) = travel_depart(agent, headers, urls);
            if ok {
                return ("ok".into(), format!("已出发{dest_txt}"));
            }
            return ("fail".into(), format!("出发失败（HTTP {st3}）"));
        }
        TravelState::Arrived => {}
    }
    // 领奖
    let claim_body = match &record_id {
        Some(r) => json!({"record_id": r}),
        None => json!({}),
    };
    let (st1, b1, r1) = wb_common::post_json_raw(agent, &urls.travel_claim, headers, &claim_body);
    if st1 == 401 {
        return ("auth".into(), "登录态失效（401）".into());
    }
    let claim_txt = if (200..=201).contains(&st1) {
        reward_text(b1.as_ref(), &r1)
    } else {
        format!("claim 失败（HTTP {st1}）")
    };
    // 查目的地配置并出发（config 失败不阻塞 depart）
    let (ok, dest_txt, st3) = travel_depart(agent, headers, urls);
    if ok {
        return ("ok".into(), format!("领奖{claim_txt}，已出发{dest_txt}"));
    }
    ("ok".into(), format!("领奖{claim_txt}；depart 失败（HTTP {st3}）"))
}

/// 展示用值文本（数字去尾零、字符串原样）
fn value_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 盲盒：chances(balance>0) → draw 循环（可开关）
fn growth_lottery(agent: &ureq::Agent, headers: &[(String, String)], urls: &Urls) -> (String, String) {
    let (status, body, raw) = wb_common::get_json(agent, &urls.lottery_chances, headers);
    if status == 401 {
        return ("auth".into(), "登录态失效（401）".into());
    }
    if status != 200 || !body.as_ref().is_some_and(|b| b.is_object()) {
        let head: String = raw.chars().take(60).collect();
        let msg = if status != 0 {
            format!("lottery/chances 不可用（HTTP {status}）")
        } else {
            format!("lottery/chances 不可达: {head}")
        };
        return ("fail".into(), msg);
    }
    let b = body.as_ref().unwrap();
    // 对齐 python int(balance)：数字（float 四舍五入）或整数字符串；小数字符串视为无效。
    // 审查 P1-4：不用 as i64 截断——JSON 浮点表示误差（3.0 实存 2.9999…）会少抽一次
    let balance = fs_utils::dig(b, &["balance", "chances", "count", "remain"]).and_then(|v| match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    });
    let Some(balance) = balance.filter(|n| *n > 0) else {
        return ("skip".into(), "无可用次数".into());
    };
    let mut balance = balance;
    let mut draws = 0usize;
    let mut rewards: Vec<String> = vec![];
    while balance > 0 && draws < LOTTERY_MAX_DRAWS {
        let (st, b, _r) = wb_common::post_json_raw(agent, &urls.lottery_draw, headers, &json!({}));
        if st == 401 {
            return ("auth".into(), format!("登录态失效（401，已抽 {draws} 次）"));
        }
        if !(200..=201).contains(&st) {
            break;
        }
        draws += 1;
        if let Some(rw) = b.as_ref().and_then(|bb| fs_utils::dig(bb, &["reward", "credits", "points", "amount"])) {
            if !rw.is_null() {
                rewards.push(value_display(rw));
            }
        }
        balance -= 1;
    }
    if draws == 0 {
        return ("fail".into(), "draw 不可用".into());
    }
    let joined = if rewards.is_empty() {
        "见响应".to_string()
    } else {
        rewards.join("/")
    };
    ("ok".into(), format!("抽取 {draws} 次（奖励 {joined}）"))
}

/// 任务领奖：tasks → 过滤 has_reward && 未领取 → accept {task_code}（可开关）
fn growth_tasks(agent: &ureq::Agent, headers: &[(String, String)], urls: &Urls) -> (String, String) {
    let (status, body, raw) = wb_common::get_json(agent, &urls.tasks, headers);
    if status == 401 {
        return ("auth".into(), "登录态失效（401）".into());
    }
    if status != 200 || !body.as_ref().is_some_and(|b| b.is_object()) {
        let head: String = raw.chars().take(60).collect();
        let msg = if status != 0 {
            format!("tasks 不可用（HTTP {status}）")
        } else {
            format!("tasks 不可达: {head}")
        };
        return ("fail".into(), msg);
    }
    let b = body.as_ref().unwrap();
    let tasks: Vec<&Value> = fs_utils::dig(b, &["tasks", "list", "records", "items", "task_list", "taskList"])
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let mut claimed = 0usize;
    let mut skipped = 0usize;
    for t in tasks {
        let Some(obj) = t.as_object() else { continue };
        if !py_truthy(obj.get("has_reward"))
            && fs_utils::dig(t, &["hasReward"])
                .map(|v| !py_truthy(Some(v)))
                .unwrap_or(true)
        {
            continue;
        }
        // accept_status：顶层缺省时 dig 兜底；空值归一 ""（对齐 python `or ""` + str()）
        let accept_status = obj
            .get("accept_status")
            .filter(|v| !v.is_null())
            .or_else(|| fs_utils::dig(t, &["acceptStatus", "status"]))
            .map(value_display)
            .unwrap_or_default();
        if ["1", "2", "claimed", "accepted", "已领取", "true", "True"].contains(&accept_status.as_str()) {
            skipped += 1;
            continue;
        }
        let code = obj
            .get("task_code")
            .filter(|v| !v.is_null())
            .or_else(|| obj.get("taskCode").filter(|v| !v.is_null()))
            .or_else(|| obj.get("code").filter(|v| !v.is_null()))
            .cloned();
        let accept_body = match &code {
            Some(c) => json!({"task_code": c}),
            None => json!({}),
        };
        let (st, _bb, _r) = wb_common::post_json_raw(agent, &urls.tasks_accept, headers, &accept_body);
        if st == 401 {
            return ("auth".into(), format!("登录态失效（401，已领 {claimed} 项）"));
        }
        if (200..=201).contains(&st) {
            claimed += 1;
        }
    }
    if claimed == 0 {
        return ("skip".into(), format!("无可领奖励（已领 {skipped} 项）"));
    }
    ("ok".into(), format!("领取 {claimed} 项任务奖励"))
}

/// 能量与连签天数（页面附注展示；对象响应归一为标量，防 [object Object]）。
/// issue #180：growth/streak 的 streak 是「活跃连签」（使用事件驱动，成长任务
/// 做完常为 0），另取 checkin-activity-status 的 streak_days 作为「签到连签」
/// 分开展示（该接口为 POST，与签到预检同端点）
fn growth_info(agent: &ureq::Agent, headers: &[(String, String)], urls: &Urls) -> Vec<(&'static str, f64)> {
    let mut info = vec![];
    let (st, b, _r) = wb_common::get_json(agent, &urls.energy, headers);
    if st == 200 {
        if let Some(v) = b
            .filter(|bb| bb.is_object())
            .and_then(|bb| fs_utils::dig(&bb, &["energy", "value", "balance", "num"]).cloned())
            .and_then(|v| scalar_of(&v))
        {
            info.push(("energy", v));
        }
    }
    let (st, b, _r) = wb_common::get_json(agent, &urls.streak, headers);
    if st == 200 {
        if let Some(v) = b
            .filter(|bb| bb.is_object())
            .and_then(|bb| fs_utils::dig(&bb, &["streak", "days", "continuous_days", "count"]).cloned())
            .and_then(|v| scalar_of(&v))
        {
            info.push(("streak", v));
        }
    }
    let (st, b) = wb_common::post_json(agent, &urls.checkin_status, headers, &json!({}));
    if st == 200 {
        if let Some(v) = b.filter(|bb| bb.is_object()).and_then(|bb| streak_days_from(&bb)) {
            info.push(("checkin_streak", v));
        }
    }
    info
}

/// 单账号成长中心链式执行（旅行→盲盒→任务，各步独立容错；401 刷新一次重试）
fn process_account_growth(state: &AppState, agent: &ureq::Agent, acct: &Value, flags: &GrowthOpts) -> Value {
    let aid = s_of(acct.get("id"));
    let name = first_str(&[
        acct.get("nickname").and_then(Value::as_str).map(str::to_string),
        Some(s_of(acct.get("uid")).chars().take(8).collect()),
        Some(aid.clone()),
    ]);
    let base_ev = json!({"type": "growth", "user_id": aid, "name": name});
    let (creds, _refreshed, note) = wb_common::ensure_fresh(state, agent, acct, 24);
    if creds.access_token.is_empty() {
        // vault_down 属暂态不判永久（issue #153 同口径）；确实无凭证重试无解判永久
        let (msg, perm) = if note == "vault_down" {
            (
                "凭证加密存储暂时不可用（vault 故障），稍后自动恢复".to_string(),
                false,
            )
        } else {
            (format!("无可用凭证（{note}）"), true)
        };
        return json!({ "type": "growth", "user_id": aid, "name": base_ev["name"], "status": "fail", "permanent": perm, "message": msg });
    }
    let urls = urls_for(wb_common::region_billing_base(&creds.domain));

    let mut result = Map::new();
    // 审查修复（第三轮 High 回归）：记录最后一步失败文案，供事件补 message 字段
    let mut last_fail_msg = String::new();
    // 最后一步失败的永久性标记（with_retry 按刷新类型定格；普通业务失败 false）
    let mut last_fail_permanent = false;
    if flags.travel {
        let (kind, msg, perm) = with_retry(state, agent, &aid, &creds, |h| growth_travel(state, agent, h, &urls));
        if kind == "fail" {
            last_fail_msg = msg.clone();
            last_fail_permanent = perm;
        }
        result.insert("travel".into(), json!(if kind == "fail" { "fail" } else { msg.as_str() }));
    }
    if flags.lottery {
        let (kind, msg, perm) = with_retry(state, agent, &aid, &creds, |h| growth_lottery(agent, h, &urls));
        if kind == "fail" {
            last_fail_msg = msg.clone();
            last_fail_permanent = perm;
        }
        result.insert("lottery".into(), json!(if kind == "fail" { "fail" } else { msg.as_str() }));
    }
    if flags.tasks {
        let (kind, msg, perm) = with_retry(state, agent, &aid, &creds, |h| growth_tasks(agent, h, &urls));
        if kind == "fail" {
            last_fail_msg = msg.clone();
            last_fail_permanent = perm;
        }
        result.insert("tasks".into(), json!(if kind == "fail" { "fail" } else { msg.as_str() }));
    }
    // 能量/连签（不带刷新重试，纯展示）
    let headers = wb_common::build_auth_headers(&creds, false);
    for (k, v) in growth_info(agent, &headers, &urls) {
        result.insert(k.to_string(), json!(v));
    }

    let enabled = ["travel", "lottery", "tasks"]
        .iter()
        .filter(|k| result.contains_key(**k))
        .count();
    let fails = ["travel", "lottery", "tasks"]
        .iter()
        .filter(|k| result.get(**k).and_then(Value::as_str) == Some("fail"))
        .count();
    let status = if fails > 0 && fails == enabled { "fail" } else { "ok" };
    let mut ev = json!({ "type": "growth", "user_id": aid, "name": base_ev["name"], "status": status });
    for (k, v) in result {
        ev[k.as_str()] = v;
    }
    // 审查修复（第三轮 High 回归）：失败事件补 message——调度器按失败事件判定
    // 永久失败剔除重试，缺 message 时死号被当可重试失败全天 30→120min 退避重试。
    // M16 回提配套：permanent 字段由 with_retry 按刷新类型定格（凭证级失效 true /
    // 瞬时刷新失败与业务失败 false），调度器按显式字段归类，不再反推文案
    if status == "fail" {
        if !last_fail_msg.is_empty() {
            ev["message"] = json!(last_fail_msg);
        }
        ev["permanent"] = json!(last_fail_permanent);
    }
    ev
}

/// 成长中心整轮：NDJSON 输出（wb-checkin-progress 管线复用）
pub fn run_growth_round(state: &AppState, flags: &GrowthOpts, uids: &[String], emit: &mut dyn FnMut(&Value)) {
    let agent = http_agent(30);
    let pool: Value = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
    let mut accounts: Vec<Value> = pool
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !uids.is_empty() {
        accounts.retain(|a| uids.iter().any(|u| s_of(a.get("id")) == *u));
    }
    emit(&json!({"type": "start", "total": accounts.len(), "mode": "growth"}));
    // 多账号成长间隔（与签到共用 wb_checkin_gap_secs，默认 3s，0=关闭）：防上游频控，
    // 同签到一样叠加抖动（P4 防风控）
    let gap_secs = crate::models::effective_checkin_gap(state.settings().wb_checkin_gap_secs);
    for (i, acct) in accounts.iter().enumerate() {
        if i > 0 && gap_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(jittered_gap_secs(gap_secs)));
        }
        // P4：独立代理账号单独构建 agent（与签到轮一致）
        let proxy_url = acct.get("proxy_url").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let acct_agent = proxy_url.map(|p| http_agent_with_proxy(30, Some(p)));
        let agent = acct_agent.as_ref().unwrap_or(&agent);
        // 交叉审查修复（No.5）：跳过已标死号（needs_relogin）——对齐签到轮
        // process_account 的 skip_expired 门控，防死号在后续每个 growth 调度轮
        // 被重复选中刷 401/刷新链；事件保持 fail 口径供调度器计数归档
        if py_truthy(acct.get("needs_relogin")) {
            let aid = s_of(acct.get("id"));
            let name = first_str(&[
                acct.get("nickname").and_then(Value::as_str).map(str::to_string),
                Some(s_of(acct.get("uid")).chars().take(8).collect()),
                Some(aid.clone()),
            ]);
            emit(&json!({
                "type": "growth", "index": i + 1, "user_id": aid, "name": name,
                "status": "fail", "permanent": true, "message": "需重新登录，已跳过",
            }));
            continue;
        }
        let mut ev = process_account_growth(state, agent, acct, flags);
        ev["index"] = json!(i + 1);
        emit(&ev);
    }
    emit(&json!({"type": "done", "mode": "growth"}));
}

// ── token 每周兜底续期（F-09，schtasks / --task-run wb-renew）──────────────

/// 每周兜底：对全部账号执行惰性刷新（lazy_hours 传 0 = 每天无条件刷新全部，F-55）。
/// 返回末行 JSON 摘要（零 token 输出）。
pub fn run_renew_only(state: &AppState, lazy_hours: i64) -> Value {
    let agent = http_agent(30);
    let pool: Value = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
    let accounts: Vec<Value> = pool
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut items: Vec<Value> = vec![];
    for acct in &accounts {
        let aid = s_of(acct.get("id"));
        if aid.is_empty() {
            continue;
        }
        let (creds, refreshed, note) = wb_common::ensure_fresh(state, &agent, acct, lazy_hours);
        if refreshed {
            sync_pool_expiry(state, &aid, &creds);
        }
        // issue #298 P1-2：凭证已过期且无 refreshToken = 永久不可自愈态（ensure_fresh
        // 内无法判断「过期」与本次调用 lazy 语义解耦，由调用方置位）——对齐签到链
        // NoRefreshToken 口径，落 needs_relogin 让看板徽标与网关取号剔除同步生效
        if note == "expired_needs_relogin" {
            wb_common::mark_needs_relogin(
                state,
                &aid,
                "凭证已过期且无 refreshToken（不可自愈），需重新登录",
            );
        }
        let mut item = json!({"user_id": aid, "refreshed": refreshed, "note": note});
        if creds.access_token.is_empty() && note != "vault_down" {
            // vault_down（issue #153 修复 2）不得被覆写为 no_credential——
            // 否则下游按「账号无凭证」处理，掩盖 vault 故障真相
            item["note"] = json!("no_credential");
        }
        items.push(item);
    }
    json!({"mode": "renew", "finished_at": fs_utils::now_ts(), "accounts": items})
}

#[cfg(test)]
mod wb_checkin_tests {
    use super::*;

    // ── M16 回提配套回归：刷新失败按 RefreshFail 类型分流，瞬时失败保留当日重试 ──

    /// 瞬时刷新失败（网络抖动/上游 5xx/超时/响应异常/他方进程刷新中）→ 非永久
    /// 失败，当日保留重试窗口（不得凭文案子串判永久致整轮放弃）
    #[test]
    fn transient_refresh_failures_are_not_permanent() {
        use wb_common::RefreshFail;
        assert!(!refresh_fail_permanent(Some(&RefreshFail::Network)), "网络故障/5xx/超时属瞬时失败，应保留重试");
        assert!(!refresh_fail_permanent(Some(&RefreshFail::BadResponse)), "响应结构异常属瞬时失败，应保留重试");
        assert!(!refresh_fail_permanent(Some(&RefreshFail::Busy)), "他方进程刷新中属瞬时竞争，应保留重试");
        assert!(!refresh_fail_permanent(None), "无类型信息默认可重试");
    }

    /// 刷新接口明确判定凭证失效（4xx/401/403 拒绝）或无刷新令牌（永不自愈）
    /// → 永久失败，重新登录才可解
    #[test]
    fn auth_dead_refresh_failures_are_permanent() {
        use wb_common::RefreshFail;
        assert!(refresh_fail_permanent(Some(&RefreshFail::Auth)), "refresh 接口 4xx 拒绝 = 凭证级失效");
        assert!(refresh_fail_permanent(Some(&RefreshFail::NoRefreshToken)), "无刷新令牌无法自愈，需重新登录");
    }

    /// 失败事件永久性判定：显式 permanent 字段优先（刷新路径在产出点按类型定格），
    /// 缺字段回退 message 子串口径（兼容旧行；既有 permanent 文案用例不回归）
    #[test]
    fn event_permanent_prefers_explicit_field_over_message() {
        // 瞬时刷新失败事件：permanent=false；文案可含上游细节（hint 有「重新登录」
        // 字样但不含子串口径词），显式字段优先 → 判可重试
        let transient = json!({
            "status": "fail", "permanent": false,
            "message": "刷新暂时失败（网络/响应异常或他方进程刷新中），稍后自动重试；上游: invalid_grant（服务端会话已失效（被迫下线，非账号封禁），重新登录即可恢复）",
        });
        assert!(!event_permanent(&transient), "瞬时刷新失败不得凭文案判永久");
        // 刷新接口明确 401/403 拒绝事件：permanent=true → 永久
        let dead = json!({"status": "fail", "permanent": true, "message": "登录态失效且刷新失败，需重新登录"});
        assert!(event_permanent(&dead));
        // 字段与子串冲突时以字段为准（子串仅兜底）
        let conflict = json!({"status": "fail", "permanent": false, "message": "需重新登录，已跳过"});
        assert!(!event_permanent(&conflict), "显式字段优先于文案子串");
        // 旧事件（无 permanent 字段）回退子串口径：凭证级失效 → 永久（既有口径不回归）
        assert!(event_permanent(&json!({"status": "fail", "message": "需重新登录，已跳过"})));
        assert!(event_permanent(&json!({"status": "fail", "message": "无可用凭证（no_credential）"})));
        // 旧事件普通业务失败 → 可重试
        assert!(!event_permanent(&json!({"status": "fail", "message": "网络不可达: head 失败"})));
    }

    // ── issue #210：旅行三态判定 ──

    #[test]
    fn deep_travel_dig_finds_fields_wrapped_in_business_containers() {
        // 行程字段被 record 容器包裹（非信封键）——dig 沿信封键下钻恒 miss，
        // 旧行为据此误判「旅行在途」致喵喵永不出发；深挖按精确键名命中
        let b = json!({"code": 0, "data": {"record": {"record_id": "r1", "arrived": true}}});
        assert_eq!(fs_utils::dig(&b, &["arrived"]), None);
        assert!(py_truthy(deep_travel_dig(&b, &["arrived", "is_arrived"], 0)));
        assert_eq!(
            deep_travel_dig(&b, &["record_id", "recordId"], 0).and_then(Value::as_str),
            Some("r1")
        );
    }

    #[test]
    fn classify_travel_three_states() {
        // 到达：领奖 + 出发
        assert_eq!(
            classify_travel(&json!({"data": {"arrived": true, "record_id": "r"}})),
            TravelState::Arrived
        );
        // 在途：有行程标识（record / 目的地 / 在途状态串）
        assert_eq!(
            classify_travel(&json!({"data": {"record_id": "r", "destination": "上海"}})),
            TravelState::InTransit
        );
        assert_eq!(
            classify_travel(&json!({"data": {"trip_status": "Traveling"}})),
            TravelState::InTransit
        );
        // 空闲：无任何行程字段（旧行为误判「旅行在途」永不出发，issue #210）
        assert_eq!(classify_travel(&json!({"code": 0, "data": null})), TravelState::Idle);
        assert_eq!(classify_travel(&json!({"code": 0, "data": {}})), TravelState::Idle);
        assert_eq!(classify_travel(&json!({"data": {"status": "idle"}})), TravelState::Idle);
        // null 字段不算行程证据（空闲常见形状，审查 issue #1）
        assert_eq!(
            classify_travel(&json!({"data": {"record_id": null, "destination": null}})),
            TravelState::Idle
        );
        assert_eq!(
            classify_travel(&json!({"data": {"record": {"record_id": null}}})),
            TravelState::Idle
        );
        // API 信封顶层 status:"success" 不得误判在途
        assert_eq!(
            classify_travel(&json!({"code": 0, "status": "success", "data": {}})),
            TravelState::Idle
        );
        // 审查修复 2026-11-18：行程结束但 arrived 字段名不匹配 → 专用键明确
        // 「已结束」覆盖残留 record/dest，不再钉死在途（不出发不领奖无自救）
        assert_eq!(
            classify_travel(&json!({"data": {"record_id": "r", "trip_status": "finished"}})),
            TravelState::Idle
        );
        // 泛化键 "status" 的否定词不作否定证据（可能命中无关容器 task.status="done"）：
        // 专用键 miss 时保留 record/dest 推断，真在途不误判 Idle
        assert_eq!(
            classify_travel(&json!({"data": {"record_id": "r", "task": {"status": "done"}}})),
            TravelState::InTransit
        );
    }

    #[test]
    fn key_paths_of_masks_values() {
        // 诊断只记键名不含值（红线：日志不得落业务数据）
        let b = json!({"code": 0, "data": {"record": {"record_id": "secret"}}});
        let paths = key_paths_of(&b);
        assert!(!paths.contains("secret"));
        assert!(paths.contains("code") && paths.contains("record_id"));
    }

    /// 真机端到端（cargo test 真机_wb_growth -- --ignored --nocapture）：
    /// 取本地首个 WB 账号跑一轮成长（真实三开关），验证 issue #210 修复——
    /// travel 三态（Idle 出发 / InTransit 跳过 / Arrived 领奖）/ lottery / tasks。
    /// 有真实远端副作用（领奖/出发/抽奖/领任务），仅人工按需触发；轮次锁与
    /// GUI/CLI 互斥，占用时跳过。只打印 NDJSON 事件与账号元数据（不含 token）。
    #[test]
    #[ignore]
    fn 真机_wb_growth单账号端到端() {
        let state = AppState::new().expect("AppState 初始化失败");
        let pool = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
        let accounts: Vec<Value> = pool
            .get("accounts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(!accounts.is_empty(), "本地无 WB 账号，无法验证");
        let acct = &accounts[0];
        let uid = s_of(acct.get("id"));
        println!(
            "选中账号: {}",
            serde_json::to_string(&json!({
                "id": uid,
                "uid": s_of(acct.get("uid")),
                "nickname": s_of(acct.get("nickname")),
                "domain": s_of(acct.get("domain")),
            }))
            .unwrap()
        );
        let s = crate::commands::workbuddy::load_settings(&state);
        let flags = GrowthOpts {
            travel: s.growth_travel,
            lottery: s.growth_lottery,
            tasks: s.growth_tasks,
        };
        match crate::commands::workbuddy::try_acquire_wb_round("真机测试", &state.data_dir) {
            Ok(_) => {
                run_growth_round(&state, &flags, &[uid], &mut |ev| {
                    println!("{}", serde_json::to_string(ev).unwrap());
                });
            }
            Err(why) => println!("轮次锁占用，跳过: {why}"),
        }
    }

    #[test]
    fn scalar_of_unwraps_common_keys() {
        // {current:..} 等对象返回归一为标量（修复前端 [object Object] 展示）
        assert_eq!(scalar_of(&json!({"current": 5})), Some(5.0));
        assert_eq!(scalar_of(&json!({"streak": {"days": "3"}})), Some(3.0));
        assert_eq!(scalar_of(&json!(7)), Some(7.0));
        assert_eq!(scalar_of(&json!("2.5")), Some(2.5));
        assert_eq!(scalar_of(&json!({"other": 1})), None);
        assert_eq!(scalar_of(&json!({"current": null})), None);
    }

    #[test]
    fn num_or_none_rejects_bools_and_garbage() {
        assert_eq!(num_or_none(Some(&json!(true))), None);
        assert_eq!(num_or_none(Some(&json!(10))), Some(10.0));
        assert_eq!(num_or_none(Some(&json!("12.5"))), Some(12.5));
        assert_eq!(num_or_none(Some(&json!("abc"))), None);
        assert_eq!(num_or_none(Some(&json!({"a": 1}))), None);
    }

    #[test]
    fn py_truthy_matches_python_bool_semantics() {
        assert!(!py_truthy(Some(&json!(0))));
        assert!(py_truthy(Some(&json!(1))));
        assert!(!py_truthy(Some(&json!(""))));
        assert!(py_truthy(Some(&json!("false")))); // python bool("false") == True
        assert!(!py_truthy(Some(&json!(null))));
        assert!(py_truthy(Some(&json!({"a": 1}))));
    }

    #[test]
    fn urls_cover_all_endpoints_and_alt_region() {
        let u = urls_for(wb_common::BILLING_BASE_CN);
        assert!(u.checkin_do.starts_with(wb_common::BILLING_BASE_CN));
        assert!(u.travel_status.contains("/v2/activity/growth/buddy/travel/status"));
        let alt = u.alt();
        assert_eq!(alt.base, wb_common::BILLING_BASE_GLOBAL);
        assert_ne!(alt.checkin_do, u.checkin_do);
    }

    #[test]
    fn reward_text_prefers_interface_values() {
        assert_eq!(reward_text(Some(&json!({"reward": 10})), ""), "+10");
        assert_eq!(reward_text(Some(&json!({"reward": 1.5})), ""), "+1.5");
        assert_eq!(reward_text(Some(&json!({})), "oops"), "oops");
        assert_eq!(reward_text(Some(&json!({})), ""), "ok");
    }

    // ── issue #180：credit 键 / credit_delayed / streak_days / T+1 回填 ──

    #[test]
    fn credit_key_matched_by_precise_dig_not_by_deep_dig_substring() {
        // 精确键表补单数 credit（issue #180 服务端真实奖励键）
        let b = json!({"code": 0, "data": {"credit": 5, "is_streak_day": true}});
        assert_eq!(
            num_or_none(fs_utils::dig(&b, &["reward", "credits", "credit", "points"])),
            Some(5.0)
        );
        // dig 精确等值匹配：单数 credit 不误命中复数/组合余额键
        let b2 = json!({"data": {"credit": null, "credits_packages": [{"balance": 100}]}});
        assert_eq!(num_or_none(fs_utils::dig(&b2, &["reward", "credits", "credit"])), None);
        // deep_reward_dig contains 表刻意不含裸 credit：credits_packages 不误判为奖励
        assert_eq!(deep_reward_dig(&b2, 0), None);
    }

    #[test]
    fn delayed_credit_detected_only_when_reward_missing() {
        assert!(delayed_credit_pending(&json!(
            {"code": 0, "data": {"credit": null, "credit_delayed": true, "is_streak_day": true}}
        )));
        assert!(!delayed_credit_pending(&json!({"code": 0, "data": {"credit": 5}})));
        assert!(!delayed_credit_pending(&json!({"code": 0, "data": {}})));
    }

    #[test]
    fn streak_days_extracted_from_checkin_status_body() {
        let b = json!({"code": 0, "data": {"today_checked_in": true, "streak_days": 5}});
        assert_eq!(streak_days_from(&b), Some(5.0));
        let b2 = json!({"data": {"streakDays": "3"}});
        assert_eq!(streak_days_from(&b2), Some(3.0));
        assert_eq!(streak_days_from(&json!({"data": {}})), None);
        assert_eq!(streak_days_from(&json!({"data": {"streak_days": null}})), None);
    }

    #[test]
    fn backfill_diff_prefers_billing_then_wb_positive_only() {
        // billing 命中优先
        assert_eq!(backfill_diff(Some(10.0), Some(15.0), Some(100.0), Some(103.0)), Some(5.0));
        // billing 恒 0 → WB credits 兜底
        assert_eq!(backfill_diff(Some(10.0), Some(10.0), Some(100.0), Some(103.0)), Some(3.0));
        // 双双无变化/下降：不采信
        assert_eq!(backfill_diff(Some(10.0), Some(10.0), Some(100.0), Some(100.0)), None);
        assert_eq!(backfill_diff(Some(10.0), Some(8.0), None, None), None);
        // 缺前值基准：不回填
        assert_eq!(backfill_diff(None, Some(15.0), None, Some(103.0)), None);
        // 差值四舍五入两位
        assert_eq!(backfill_diff(None, None, Some(0.1), Some(0.14)), Some(0.04));
    }
}
