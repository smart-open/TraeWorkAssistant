//! CodeArts（华为云码道，国内站）积分引擎：余额查询 + 每日历史快照。
//!
//! 取数端点：`GET {SNAP_HOST}/snap-manager/v1/statistics/plugin`
//! （SDK-HMAC-SHA256 签名 + 小写 `agent-type: PromptCenter` 参与签名）。
//! 响应为裸对象（非 {code,data} 信封）：metrics[] 数组里按候选键取
//! usageTotalPackageCredit（总额）/ usageBasicPackageCredit（基础包 500）/
//! usageBonusPackageCredit（赠送包）；已用从 usage*Used* 推导；到期取 end_date。
//!
//! 缓存：kv `codearts_credits_cache`（TTL 600s + stale-on-error，fresh=true 跳过）。
//! 每日历史：codearts_credits_history（pk=date 同日覆盖）+ 回写账号池
//! credits_balance / credits_fetched_at / credits_expire_at。
//!
//! 红线：全程零 AK/SK 输出（仅从 vault 读，message 不含密钥）。

use serde_json::{json, Value};

use crate::fs_utils;
use crate::state::AppState;

use super::codearts_common::{self, TRANSIENT_ERR_TAG};
use super::codearts_sign::{self, STATS_PLUGIN_PATH, SNAP_HOST};
use super::http_agent;

/// 缓存 TTL（秒）
const CACHE_TTL_SECS: i64 = 600;

fn s_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

fn num_of(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    match v {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 从 metrics[] 中按多个候选键取第一个有数值的项（字段名可能随版本变化）。
/// 返回 (数值, 命中的原始 Value) —— 命中原始项便于后续从同项取 used/end_date。
fn metric_of<'a>(metrics: &'a [Value], keys: &[&str]) -> Option<(f64, &'a Value)> {
    for m in metrics {
        for k in keys {
            if let Some(v) = m.get(*k) {
                if let Some(n) = num_of(Some(v)) {
                    return Some((n, m));
                }
            }
        }
    }
    None
}

/// 解析后的积分统计（对齐官方「套餐与用量」页：总额/已用/剩余 + 订购套餐/活动福利拆分 + 即将到期）。
struct ParsedStats {
    total: Option<f64>,
    used: Option<f64>,
    remain: Option<f64>,
    /// 订购套餐（usageBasicPackageCredit）总额
    basic_amount: Option<f64>,
    /// 订购套餐剩余
    basic_remain: Option<f64>,
    /// 活动福利（usageBonusPackageCredit）总额
    bonus_amount: Option<f64>,
    /// 活动福利剩余
    bonus_remain: Option<f64>,
    /// 即将到期额度（package_credit_expiring_amount，官方「xx 积分即将到期」口径）
    expiring: Option<f64>,
    msg: String,
}

/// 解析积分统计响应为余额行数据。
/// 返回 (ParsedStats, 到期 Unix 秒)。
/// 剩余优先直接字段 usageTotalPackageCreditRemain / remain / remaining；
/// 否则 total - used（钳 0）。end_date 取 body 顶层/data 层（宽容候选）。
fn parse_stats(body: &Value) -> (ParsedStats, Option<i64>) {
    // metrics[] 宽容提取：裸数组 / data.metrics / metrics / list / data 为数组。
    // 同时展平 {key,value} 形态的 KV 指标项为宽字段，供 metric_of 统一取值。
    let root = fs_utils::dig(body, &["data"]).unwrap_or(body);
    let raw_metrics: Vec<Value> = if let Some(arr) = body.as_array() {
        arr.clone()
    } else {
        let mut found = Vec::new();
        for key in ["metrics", "list", "items", "records"] {
            if let Some(arr) = root.get(key).and_then(Value::as_array) {
                found = arr.clone();
                break;
            }
        }
        if found.is_empty() {
            root.as_array().cloned().unwrap_or_default()
        } else {
            found
        }
    };
    // 真实响应是 {name, value, package_credit_*} 形态：保留原始项供按 name 取 package_credit_*，
    // 同时追加展平项兼容旧 {key:value} 形态。
    let mut metrics = raw_metrics.clone();
    metrics.extend(flatten_metric_entries(&raw_metrics));
    let (total, used, remain, basic_amount, basic_remain, bonus_amount, bonus_remain, expiring, msg) =
        finish_parse(&metrics, &raw_metrics);

    // end_date：优先 body 顶层 / data 层，其次任一 metric 内
    let end_date = ["end_date", "endDate", "expireAt", "expire_at"]
        .iter()
        .find_map(|k| fs_utils::dig(body, &[*k]).and_then(parse_end_date))
        .or_else(|| {
            ["end_date", "endDate", "expireAt", "expire_at"]
                .iter()
                .find_map(|k| fs_utils::dig(root, &[*k]).and_then(parse_end_date))
        })
        .or_else(|| {
            metrics.iter().find_map(|m| {
                ["end_date", "endDate", "expireAt", "expire_at"]
                    .iter()
                    .find_map(|k| m.get(*k).and_then(parse_end_date))
            })
        });
    let stats = ParsedStats {
        total,
        used,
        remain,
        basic_amount,
        basic_remain,
        bonus_amount,
        bonus_remain,
        expiring,
        msg,
    };
    (stats, end_date)
}

/// {key:"usageTotalPackageCredit", value:500} → {usageTotalPackageCredit:500}：
/// 把 KV 形态的指标项展平为宽字段形态，供 metric_of 统一取值。
fn flatten_metric_entries(arr: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for item in arr {
        let k = s_of(fs_utils::dig(item, &["key", "name", "metric", "metricKey"]));
        if k.is_empty() {
            continue;
        }
        let v = fs_utils::dig(item, &["value", "amount", "total", "num"])
            .cloned()
            .unwrap_or(Value::Null);
        let mut flat = json!({ k: v });
        if let Some(ed) = fs_utils::dig(item, &["end_date", "endDate"]) {
            flat["end_date"] = ed.clone();
        }
        out.push(flat);
    }
    out
}

#[allow(clippy::type_complexity)]
fn finish_parse(
    metrics: &[Value],
    raw_metrics: &[Value],
) -> (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    String,
) {
    // 真实响应形态（2026-11 实测）：metric 项形如
    // {"name":"usageTotalPackageCredit","value":67,"package_credit_amount":13600,
    //  "package_credit_used":9137.06,"package_credit_remain":4462.94}
    // `value` 只是类型/状态标记，真正的额度在 package_credit_*。
    // 因此按 name 找到原始项，优先取 package_credit_*；缺失才回退展平项的 value。
    let named_item = |names: &[&str]| -> Option<&Value> {
        raw_metrics.iter().find(|m| {
            m.get("name").and_then(Value::as_str).is_some_and(|n| names.contains(&n))
        })
    };
    let total_item = named_item(&["usageTotalPackageCredit", "totalCredit", "total_credit", "total"]);
    let pkg_amount = total_item.and_then(|m| num_of(m.get("package_credit_amount")));
    let pkg_used = total_item.and_then(|m| num_of(m.get("package_credit_used")));
    let pkg_remain = total_item.and_then(|m| num_of(m.get("package_credit_remain")));
    // 即将到期额度（官方「xx 积分即将到期」口径，2026-11-18 抓包实测存在）
    let expiring = total_item.and_then(|m| {
        num_of(m.get("package_credit_expiring_amount"))
            .or_else(|| num_of(m.get("package_credit_expiring")))
    });
    let total = metric_of(
        metrics,
        &["usageTotalPackageCredit", "totalCredit", "total_credit", "total"],
    );
    let basic_item = named_item(&["usageBasicPackageCredit", "basicCredit", "basic_credit"]);
    let bonus_item = named_item(&["usageBonusPackageCredit", "bonusCredit", "bonus_credit"]);
    // 订购套餐 / 活动福利拆分（对齐官方「套餐与用量」页两项；原始项缺 package_credit_* 时回退 value）
    // 注意：必须从原始项（含 name 字段）取，展平项的 value 是类型标记而非额度
    let pkg_item = |item: Option<&Value>| -> (Option<f64>, Option<f64>) {
        match item {
            Some(m) => (
                num_of(m.get("package_credit_amount")).or_else(|| num_of(m.get("value"))),
                num_of(m.get("package_credit_remain")),
            ),
            None => (None, None),
        }
    };
    let (basic_amount, basic_remain) = pkg_item(basic_item);
    let (bonus_amount, bonus_remain) = pkg_item(bonus_item);
    // 总额：package_credit_amount 优先；否则旧的 value / basic+bonus 兜底
    let total_value = pkg_amount
        .or_else(|| total.as_ref().map(|(n, _)| *n))
        .or_else(|| {
            match (basic_item.and_then(|m| num_of(m.get("value"))), bonus_item.and_then(|m| num_of(m.get("value")))) {
                (Some(b), Some(o)) => Some(b + o),
                (Some(b), None) | (None, Some(b)) => Some(b),
                _ => None,
            }
        });
    // 已用：package_credit_used 优先，再回退旧候选
    let used = pkg_used
        .or_else(|| total.as_ref().and_then(|(_, m)| {
            num_of(fs_utils::dig(m, &["usageTotalPackageCreditUsed", "used", "usedCredit", "used_credit"]))
        }))
        .or_else(|| metric_of(metrics, &["usageTotalPackageCreditUsed", "usedCredit", "used_credit"]).map(|(n, _)| n));
    // 剩余：package_credit_remain 优先；否则直接字段；否则 total - used
    let remain_direct = pkg_remain.or_else(|| metric_of(
        metrics,
        &[
            "usageTotalPackageCreditRemain",
            "usageTotalPackageCreditRemaining",
            "remainCredit",
            "remainingCredit",
            "remaining_credit",
            "remain",
            "remaining",
        ],
    )
    .map(|(n, _)| n));
    let remain = remain_direct
        .or_else(|| match (total_value, used) {
            (Some(t), Some(u)) => Some((t - u).max(0.0)),
            (Some(t), None) => Some(t.max(0.0)),
            _ => None,
        });
    let msg = if total_value.is_none() && remain.is_none() {
        "积分统计结构未识别（接口可能已变更）".to_string()
    } else {
        String::new()
    };
    (total_value, used, remain, basic_amount, basic_remain, bonus_amount, bonus_remain, expiring, msg)
}

fn parse_end_date(v: &Value) -> Option<i64> {
    if let Some(n) = num_of(Some(v)) {
        let n = n as i64;
        if n > 0 {
            // 毫秒阈值：1e12 约为 2001-09-09，小于它的正整数按秒
            return Some(if n > 100_000_000_000 { n / 1000 } else { n });
        }
        return None;
    }
    let s = s_of(Some(v));
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&s) {
        return Some(d.timestamp());
    }
    // 裸日期（官方统计周期 end_date="2026-12-24"）：周期末按 UTC+8 当日 23:59:59——
    // 华为云统计边界实测为 UTC+8 零点翻页（diag ops endTime=2026-12-31T15:59:59Z
    // 即 UTC+8 23:59:59，本函数按同口径落地；「零点」指统计翻页边界时刻），
    // 此前该形态解析失败被丢 null，订购套餐只能用 now+30d 滚动估算（永远剩 30 天）。
    // 跨周期切换窗口（周期末过后、上游未翻页前）上游仍返回旧 end_date——过期值由
    // 调用方钳制不下发（fetch_account 过滤 / estimate_expires basic 分支双保险），
    // 前端日历与运行池调度均不接收过去时间戳
    chrono::NaiveDate::parse_from_str(&s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(23, 59, 59))
        .and_then(|ndt| {
            use chrono::TimeZone;
            let cn = chrono::FixedOffset::east_opt(8 * 3600)?;
            cn.from_local_datetime(&ndt).earliest().map(|dt| dt.timestamp())
        })
}

/// 套餐估算到期（上游无逐包到期时间）：bonus 锚定签到领取 +24h，basic 锚定官方统计周期末。
/// bonus 锚定级联：① 真实领取时刻——status=success（可能无 reward 键，领取成功但
/// benefitAmount 解析失败不落 reward）或 reward>0（fail 行部分领取成功同样已实际发放）；
/// ② 当日已领观测——status=already（官网手动签到只产生 already 行）；③ 回退 basic。
/// 每级取最新 time_ms 且要求 +24h 在未来（过去锚点视同无观测，防历史 success 行劫持
/// → 下发过期时间戳/虚远兜底）；①②分级避免同日并存时重复轮询的 already 压过真实
/// 领取时刻。basic：官方统计周期末（stats_end，裸日期 end_date 解析，实测一个月周期）
/// 过期/缺失回退 now+30d。
/// rows 为签到结果全表（调用方加载一次复用，函数内按 user_id 过滤），返回
/// (bonus_expire_est, basic_expire_est)，Unix 秒。
fn estimate_expires(
    rows: &[Value],
    uid: &str,
    now_sec: i64,
    stats_end: Option<i64>,
) -> (Option<i64>, Option<i64>) {
    let basic = match stats_end {
        Some(t) if t > now_sec => Some(t),
        _ => Some(now_sec + 30 * 86400),
    };
    let latest_fresh = |pred: &dyn Fn(&Value) -> bool| -> Option<i64> {
        rows.iter()
            .filter(|r| r.get("user_id").and_then(Value::as_str) == Some(uid))
            .filter(|r| pred(r))
            .filter_map(|r| r.get("time_ms").and_then(Value::as_i64))
            .max()
            .filter(|&ms| ms > 0 && ms / 1000 + 86400 > now_sec)
    };
    let last_claim_ms = latest_fresh(&|r: &Value| {
        matches!(r.get("status").and_then(Value::as_str), Some("success"))
            || r.get("reward").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
    })
    .or_else(|| {
        latest_fresh(&|r: &Value| r.get("status").and_then(Value::as_str) == Some("already"))
    });
    let bonus = match last_claim_ms {
        Some(ms) => Some(ms / 1000 + 86400),
        None => basic,
    };
    (bonus, basic)
}

/// 单账号积分查询：返回行 Value（含 user_id/name/ok/total/message）。
/// checkin_rows 为签到结果全表（调用方加载一次，供套餐估算到期锚定，见 estimate_expires）。
fn fetch_account(
    agent: &ureq::Agent,
    acct: &Value,
    creds: &codearts_common::CodeartsCreds,
    checkin_rows: &[Value],
) -> Value {
    let uid = s_of(acct.get("id"));
    let name = {
        let n = s_of(fs_utils::dig(acct, &["name", "nickname"]));
        if n.is_empty() { uid.clone() } else { n }
    };
    let mut row = json!({
        "user_id": uid,
        "name": name,
        "ok": false,
        "total": Value::Null,
        "message": "",
    });
    if !creds.is_valid() {
        // 文案按凭证来源区分：OAuth 账号没有 AK/SK 概念（此行消息通常被
        // cred_err 覆盖，仅作无 cred_err 时兜底文案）
        let src = s_of(acct.get("credential_source"));
        row["message"] = json!(if src == "oauth" {
            "华为云凭据缺失或已过期（请在账号管理中重新登录）"
        } else {
            "未配置有效的 AK/SK（请在账号管理中重新录入）"
        });
        row["source"] = json!("none");
        return row;
    }
    let identity = crate::tasks::codearts_sign::identity_from_creds(&creds, &uid);
    let url = format!("https://{SNAP_HOST}{STATS_PLUGIN_PATH}");
    let extra: [(&str, &str); 1] = [("agent-type", "PromptCenter")];
    let signed = match codearts_sign::sign(&identity, "GET", &url, b"", &extra) {
        Ok(s) => s,
        Err(_) => {
            row["message"] = json!("请求签名失败（请检查 AK/SK）");
            return row;
        }
    };
    let mut req = agent.get(&url);
    req = req
        .set("Authorization", &signed.authorization)
        .set("x-sdk-date", &signed.x_sdk_date)
        .set("content-type", &signed.content_type);
    if let Some(st) = &signed.x_security_token {
        req = req.set("x-security-token", st.as_str());
    }
    if let Some(sha) = &signed.x_sdk_content_sha256 {
        req = req.set("x-sdk-content-sha256", sha.as_str());
    }
    for (k, v) in &signed.extra {
        req = req.set(k.as_str(), v.as_str());
    }
    let (status, body) = match req.call() {
        Ok(resp) => {
            let code = resp.status();
            let raw = resp.into_string().unwrap_or_default();
            (code, serde_json::from_str::<Value>(&raw).ok())
        }
        Err(ureq::Error::Status(code, resp)) => {
            let raw = resp.into_string().unwrap_or_default();
            (code, serde_json::from_str::<Value>(&raw).ok())
        }
        Err(_) => (0, None),
    };
    if status == 401 || status == 403 {
        row["http_status"] = json!(status);
        row["message"] = json!("AK/SK 鉴权失败（HTTP 401/403，请检查密钥）");
        return row;
    }
    if status == 0 {
        row["message"] = json!(format!("{TRANSIENT_ERR_TAG} 网络不可达（积分统计）"));
        return row;
    }
    if status != 200 {
        row["http_status"] = json!(status);
        row["message"] = json!(format!("积分统计不可用（HTTP {status}）"));
        return row;
    }
    let Some(b) = body else {
        row["message"] = json!("积分统计响应非 JSON");
        return row;
    };
    let (stats, end_date) = parse_stats(&b);
    if stats.total.is_none() && stats.remain.is_none() {
        row["message"] = json!(stats.msg);
        return row;
    }
    row["ok"] = json!(true);
    row["total"] = json!(stats.remain.or(stats.total));
    row["total_credit"] = json!(stats.total);
    row["used"] = json!(stats.used);
    // 套餐拆分（对齐官方「套餐与用量」页：订购套餐 / 活动福利 / 即将到期）
    row["basic_amount"] = json!(stats.basic_amount);
    row["basic_remain"] = json!(stats.basic_remain);
    row["bonus_amount"] = json!(stats.bonus_amount);
    row["bonus_remain"] = json!(stats.bonus_remain);
    row["expiring"] = json!(stats.expiring);
    row["earned"] = json!(num_of(b.get("earned")));
    row["consumed"] = json!(num_of(b.get("consumed")));
    // credits_expire_at 双值下发（审查 M-1 修复）：credits_expire_at 经钳制
    //（过期值或距到期 < 25h 的短命值 → null，池/调度面/日历均不接收会在拨新
    // 间隙自然过期的值）；credits_expire_at_raw 保留原始 end_date 供账号管理页
    // 展示官方统计周期末（钳制窗口内不空白——raw 值虽已过期，展示「官方周期末
    // 已过」与余额 >0 并存是如实状态，好于整列空值）。消费面：collect_running_
    // pool_snapshot 与池回写取钳制值；展示面（commands/codearts）可自行取舍
    row["credits_expire_at"] = json!(clamp_pool_expire(end_date, chrono::Utc::now().timestamp()));
    row["credits_expire_at_raw"] = json!(end_date);
    // 套餐估算到期：bonus 锚定签到领取 +24h（见 estimate_expires 级联）；basic 锚定
    // 官方统计周期末（end_date，实测一个月周期；缺失/已过期回退 now+30d）
    let (bonus_est, basic_est) =
        estimate_expires(checkin_rows, &uid, chrono::Utc::now().timestamp(), end_date);
    row["bonus_expire_est"] = json!(bonus_est);
    row["basic_expire_est"] = json!(basic_est);
    row["expire_estimated"] = json!(true);
    row["message"] = json!("ok");
    row
}

/// 缓存是否有效（TTL 内、非空 accounts）。
fn cache_valid(cache: &Value, now_ms: i64) -> bool {
    let fetched = cache.get("fetched_at_ms").and_then(Value::as_i64);
    cache.get("accounts").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
        && fetched.is_some_and(|t| now_ms - t < CACHE_TTL_SECS * 1000)
}

/// 单用户过滤缓存（accounts[].user_id = 池 id）。
fn filter_cache_by_user(mut cache: Value, user_id: &str) -> Value {
    if let Some(arr) = cache.get_mut("accounts").and_then(Value::as_array_mut) {
        arr.retain(|a| a.get("user_id").and_then(Value::as_str) == Some(user_id));
    }
    if let Some(total) = cache
        .get("accounts")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|r| r.get("total").and_then(Value::as_f64)).sum::<f64>())
    {
        cache["total_balance"] = json!(total);
    }
    cache
}

/// 积分查询主入口（commands 与调度共用）。
/// user_id=None 查全部；fresh=true 跳过缓存。全失败回退历史缓存并标 stale。
pub fn fetch_credits(
    state: &AppState,
    user_id: Option<&str>,
    fresh: bool,
) -> Result<Value, String> {
    let db = crate::store::db(&state.data_dir);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cache: Value = db.kv_get("codearts_credits_cache");
    if !fresh && cache_valid(&cache, now_ms) {
        let mut out = match user_id {
            Some(uid) => filter_cache_by_user(cache.clone(), uid),
            None => cache.clone(),
        };
        if out.get("accounts").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            out["ok"] = json!(true);
            out["cached"] = json!(true);
            out["stale"] = json!(false);
            out["stale_reason"] = json!("");
            out["message"] = json!("");
            return Ok(out);
        }
    }

    // 跨进程互斥（CLI 快照进程与 GUI UI 拉积分同刻触发时幂等）
    let (_cross, lock_fail) =
        codearts_common::CrossProcLock::try_acquire(&state.data_dir, "credits", 0);
    if _cross.is_none() {
        fs_utils::app_log(
            &state.data_dir,
            &format!("[codearts-credits] 跨进程锁未获取（{lock_fail}），本轮回退缓存"),
        );
        let fallback = match user_id {
            Some(uid) => filter_cache_by_user(cache, uid),
            None => cache,
        };
        if fallback.get("accounts").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            let mut out = fallback;
            out["ok"] = json!(false);
            out["cached"] = json!(true);
            out["stale"] = json!(true);
            out["stale_reason"] = json!("另一进程正在同步积分，展示历史缓存");
            out["message"] = json!("");
            return Ok(out);
        }
        return Ok(json!({
            "ok": false, "cached": false, "stale": false, "stale_reason": "",
            "accounts": [], "total_balance": 0.0,
            "message": "另一进程正在同步积分，请稍后重试",
            // 显式标记锁失败且无缓存可用：调度快照任务据此判暂态返 Err 保留
            // 当日重试链（否则空 accounts 会被固化成「当日已完成」静默丢快照）
            "lock_busy": true,
        }));
    }

    let agent = http_agent(30);
    let pool = crate::store::docs::codearts_pool_load(&db);
    let mut accounts: Vec<Value> = pool
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(uid) = user_id {
        accounts.retain(|a| a.get("id").and_then(Value::as_str) == Some(uid));
    }
    if accounts.is_empty() {
        return Ok(json!({
            "ok": false, "cached": false, "stale": false, "stale_reason": "",
            "accounts": [], "total_balance": 0.0, "message": "账号池为空",
        }));
    }
    // 签到结果全表只加载一次（逐账号估算到期锚定复用，避免逐账号整表重扫）
    let checkin_rows = crate::store::docs::codearts_checkin_results_load(&db);
    let rows: Vec<Value> = accounts
        .iter()
        .map(|a| {
            let aid = a.get("id").and_then(Value::as_str).unwrap_or("");
            // 凭证读取失败不再吞成 default（避免 OAuth 账号误报「未配置 AK/SK」）：
            // 真实原因透传到行 message；无凭据仍 fail-secure 不发请求。
            let (creds, cred_err) = match codearts_common::ensure_fresh_creds(&state.data_dir, aid) {
                Ok(c) => (c, String::new()),
                Err(e) => (codearts_common::CodeartsCreds::default(), e),
            };
            let mut row = fetch_account(&agent, a, &creds, &checkin_rows);
            if cred_err.is_empty() {
                return row;
            }
            // 覆盖 fetch_account 对无效凭据的笼统文案，保留真实原因与分类标记
            if !creds.is_valid() {
                row["message"] = json!(cred_err);
                row["source"] = json!(if codearts_common::is_needs_relogin_err(&cred_err) {
                    "oauth"
                } else {
                    "none"
                });
                // 命中永久失效即时回写池徽标（此前只写 message，看板徽标
                // 要等 6h 兜底刷新链路才落库）
                if codearts_common::is_needs_relogin_err(&cred_err) {
                    codearts_common::mark_needs_relogin(
                        state,
                        aid,
                        cred_err.trim_start_matches(codearts_common::NEEDS_RELOGIN_TAG),
                    );
                }
            }
            row
        })
        .collect();
    let ok_count = rows.iter().filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true)).count();
    let total_balance = rows
        .iter()
        .filter_map(|r| r.get("total").and_then(Value::as_f64))
        .sum::<f64>();

    if ok_count == 0 {
        // stale-on-error：全失败回退缓存（无论是否过期）
        let fallback = match user_id {
            Some(uid) => filter_cache_by_user(cache, uid),
            None => cache,
        };
        if fallback.get("accounts").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            let mut out = fallback;
            out["ok"] = json!(false);
            out["cached"] = json!(true);
            out["stale"] = json!(true);
            out["stale_reason"] = json!("本轮全部账号刷新失败，展示历史缓存");
            out["message"] = json!("");
            return Ok(out);
        }
        return Ok(json!({
            "ok": false, "cached": false, "stale": false, "stale_reason": "",
            "accounts": rows, "total_balance": 0.0,
            "message": "全部账号查询失败且无历史缓存",
        }));
    }

    // 回写账号池 credits_balance / credits_fetched_at / credits_expire_at
    // 直操原始 JSON 保留未知字段（read→merge→save）。必须持 codearts_pool_lock：
    // 同文件 mark_needs_relogin 与 commands 层池读改写共用此锁，未持锁的并发
    // 读改写会互相覆盖丢更新（GUI 手动拉积分 × 快照任务同刻即触发）
    {
        let _pool_guard = state
            .codearts_pool_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pool = crate::store::docs::codearts_pool_load(&db);
        let mut changed = false;
        if let Some(list) = pool.get_mut("accounts").and_then(Value::as_array_mut) {
            for a in list.iter_mut() {
                let Some(aid) = a.get("id").and_then(Value::as_str).map(str::to_string) else { continue };
                let Some(row) = rows.iter().find(|r| {
                    r.get("user_id").and_then(Value::as_str) == Some(aid.as_str())
                        && r.get("ok").and_then(Value::as_bool) == Some(true)
                }) else { continue };
                a["credits_balance"] = row.get("total").cloned().unwrap_or(Value::Null);
                a["credits_fetched_at"] = json!(fs_utils::now_iso());
                a["credits_expire_at"] = row.get("credits_expire_at").cloned().unwrap_or(Value::Null);
                // 原始 end_date 随行留存（钳制窗口内展示面不空白，见 fetch_account 注释）
                a["credits_expire_at_raw"] = row.get("credits_expire_at_raw").cloned().unwrap_or(Value::Null);
                changed = true;
            }
        }
        if changed {
            // 回写失败不能静默（对齐 qoder_credits 同族修复）：余额回写丢失仅缓存滞后，
            // 但静默丢错无法排查
            if let Err(e) = crate::store::docs::codearts_pool_save(&db, &pool) {
                fs_utils::app_log(&state.data_dir, &format!("[codearts-credits] 池回写失败: {e}"));
            }
        }
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    // 快照落库（仅全量查询且全部成功，避免单账号/部分失败覆盖当日正确快照）
    if user_id.is_none() && ok_count == rows.len() {
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let snap = json!({
            "date": date,
            "ts": now_ms,
            "total": total_balance,
            "earned": rows.iter().filter_map(|r| r.get("earned").and_then(Value::as_f64)).sum::<f64>(),
            "consumed": rows.iter().filter_map(|r| r.get("consumed").and_then(Value::as_f64)).sum::<f64>(),
            "accounts": rows.iter().map(|r| json!({
                "user_id": r.get("user_id").cloned().unwrap_or_default(),
                "total": r.get("total").cloned().unwrap_or(Value::Null),
                // 套餐拆分入快照明细：看板按账号筛选推导时可拆「订购套餐/活动福利」
                "basic_remain": r.get("basic_remain").cloned().unwrap_or(Value::Null),
                "bonus_remain": r.get("bonus_remain").cloned().unwrap_or(Value::Null),
                "expiring": r.get("expiring").cloned().unwrap_or(Value::Null),
                // 估算到期随快照留存备查（当前前端到期日历只读 accounts 行的 est，
                // 不消费快照 est；est 为拉取时刻值，历史快照中会随时间自然变旧）
                "bonus_expire_est": r.get("bonus_expire_est").cloned().unwrap_or(Value::Null),
                "basic_expire_est": r.get("basic_expire_est").cloned().unwrap_or(Value::Null),
                "expire_estimated": r.get("expire_estimated").cloned().unwrap_or(Value::Null),
            })).collect::<Vec<_>>(),
        });
        // 落库失败不能静默（对齐 qoder_credits 同族修复）：写失败（磁盘满/IO 错误）
        // 时 fetch 照常 ok，调度器记当日已跑，快照点永久丢失——至少落日志可感知排查
        if let Err(e) = crate::store::docs::codearts_credits_history_upsert(&db, &[snap]) {
            fs_utils::app_log(
                &state.data_dir,
                &format!("[codearts] 积分快照落库失败({date}): {e}"),
            );
        }
    }
    let out = json!({
        "ok": true, "cached": false, "stale": false, "stale_reason": "",
        "accounts": rows, "total_balance": total_balance,
        "fetched_at_ms": now_ms, "message": "",
    });
    if user_id.is_none() && ok_count == rows.len() {
        // 审查修复：失败留痕（覆盖写失败 = 旧缓存完好，下次刷新自愈）
        if let Err(e) = db.kv_set("codearts_credits_cache", &out) {
            crate::fs_utils::app_log(&state.data_dir, &format!("[codearts] 积分缓存落盘失败: {e}"));
        }
    }
    Ok(out)
}

/// CodeArts 池入池到期值钳制阈值：距到期不足一个拨新周期（每日 23:40 快照同步
/// + 1h 余量）的「短命值」不入池——否则该值必然在两次刷新之间自然过期，变成
/// 「新鲜但已过期」的脏值，把真实有余额的账号从调度中排除到下次刷新
///（官方周期末 23:59:59 与次日 23:40 同步之间的 ~24h 空窗为实证场景）。
/// 过滤后的 None 语义 = 「无可靠到期时间」，selectable/排序按无到期处理（fail-open）。
pub const POOL_EXPIRE_MIN_FRESH_SECS: i64 = 25 * 3600;

/// 单行到期值钳制：过期值或距到期 < 25h 的短命值 → None（不下发池/不透传前端调度面）
fn clamp_pool_expire(exp: Option<i64>, now_sec: i64) -> Option<i64> {
    exp.filter(|&t| t > now_sec && t - now_sec > POOL_EXPIRE_MIN_FRESH_SECS)
}

/// 运行池拨新快照收集（对齐 qoder_credits 同名函数，issue #102 运行期保鲜）：
/// ok 行且 total 有值才进；expire 取行内 credits_expire_at 经 clamp_pool_expire
/// 钳制（过期/短命值 → None；None 拨新覆盖旧值不留 stale）
fn collect_running_pool_snapshot(
    rows: &[Value],
) -> std::collections::HashMap<String, (f64, Option<i64>)> {
    let mut m = std::collections::HashMap::new();
    let now_sec = chrono::Utc::now().timestamp();
    for r in rows {
        if r.get("ok").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let (Some(aid), Some(total)) = (
            r.get("user_id").and_then(Value::as_str),
            r.get("total").and_then(Value::as_f64),
        ) else {
            continue;
        };
        let expire = clamp_pool_expire(
            r.get("credits_expire_at").and_then(Value::as_i64),
            now_sec,
        );
        m.insert(aid.to_string(), (total, expire));
    }
    m
}

/// 每日快照任务（调度器/CLI 共用）：fresh 拉全量 + 快照落库 + 池回写。
/// 空池自然空转；暂态失败返 Err 交调度器冷却重试，永久失败返 Ok 停止重试。
/// `runtime`：GUI 进程内的网关运行态句柄（调度器/启动保鲜/取号主动刷新传入）
/// ——成功行快照三键拨新进 codearts_pool（issue #102 同族运行期保鲜）；
/// CLI 独立进程传 None 跳过。
pub fn run_snapshot_task(
    state: &AppState,
    runtime: Option<&std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
) -> Result<Value, String> {
    let db = crate::store::db(&state.data_dir);
    let pool = crate::store::docs::codearts_pool_load(&db);
    let n = pool.get("accounts").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    if n == 0 {
        return Ok(json!({ "ok": true, "skipped": "无 CodeArts 账号" }));
    }
    let parsed = fetch_credits(state, None, true)?;
    if parsed.get("lock_busy").and_then(Value::as_bool) == Some(true) {
        // 跨进程锁被占用且无缓存可回退（首次安装/清库后首日）：按暂态处理，
        // 交调度器冷却重试；若判 Ok 会固化「当日已完成」，快照静默丢失
        return Err("积分快照本轮未获跨进程锁且无历史缓存，未落当日快照，稍后自动重试".into());
    }
    if parsed.get("cached").and_then(Value::as_bool) == Some(true) {
        return Err("积分快照本轮全部账号拉取失败（已回退历史缓存），未落当日快照，稍后自动重试".into());
    }
    let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let rows = parsed.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default();
    // 运行池三键拨新（issue #102 同族运行期保鲜）：网关运行中时把 ok 行快照
    // 同步进 codearts_pool——内存池三键钉死在装配时刻，不拨新则签到充值/续期后
    // 账号仍被零积分/到期过滤持续排除，直到网关重启（对齐 qoder 口径）
    if let Some(shared) = runtime.and_then(|r| {
        let g = r.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|rt| rt.shared.clone())
    }) {
        let m = collect_running_pool_snapshot(&rows);
        if !m.is_empty() {
            shared.codearts_pool.update_credits_snapshot(&m);
        }
    }
    let failed: Vec<&Value> = rows
        .iter()
        .filter(|r| r.get("ok").and_then(Value::as_bool) != Some(true))
        .collect();
    if failed.is_empty() && ok {
        return Ok(json!({ "ok": true, "accounts": n }));
    }
    // 永久失败：无凭证（source=none）/ 401/403（鉴权失效）/ OAuth 永久失效（needs_relogin 行
    // source="oauth" 且无 http_status，此前漏判被当暂态全天 Err 空转 + 误推每日首败通知）；
    // 429 为限流暂态；其余 4xx（如签名时钟漂移 APIGW.0307 等可自愈形态）不判永久，
    // 保留当日重试链，避免一次坏 4xx 固化全天失败
    let is_permanent = |r: &Value| {
        r.get("source").and_then(Value::as_str) == Some("none")
            || r.get("http_status")
                .and_then(Value::as_i64)
                .is_some_and(|s| s == 401 || s == 403)
            || r.get("message")
                .and_then(Value::as_str)
                .is_some_and(codearts_common::is_needs_relogin_err)
    };
    let permanent = failed.iter().filter(|r| is_permanent(r)).count();
    let transient = failed.len() - permanent;
    if transient > 0 {
        return Err(format!(
            "积分快照暂态失败 {transient}/{n}（永久 {permanent}），未落当日快照，稍后自动重试"
        ));
    }
    Ok(json!({ "ok": false, "accounts": n, "needs_relogin": permanent }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实响应（2026-11-18 抓包）：usageTotalPackageCredit.value=67 只是类型标记，
    /// 真正额度在 package_credit_amount/used/remain。防止回归把 67 当余额。
    #[test]
    fn parse_stats_uses_package_credit_fields_not_value() {
        let raw: Value = serde_json::from_str(r#"{
            "metrics":[
                {"name":"usageDataChatMessages","value":-1},
                {"name":"usageTotalPackageCredit","value":67,
                 "package_credit_amount":13600.00,
                 "package_credit_used":9137.06,
                 "package_credit_remain":4462.94,"package_credit_expiring_amount":100.0},
                {"name":"usageBasicPackageCredit","value":100,"package_credit_amount":500.00,"package_credit_remain":0},
                {"name":"usageBonusPackageCredit","value":65,"package_credit_amount":13100.0,"package_credit_remain":4462.94}
            ]
        }"#).unwrap();
        let (stats, _end) = parse_stats(&raw);
        assert!(stats.msg.is_empty());
        assert_eq!(stats.total, Some(13600.0), "总额取 package_credit_amount 而非 value=67");
        assert_eq!(stats.used, Some(9137.06));
        assert_eq!(stats.remain, Some(4462.94), "余额取 package_credit_remain");
        // 套餐拆分（官方「套餐与用量」页口径）
        assert_eq!(stats.basic_amount, Some(500.0), "订购套餐取 usageBasicPackageCredit");
        assert_eq!(stats.basic_remain, Some(0.0));
        assert_eq!(stats.bonus_amount, Some(13100.0), "活动福利取 usageBonusPackageCredit");
        assert_eq!(stats.bonus_remain, Some(4462.94));
        assert_eq!(stats.expiring, Some(100.0), "即将到期取 package_credit_expiring_amount");
    }

    /// estimate_expires 纯函数回归（签到结果行 → 估算到期）。
    const EST_NOW: i64 = 1_700_000_000;

    #[test]
    fn clamp_pool_expire_filters_past_and_short_lived() {
        // 过去时间戳 → None（不下发池/调度面）
        assert_eq!(clamp_pool_expire(Some(EST_NOW - 1), EST_NOW), None);
        // 距到期 < 25h 的短命值 → None：必在两次拨新之间自然过期变成
        // 「新鲜但已过期」脏值，把有余额账号排除到下次刷新（空窗实证场景）
        assert_eq!(
            clamp_pool_expire(Some(EST_NOW + POOL_EXPIRE_MIN_FRESH_SECS - 1), EST_NOW),
            None
        );
        // 距到期 > 25h 正常下发（恰好等于阈值仍属短命值域，被过滤）
        assert_eq!(
            clamp_pool_expire(Some(EST_NOW + POOL_EXPIRE_MIN_FRESH_SECS), EST_NOW),
            None
        );
        assert_eq!(
            clamp_pool_expire(Some(EST_NOW + POOL_EXPIRE_MIN_FRESH_SECS + 1), EST_NOW),
            Some(EST_NOW + POOL_EXPIRE_MIN_FRESH_SECS + 1)
        );
        // 原本 None 不受影响
        assert_eq!(clamp_pool_expire(None, EST_NOW), None);
    }

    fn est_row(uid: &str, status: &str, reward: f64, time_ms: i64) -> Value {
        serde_json::json!({"user_id": uid, "status": status, "reward": reward, "time_ms": time_ms})
    }

    #[test]
    fn estimate_expires_anchors_on_latest_claim_observation() {
        // 官网手动签到只产生 already（且常无 reward 键）：即便存在更旧的 success+reward 行，
        // 锚点也应取最新的 already——旧「success 优先」口径会漏判 → 过期回退 +30d 少报窗口
        let already = serde_json::json!({"user_id": "u1", "status": "already", "time_ms": (EST_NOW - 3600) * 1000});
        let rows = vec![
            est_row("u1", "success", 100.0, (EST_NOW - 2 * 86400) * 1000),
            already,
        ];
        let (bonus, basic) = estimate_expires(&rows, "u1", EST_NOW, None);
        assert_eq!(bonus, Some(EST_NOW - 3600 + 86400), "锚点取最新 already 行");
        assert_eq!(basic, Some(EST_NOW + 30 * 86400));
    }

    #[test]
    fn estimate_expires_fail_with_reward_counts_as_claim() {
        // 部分领取后整轮 fail 的行同样代表已实际发放奖励（append_results 语义：
        // reward 非空才落库），可作为锚点
        let rows = vec![est_row("u1", "fail", 50.0, (EST_NOW - 600) * 1000)];
        let (bonus, _) = estimate_expires(&rows, "u1", EST_NOW, None);
        assert_eq!(bonus, Some(EST_NOW - 600 + 86400));
    }

    #[test]
    fn estimate_expires_success_without_reward_key_counts_as_claim() {
        // success 行可无 reward 键（领取成功但 benefitAmount 解析失败时不落 reward，
        // append_results 语义）——仍是最强领取观测，必须参与锚定
        let rows = vec![serde_json::json!({"user_id": "u1", "status": "success", "time_ms": (EST_NOW - 900) * 1000})];
        let (bonus, _) = estimate_expires(&rows, "u1", EST_NOW, None);
        assert_eq!(bonus, Some(EST_NOW - 900 + 86400));
    }

    #[test]
    fn estimate_expires_prefers_fresh_claim_over_later_already() {
        // 同日 success（真实领取时刻）与 already（重复轮询观测）并存：锚点取 success
        // 时刻，already 不压过领取时刻（否则日界附近「剩 1 天」显示错日期）
        let rows = vec![
            est_row("u1", "success", 50.0, (EST_NOW - 2 * 3600) * 1000),
            serde_json::json!({"user_id": "u1", "status": "already", "time_ms": (EST_NOW - 3600) * 1000}),
        ];
        let (bonus, _) = estimate_expires(&rows, "u1", EST_NOW, None);
        assert_eq!(bonus, Some(EST_NOW - 2 * 3600 + 86400));
    }

    #[test]
    fn estimate_expires_stale_claim_falls_back_to_fresh_already() {
        // 唯一 success 锚点已过期（+24h 成过去，历史劫持形态）但 already 观测新鲜
        // （官网手动签到当日已领）：级联第二级用 already，不虚远回退 +30d
        let rows = vec![
            est_row("u1", "success", 50.0, (EST_NOW - 2 * 86400) * 1000),
            serde_json::json!({"user_id": "u1", "status": "already", "time_ms": (EST_NOW - 3600) * 1000}),
        ];
        let (bonus, basic) = estimate_expires(&rows, "u1", EST_NOW, None);
        assert_eq!(bonus, Some(EST_NOW - 3600 + 86400));
        assert_ne!(bonus, basic);
    }

    #[test]
    fn estimate_expires_expired_anchor_falls_back_and_uid_isolated() {
        // 锚点+24h 已过 → 回退 now+30d（与无记录分支同口径）；他人账号的行不参与锚定
        let rows = vec![
            est_row("u1", "success", 100.0, (EST_NOW - 3 * 86400) * 1000),
            est_row("u2", "success", 100.0, (EST_NOW - 60) * 1000),
        ];
        let (bonus, basic) = estimate_expires(&rows, "u1", EST_NOW, None);
        assert_eq!(bonus, basic, "过期锚点回退 +30d");
        assert_eq!(bonus, Some(EST_NOW + 30 * 86400));
    }

    #[test]
    fn estimate_expires_no_rows_returns_30d_for_both() {
        let (bonus, basic) = estimate_expires(&[], "u1", EST_NOW, None);
        assert_eq!(bonus, Some(EST_NOW + 30 * 86400));
        assert_eq!(basic, Some(EST_NOW + 30 * 86400));
    }

    #[test]
    fn estimate_expires_basic_anchors_on_official_period_end() {
        // basic 锚定官方统计周期末（end_date="2026-12-24" 裸日期解析），不再用
        // now+30d 滚动估算（每天看永远剩 30 天、永不临近）；bonus 无观测回退同值
        use chrono::TimeZone;
        let end = chrono::FixedOffset::east_opt(8 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 24, 23, 59, 59)
            .unwrap()
            .timestamp();
        let (bonus, basic) = estimate_expires(&[], "u1", EST_NOW, Some(end));
        assert_eq!(basic, Some(end));
        assert_eq!(bonus, Some(end), "bonus 无领取观测回退 basic（官方周期末）");
    }

    #[test]
    fn estimate_expires_expired_period_end_falls_back_30d() {
        // 官方周期末已成过去（快照滞后/周期切换瞬间）→ 回退 now+30d
        let past = EST_NOW - 3600;
        let (bonus, basic) = estimate_expires(&[], "u1", EST_NOW, Some(past));
        assert_eq!(basic, Some(EST_NOW + 30 * 86400));
        assert_eq!(bonus, Some(EST_NOW + 30 * 86400));
    }

    #[test]
    fn parse_end_date_bare_date_is_cn_midnight_end() {
        // 裸日期形态（官方统计周期 end_date）：按 UTC+8 当日 23:59:59
        use chrono::TimeZone;
        let v: Value = serde_json::json!("2026-12-24");
        let got = parse_end_date(&v).unwrap();
        let want = chrono::FixedOffset::east_opt(8 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 24, 23, 59, 59)
            .unwrap()
            .timestamp();
        assert_eq!(got, want);
        // RFC3339 与数字时间戳两条旧路径不回归
        assert_eq!(
            parse_end_date(&serde_json::json!("2026-12-24T15:59:59Z")).unwrap(),
            chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 12, 24, 15, 59, 59)
                .unwrap()
                .timestamp()
        );
        assert_eq!(parse_end_date(&serde_json::json!(1797564671450i64)).unwrap(), 1797564671);
        assert_eq!(parse_end_date(&serde_json::json!("not-a-date")), None);
    }
}
