//! WorkBuddy 积分三件套查询（F-20/F-22，原 src-python/workbuddy_credits.py 的 Rust 移植）。
//! 取数三层降级（§3.6）：云端三件套 → 本地 quota 端口兜底（T5.8/F-21）→ 无凭证明示；
//! 解析宽容：容量字段全树收集（6 种嵌套路径兼容，F-20）+ 容量字段链。
//! 输出契约（commands/workbuddy/credits.rs 消费，逐字段对齐 python）：
//!   {"ok":true,"cached":bool,"accounts":[{user_id,name,ok,balance,packages[],source,fetched_at}],"total_balance":N}
//!   packages item：{name,code,remaining,total,used,end_time,expire_ts,expire_soon}
//! 缓存：data/workbuddy_credits_cache.json（≥10 分钟；fresh 强制刷新）；stale-on-error（F-59）。

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::fs_utils;
use crate::state::AppState;

use super::http_agent;
use super::wb_common;

const CACHE_TTL_SECS: f64 = 10.0 * 60.0; // ≥10min 缓存（频控红线，原 5min）

/// 单轮刷新的账号并发上限：账号之间无依赖，原串行 for 让「N 账号 × ≥3 次请求」在慢网络
/// （全局代理 / 跨境出口）下线性放大；同账号内部仍保持 summary → 包明细的先后顺序。
const MAX_FETCH_WORKERS: usize = 4;

/// 缓存过期时的「先回旧值」直出（stale-while-revalidate 的前半程，见
/// commands/workbuddy/credits.rs）：TTL 内 / 无缓存 / 账号明细为空 / 单账号
/// uid 未命中 → None，交调用方走原路径（命中缓存或同步拉取）。
/// 返回体带 `cached:true, refreshing:true`，供前端稍后重取一次拿最新值；
/// 刻意不打 `stale`——该字段是 F-59「刷新失败回退」语义，本处刷新只是转后台、并未失败。
pub fn stale_reply(state: &AppState, user_id: Option<&str>) -> Option<Value> {
    let cache: Value = crate::store::db(&state.data_dir).kv_get("workbuddy_credits_cache");
    let fetched_ts = cache.get("fetched_ts").and_then(Value::as_f64).unwrap_or(0.0);
    if fetched_ts <= 0.0 || now_secs() - fetched_ts < CACHE_TTL_SECS {
        return None;
    }
    let cached_accounts = cache.get("accounts").cloned().unwrap_or(json!([]));
    if cached_accounts.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        return None;
    }
    let accounts = match user_id {
        Some(uid) => {
            let filtered = filter_accounts(cached_accounts, uid, "user_id");
            // uid 未命中：该账号无旧值可回，回空列表会让前端长期停在「无数据」
            // 假象（数据到位依赖后台刷新成功 + 前端重取，后台还有 120s 节流）——
            // 回 None 交调用方同步拉取该账号，与上方「全量空明细回 None」同一设计原则
            if filtered.as_array().map(|a| a.is_empty()).unwrap_or(true) {
                return None;
            }
            filtered
        }
        None => cached_accounts,
    };
    Some(json!({"ok": true, "cached": true, "refreshing": true, "accounts": accounts}))
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 宽容数值：bool 排除；数字/数字字符串均可（对齐 python _num）。
fn num_of(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    match v {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 到期字段宽容归一 → Unix 秒（解析失败 None）。
/// 兼容：ISO 字符串（含 Z / 空格分隔 / 日期分隔符变体）、纯日期（补 23:59:59，
/// 无时区输入假定 UTC+8）、数字或数字字符串时间戳（毫秒 ≥1e12 自动除 1000）。
fn to_ts(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if v.is_null() || v.is_boolean() {
        return None;
    }
    if let Some(n) = num_of(Some(v)) {
        if n >= 1e12 {
            return Some((n / 1000.0) as i64); // 毫秒
        }
        if n >= 1e9 {
            return Some(n as i64); // 秒
        }
        return None; // 过小（如剩余量）不是时间戳
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    let s = s.replace('Z', "+00:00").replace('/', "-");
    // 纯日期 YYYY-MM-DD → 当天 23:59:59（避免凌晨 0 点误报「已过期」）
    let s = if s.len() == 10 && s.matches('-').count() == 2 {
        format!("{s} 23:59:59")
    } else {
        s
    };
    use chrono::TimeZone;
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&s) {
        return Some(d.timestamp());
    }
    let cn = chrono::FixedOffset::east_opt(8 * 3600)?;
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(&s, fmt) {
            return cn.from_local_datetime(&d).single().map(|dt| dt.timestamp());
        }
    }
    None
}

/// Unix 秒 → 统一展示形态 "YYYY-MM-DD HH:MM:SS"（UTC+8，与 to_ts 无时区假定一致；
/// 前端明细按 end_time[:10] 截日期）。
fn fmt_ts(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::FixedOffset::east_opt(8 * 3600)
        .and_then(|cn| cn.timestamp_opt(ts, 0).single())
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

// ── 容量解析（宽容链）───────────────────────────────────────────────────────

/// 总量字段链：CycleTotalCapacity（summary 新结构）→ CycleCapacitySize（free/旧接口
/// 周期总量）→ CapacitySize → TotalCapacity（§5.4）。
fn total_of(pkg: &Value) -> Option<f64> {
    for k in [
        "CycleTotalCapacity",
        "CycleCapacitySize",
        "CapacitySize",
        "TotalCapacity",
        "capacity",
    ] {
        if let Some(v) = num_of(fs_utils::dig(pkg, &[k])) {
            return Some(v);
        }
    }
    None
}

/// 剩余字段链：CycleCapacityRemainPrecise（free/旧接口周期剩余，实测 2026-09）优先，
/// CycleRemainCapacity（summary 新结构）次之，回退 RemainingCapacity/remaining；
/// 仅剩 used 时由总量倒推。注意 CycleCapacitySizePrecise 是周期**总量**而非剩余，
/// 不参与剩余链。
fn remaining_of(pkg: &Value, total: Option<f64>) -> Option<f64> {
    for k in [
        "CycleCapacityRemainPrecise",
        "CycleRemainCapacity",
        "RemainingCapacity",
        "remaining",
        "Remaining",
        "LeftCapacity",
    ] {
        if let Some(v) = num_of(fs_utils::dig(pkg, &[k])) {
            return Some(v);
        }
    }
    let used = num_of(fs_utils::dig(pkg, &["UsedCapacity", "used", "Used"]));
    if let (Some(used), Some(total)) = (used, total) {
        return Some((total - used).max(0.0));
    }
    None
}

const CAPACITY_KEYS: &[&str] = &[
    "CycleCapacitySizePrecise",
    "CycleRemainCapacity",
    "CycleCapacityRemainPrecise",
    "CycleCapacityRemain",
    "RemainingCapacity",
    "Remaining",
    "CycleTotalCapacity",
    "CycleCapacitySize",
    "CapacitySize",
    "TotalCapacity",
    "UsedCapacity",
    "CycleUsedCapacity",
];

/// 全树（限深 8）收集含任意容量字段的 dict——天然兼容
/// data.Accounts / data.data.Accounts / data.Response.Data.Accounts 等 6 种嵌套路径（F-20）。
fn walk_capable_dicts<'a>(v: &'a Value, depth: usize, out: &mut Vec<&'a Value>) {
    if depth > 8 {
        return;
    }
    match v {
        Value::Object(map) => {
            if CAPACITY_KEYS.iter().any(|k| map.contains_key(*k)) {
                out.push(v);
            }
            for child in map.values() {
                walk_capable_dicts(child, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                walk_capable_dicts(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// 包标识码（summary 明细包均有；分类汇总行没有）。数值型 code 同样算明细包——
/// 上游序列化形态不固定，按字符串过滤会把它误判为无 code 汇总行而丢弃。
fn package_code_of(item: &Value) -> Option<String> {
    let v = fs_utils::dig(item, &["PackageCode", "packageCode"])?;
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

/// 已知分类汇总行名单（平台奖励积分 / 套餐基础积分 …）：summary 响应里这些行的
/// 数值是同类明细包的合计，与明细并存时重复计入会让余额精确翻倍。
const CATEGORY_SUMMARY_NAMES: [&str; 4] =
    ["平台奖励积分", "套餐基础积分", "套餐赠送积分", "购买积分"];

/// 无 code 项取可辨识名的键序（is_category_summary_row 判定用）。
const UNCODED_NAME_KEYS: [&str; 6] =
    ["PackageName", "packageName", "Name", "name", "ProductCode", "description"];

/// 无 code 项是否可识别为「已知分类汇总行」：只有这类无 code 行才与明细包重复、
/// 可在 has_coded 时跳过；其余无 code 项是旧结构真实包，不可静默丢弃（会少计）。
/// 顶层直查名字键优先——真实包顶层名不中黑名单即保留，不受子树内嵌名字干扰；
/// 顶层全缺时才降级 dig 深搜，保留「信封包裹的汇总行/包裹层」跳过能力（删深搜
/// 会让包裹层漏判 → 重复计数复发，比误丢无顶层名的真实包更严重）。
fn is_category_summary_row(item: &Value) -> bool {
    let hit = UNCODED_NAME_KEYS
        .iter()
        .find_map(|k| item.get(*k))
        .or_else(|| fs_utils::dig(item, &UNCODED_NAME_KEYS));
    hit.and_then(Value::as_str)
        .map_or(false, |n| CATEGORY_SUMMARY_NAMES.contains(&n))
}

/// 聚合父容器判定（issue #120：`data.CycleRemainCapacity` 与 `data.Packages[]` 并存时
/// 父/子重复计数导致余额精确翻倍）：该无 code 项的子树里含任何一个带 code 的明细包
/// dict，则它只是明细的包裹层，其容量字段是明细合计——存在明细包时必须跳过。
fn is_aggregate_container(item: &Value, coded: &[&Value]) -> bool {
    fn contains(v: &Value, coded: &[&Value], depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match v {
            Value::Array(arr) => arr.iter().any(|e| {
                coded.iter().any(|c| std::ptr::eq(*c, e)) || contains(e, coded, depth + 1)
            }),
            Value::Object(map) => map.values().any(|e| contains(e, coded, depth + 1)),
            _ => false,
        }
    }
    contains(item, coded, 0)
}

/// `packages_from` / `balance_from_summary` 共用的跳过谓词：存在带 code 明细时，
/// 无 code 项仅当「已知分类汇总行」或「聚合父容器」才跳过（其余是真实包，不可丢）。
fn is_skippable_uncoded(item: &Value, has_coded: bool, coded: &[&Value]) -> bool {
    has_coded
        && package_code_of(item).is_none()
        && (is_category_summary_row(item) || is_aggregate_container(item, coded))
}

/// 上游一页响应里「含容量字段的 dict」总数（过滤前口径）——分页翻页的满页判定
/// 不得用 `packages_from` 过滤后条数：满页 100 行里只要有一行被过滤（汇总行/
/// 聚合容器/缺容量字段），过滤后条数 <100 会提前终止翻页，>100 包账号第 2 页
/// 之后的到期明细全部丢失。
fn raw_capable_count(body: &Value) -> usize {
    let mut found: Vec<&Value> = vec![];
    walk_capable_dicts(body, 0, &mut found);
    found.len()
}

/// 从三件套/旧接口响应提取包列表（容量键全树收集，6 种嵌套路径兼容）。
///
/// 混排响应过滤（2026-10-18，issue #120 后续）：summary 同时返回带 PackageCode 的
/// 明细包与无 code 的分类汇总行（数值是同类明细合计），汇总行不是积分包——存在
/// 明细包时必须跳过（实测包数 24→20、76→72）；但只按 code 过滤会丢掉上游未打 code
/// 的真实包（余额/包列表少计），因此只跳过「已知汇总行」与「聚合父容器」。
fn packages_from(body: &Value) -> Vec<Value> {
    let mut found = vec![];
    walk_capable_dicts(body, 0, &mut found);
    let coded: Vec<&Value> = found
        .iter()
        .copied()
        .filter(|d| package_code_of(d).is_some())
        .collect();
    let has_coded = !coded.is_empty();
    let mut out = vec![];
    for item in found {
        if is_skippable_uncoded(item, has_coded, &coded) {
            continue;
        }
        let total = total_of(item);
        let remaining = remaining_of(item, total);
        if remaining.is_none() && total.is_none() {
            continue;
        }
        let name = fs_utils::dig(
            item,
            &["PackageName", "packageName", "Name", "name", "ProductCode", "description"],
        )
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "积分包".to_string());
        // PackageCode：跨接口去重/合并用（summary 与 paid/free 的 name 字段不同源）
        let code = package_code_of(item);
        // 到期字段宽容链（§3.6）→ to_ts 归一 Unix 秒；expire_ts 有值 ⟺ end_time 有值
        //（此前 end_time 仅字符串原始值时回填致明细「到期时间未知」而日历正常，已统一由
        // expire_ts 生成，与到期日历口径严格对齐）
        let end_raw = fs_utils::dig(
            item,
            &[
                "DeductionEndTime",
                "deductionEndTime",
                "PackageEndTime",
                "packageEndTime",
                "EndTime",
                "endTime",
                "expireTime",
                "expireAt",
                "ExpireTime",
                "expire_time",
                "expiredAt",
                "ExpiredTime",
            ],
        );
        let end_ts = to_ts(end_raw);
        let used = num_of(fs_utils::dig(item, &["UsedCapacity", "used", "Used"]))
            // 上游分包多数不带已用字段：缺省落 0 会让明细每行都显示「已用 0.00」
            //（remaining=0 / total=1500 也显示 0），改按「总额 − 剩余」倒推
            .or_else(|| match (total, remaining) {
                (Some(t), Some(r)) => Some((t - r).max(0.0)),
                _ => None,
            });
        out.push(json!({
            "name": name,
            "code": code,
            "remaining": remaining.unwrap_or(0.0),
            "total": total.unwrap_or(0.0),
            "used": used.unwrap_or(0.0),
            "end_time": end_ts.map(fmt_ts),
            "expire_ts": end_ts,
        }));
    }
    out
}

/// summary 响应 → 余额。旧结构：顶层 RemainingCapacity/Balance 等字段；
/// 新结构（2026-09 实测）：data.Packages[] 各包 CycleRemainCapacity 求和。
/// 聚合父字段（如 data.CycleRemainCapacity）与 Packages[] 明细并存时，父/子
/// 不可重复计数（issue #120 余额翻倍根因）。与 `packages_from` **同一跳过谓词**：
/// 存在带 PackageCode 的明细时，「聚合父容器」与「已知分类汇总行」一律不计，
/// 其余无 code 项（旧结构真实包）全量保留、不按值去重（同值可能是两个真实包）——
/// 即「余额 ≡ 悬停明细的合计」。
///
/// 分类汇总行不再按 remaining 值放行（上一版「值对不上明细就计入」的口径在此失效）：
/// 汇总行是同类明细的**合计视图**，而合计与明细常常是子集关系——既不等于 coded Σ，
/// 也不等于任何单条明细（实测某账号 74 条明细只有 3 个分类，「平台奖励积分」= 裂变 +
/// 拉新两个分类之和；coded Σ 与单条最大值都与之不等），按值判重必然漏杀，余额被
/// 再加一遍（≈ 2 倍真实值）。汇总行不携带明细里没有的信息，存在明细时不存在
/// 「它才是唯一真实视图」的情形。明细读不出时宁可返回 None，不得回退「全量和」
/// 把汇总行加回来。
pub(crate) fn balance_from_summary(body: &Value) -> Option<f64> {
    if let Some(t) = num_of(fs_utils::dig(body, &TOP_LEVEL_BALANCE_KEYS)) {
        return Some(t);
    }
    let mut found = vec![];
    walk_capable_dicts(body, 0, &mut found);
    let coded: Vec<&Value> = found
        .iter()
        .copied()
        .filter(|d| package_code_of(d).is_some())
        .collect();
    if coded.is_empty() {
        // 全部无 PackageCode 的旧形态：回退全量和（原行为不变）
        let mut s = 0.0;
        let mut has = false;
        for item in found {
            if let Some(v) = remaining_of(item, total_of(item)) {
                s += v;
                has = true;
            }
        }
        return has.then_some(s);
    }
    // 新形态：coded 明细求和为基础（含 CycleCapacityRemainPrecise 与 used/total
    // 倒推宽键链）；明细读不出 → None，不回退汇总行。
    let base = coded
        .iter()
        .map(|d| remaining_of(d, total_of(d)))
        .sum::<Option<f64>>()?;
    // 无 code 补充口径：与 `packages_from` 同一谓词（聚合父容器 / 已知分类汇总行跳过，
    // 无 code 真实包保留）。无 code 项之间刻意不做按值去重——同值可能是两个真实包，
    // 按值兜底会让余额少计、打破「余额 ≡ 悬停明细合计」不变量（单测
    // balance_equals_sum_of_listed_packages 末个形态锁定）；确属重复口径的未知命名
    // 汇总行应扩 CATEGORY_SUMMARY_NAMES 黑名单，而非按值猜测。
    let mut extra = 0.0;
    for d in found.iter().copied() {
        if package_code_of(d).is_some() || is_skippable_uncoded(d, true, &coded) {
            continue;
        }
        let Some(v) = remaining_of(d, total_of(d)) else {
            continue;
        };
        extra += v;
    }
    Some(base + extra)
}

/// summary 响应 → PackageCode 列表（去重，保序）。2026-09 起 paid/free 接口要求
/// 请求体携带 PackageCodes（空 body 返回 400 code=10001），代码列表只能先从 summary 提取。
fn package_codes_from(body: &Value) -> Vec<String> {
    let mut found = vec![];
    walk_capable_dicts(body, 0, &mut found);
    let mut codes: Vec<String> = vec![];
    for item in found {
        if let Some(c) = package_code_of(item) {
            if !codes.iter().any(|x| *x == c) {
                codes.push(c);
            }
        }
    }
    codes
}

/// 区域路由（T4.5/F-36，§5.2）：Global 账号 billing 走 www.workbuddy.ai。
/// 返回 (summary, paid, free, old_resource) 四元组。
fn billing_urls(domain: &str) -> (String, String, String, String) {
    let base = wb_common::region_billing_base(domain);
    (
        format!("{base}/billing/meter/get-user-resource-summary"),
        format!("{base}/billing/meter/get-user-resource-paid-packages"),
        format!("{base}/billing/meter/get-user-resource-free-packages"),
        format!("{base}/v2/billing/meter/get-user-resource"),
    )
}

/// 响应骨架（诊断，issue #179）：对象展开键名树、数组取前 2 个元素、长字符串
/// 截断为长度标记；数值保留（容量/总量对定位有用，响应体不含 token）；限深 4
fn shape_skeleton(v: &Value, depth: u32) -> Value {
    match v {
        Value::Object(m) => {
            let mut o = serde_json::Map::new();
            if depth < 4 {
                for (k, x) in m {
                    o.insert(k.clone(), shape_skeleton(x, depth + 1));
                }
            }
            Value::Object(o)
        }
        Value::Array(a) => {
            Value::Array(a.iter().take(2).map(|x| shape_skeleton(x, depth + 1)).collect())
        }
        Value::Null => json!(null),
        Value::Bool(b) => json!(b),
        Value::Number(n) => json!(n),
        Value::String(s) => {
            let n = s.chars().count();
            if n > 32 {
                json!(format!("str(len={n})"))
            } else {
                json!(s)
            }
        }
    }
}

/// summary 顶层余额字段链（balance_from_summary 第一段出口的唯一键源，
/// top_level_balance_hit 与之共用——两处各写一份将来漂移会让 message 判定
/// 与余额实际来源失同步）
const TOP_LEVEL_BALANCE_KEYS: [&str; 5] =
    ["RemainingCapacity", "remaining", "TotalRemaining", "Balance", "balance"];

/// summary 顶层余额字段链是否命中（balance_from_summary 第一段出口）。
/// 「总分显示但包明细为空」时该标记区分两种根因：true = 余额读自顶层汇总字段
/// （上游形状可能变化，包 dict 未被容量键命中）；false = 余额来自 coded 求和
/// （与包空矛盾，不可能同时出现，出现即解析缺陷信号）
fn top_level_balance_hit(body: &Value) -> bool {
    num_of(fs_utils::dig(body, &TOP_LEVEL_BALANCE_KEYS)).is_some()
}

/// 包明细缺失/到期回查失败的诊断载荷（issue #179：此路径此前完全静默，
/// 用户看板「总分在、积分包和最近到期没了」无从定位）。
/// 纯函数便于单测；响应体不含 token，骨架仅键名树 + 容量数值，无敏感泄漏面。
fn packages_diag(
    summary_body: Option<&Value>,
    summary_status: u16,
    codes_count: usize,
    paid_status: u16,
    free_status: u16,
    balance_present: bool,
) -> Value {
    let mut d = json!({
        "warn": "wb-credits 包明细/到期诊断（issue #179）",
        "summary_status": summary_status,
        "codes_count": codes_count,
        "paid_status": paid_status,
        "free_status": free_status,
        "balance_present": balance_present,
    });
    if let Some(b) = summary_body {
        d["top_level_balance"] = json!(top_level_balance_hit(b));
        // 包解析计数复盘：walk 命中 dict 数 / 带 code 明细数 / 被跳过谓词丢弃数
        let mut found = vec![];
        walk_capable_dicts(b, 0, &mut found);
        let coded_refs: Vec<&Value> = found
            .iter()
            .copied()
            .filter(|x| package_code_of(x).is_some())
            .collect();
        let skipped = found
            .iter()
            .copied()
            .filter(|x| is_skippable_uncoded(x, !coded_refs.is_empty(), &coded_refs))
            .count();
        d["walk_dicts"] = json!(found.len());
        d["coded_dicts"] = json!(coded_refs.len());
        d["skipped_dicts"] = json!(skipped);
        d["shape"] = shape_skeleton(b, 0);
    }
    d
}

/// ok=true 但包明细为空时输出行携带的 message（前端状态列透出，诚实空态：
/// 修复前显示「正常」+ 积分包 0 + 最近到期「—」，用户无从分辨是数据真没了还是取数降级）
fn empty_packages_message(source: &str, top_level_balance: bool) -> String {
    match source {
        "local_quota" => "余额来自本机客户端兜底（云端积分包明细不可用，请检查凭证/网络后刷新）".into(),
        _ if top_level_balance => {
            "余额读自上游汇总字段，积分包明细未解析出（上游响应形状可能变化，详见 app.log）".into()
        }
        _ => "积分包明细未解析出（详见 app.log 诊断）".into(),
    }
}

/// 余额与包明细合计的差额判定阈值（issue #260）：低于 1 积分视为浮点/舍入噪声，
/// 不触发旧接口补明细与差额标注。
const UNPACKED_DIFF_EPS: f64 = 1.0;

/// 包明细剩余合计（issue #260 差额诊断用；remaining 缺失按 0 计）。
fn packages_remaining_sum(pkgs: &[Value]) -> f64 {
    pkgs.iter()
        .filter_map(|p| p.get("remaining").and_then(Value::as_f64))
        .sum()
}

/// 补充包去重（纯函数，单测锁定）：code 相同跳过；code 缺失按 (name, remaining,
/// expire_ts) 兜底去重；剩余 ≤ 0 不补。两遍处理（编码身份优先）：先收全部带 code 候选，
/// 再收无 code 候选——旧接口响应内部也可能同包出现两次（一次带 code 一次不带），
/// 候选自身必须相互去重，否则同一真实包重复补充、Σ包明细虚高误报差额。
/// expire_ts 参与弱键（审查问题9）：仅 (name, remaining) 会把「同名同剩余但不同
/// 到期」的两张真实双包误判为同一张而漏补其一；双侧 expire_ts 缺省（旧接口无
/// 到期字段）退化 None==None 等价原口径，零回归。
fn dedup_supplement_candidates(existing: &[Value], candidates: Vec<Value>) -> Vec<Value> {
    fn code_of(p: &Value) -> Option<&str> {
        p.get("code").and_then(Value::as_str).filter(|c| !c.is_empty())
    }
    fn name_key(p: &Value) -> String {
        format!(
            "{}|{:.2}|{}",
            p.get("name").and_then(Value::as_str).unwrap_or(""),
            p.get("remaining").and_then(Value::as_f64).unwrap_or(0.0),
            // Option 形式参与键：缺省统一 "none"，有值用秒（两侧同缺 → 同键，原口径）
            p.get("expire_ts")
                .and_then(Value::as_i64)
                .map(|t| t.to_string())
                .unwrap_or_else(|| "none".to_string())
        )
    }
    fn usable(p: &Value) -> bool {
        p.get("remaining").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
    }
    let mut seen_codes: std::collections::HashSet<String> = existing
        .iter()
        .filter_map(|p| code_of(p).map(String::from))
        .collect();
    let mut seen_named: std::collections::HashSet<String> =
        existing.iter().map(name_key).collect();
    let mut out = Vec::new();
    // 第一遍：带 code 候选（与 existing 同 code 跳过；与 existing/已收候选同
    // (name,remaining) 也跳过——同一真实包已在表内，补入即重复计数）
    for p in candidates.iter() {
        if !usable(p) {
            continue;
        }
        if let Some(c) = code_of(p) {
            if seen_codes.contains(c) || seen_named.contains(&name_key(p)) {
                continue;
            }
            seen_codes.insert(c.to_string());
            seen_named.insert(name_key(p));
            out.push(p.clone());
        }
    }
    // 第二遍：无 code 候选按 (name,remaining) 兜底去重（带 code 的已在第一遍处理）
    for p in candidates.into_iter() {
        if !usable(&p) || code_of(&p).is_some() {
            continue;
        }
        let key = name_key(&p);
        if seen_named.contains(&key) {
            continue;
        }
        seen_named.insert(key);
        out.push(p);
    }
    out
}

/// issue #260 差额补充：余额 > Σ包明细（上游只给部分包打 PackageCode，其余积分只
/// 存在于 summary 分类汇总行/聚合容量，paid/free 回查又不覆盖）时，用旧接口
/// （v2 get-user-resource）再解析一轮——旧接口在无 coded 明细时保留无 code 真实包，
/// 可补齐 paid/free 未覆盖的包。剩余 ≤ 0 的包不补（已用完无到期提醒价值，与主链路
/// 同口径）；失败静默——差额另由 message/日志透出，此处失败不新增噪声。
fn supplement_from_legacy(
    agent: &ureq::Agent,
    headers: &[(String, String)],
    old_url: &str,
    existing: &[Value],
) -> Vec<Value> {
    let (status, body) = wb_common::post_json(agent, old_url, headers, &old_body());
    if status != 200 {
        return vec![];
    }
    let Some(b) = body.filter(|b| b.is_object()) else {
        return vec![];
    };
    dedup_supplement_candidates(existing, packages_from(&b))
}

/// 旧接口参数（F-20 回退路径）
fn old_body() -> Value {
    json!({
        "ProductCode": "p_tcaca",
        "Status": [0, 3],
        "PackageEndTimeRange": {
            "StartTime": "2000-01-01T00:00:00Z",
            "EndTime": "2099-12-31T23:59:59Z"
        }
    })
}

/// 单轮取数 → (pkgs, balance, saw_auth, net_down, diag)。
/// 2026-09 实测结构（代理诊断）：
/// - summary：200，data.Packages[] 自带 PackageCode + 容量三项（**无到期时间字段**）；
/// - paid/free：400 code=10001 "PackageCodes required"——需携带 summary 提取的
///   PackageCodes 回查（到期时间仅这两个接口提供）。
/// 流程：summary（余额 + 包）→ paid/free 带 PackageCodes 回查到期 → 按 PackageCode
/// 去重合并（paid/free 有到期信息的优先，summary 包补齐未被覆盖的）。
/// paid/free 失败不影响 cloud 成功判定（仅缺到期信息，明细显示「未知」）。
/// diag（issue #179 可观测）：仅两种异常形态构造——①包明细空而有余额（上游形状
/// 可能变化，携带响应骨架）；②包在但 paid/free 到期回查全失败（最近到期全空）。
fn fetch_round(
    agent: &ureq::Agent,
    headers: &[(String, String)],
    urls: (&str, &str, &str),
) -> (Vec<Value>, Option<f64>, bool, bool, Option<Value>) {
    let (summary_url, paid_url, free_url) = urls;
    let (status, body) = wb_common::post_json(agent, summary_url, headers, &json!({}));
    if status == 0 {
        return (vec![], None, false, true, None); // 网络不可达 → 供双探测判定
    }
    if status == 401 {
        return (vec![], None, true, false, None);
    }
    if status != 200 {
        return (vec![], None, false, false, None);
    }
    let Some(body) = body.filter(|b| b.is_object()) else {
        return (vec![], None, false, false, None);
    };

    let balance = balance_from_summary(&body);
    let codes = package_codes_from(&body);

    // paid/free 带 PackageCodes + 分页回查（到期时间/周期明细数据源）。
    // 分页翻页（审查修复 L）：包数 >100 时原固定 PageNumber:1 会漏明细，
    // 按「返回条数满 PageSize 继续翻页」取全，防御上限 50 页（5000 包）
    let mut enriched: Vec<Value> = vec![];
    let mut enriched_codes: std::collections::HashSet<String> = Default::default();
    let mut saw_auth = false;
    let mut paid_status = 0u16;
    let mut free_status = 0u16;
    if !codes.is_empty() {
        for (is_paid, url) in [(true, paid_url), (false, free_url)] {
            // 凭证已 401：两个端点共用同一份凭证，继续打剩余端点必然再 401，
            // 纯浪费一次往返并拖慢 401→刷新链路（saw_auth 语义不变，两处都会置位）
            if saw_auth {
                break;
            }
            let mut page = 1u32;
            loop {
                let req = json!({"PackageCodes": &codes, "PageNumber": page, "PageSize": 100});
                let (st2, body2) = wb_common::post_json(agent, url, headers, &req);
                // issue #179：首翻状态落 paid/free_status（诊断数据源）；
                // 后续翻页不覆盖（首翻已代表端点可达性）
                if page == 1 {
                    if is_paid {
                        paid_status = st2;
                    } else {
                        free_status = st2;
                    }
                }
                if st2 == 401 {
                    saw_auth = true;
                    break;
                }
                if st2 != 200 {
                    break;
                }
                let Some(b2) = body2.filter(|b| b.is_object()) else {
                    break;
                };
                let items: Vec<Value> = packages_from(&b2);
                // 满页判定用过滤前口径（raw_capable_count），见其文档
                let got = raw_capable_count(&b2);
                // 本页新增计数 + 带 code 标记：满页、含 code 却零新增 = 上游
                // 不真正分页（恒回同一满页），继续翻只会空转到 50 页上限
                let mut page_new = 0usize;
                let mut page_has_code = false;
                for p in items {
                    if let Some(code) = p.get("code").and_then(Value::as_str) {
                        page_has_code = true;
                        // 跨页按 PackageCode 去重：上游若不真正分页（恒回同一满页），
                        // 无条件 push 会翻满 50 页 × 100 条重复明细进包列表/悬停明细
                        if !enriched_codes.insert(code.to_string()) {
                            continue;
                        }
                    }
                    page_new += 1;
                    enriched.push(p);
                }
                if got < 100 || page >= 50 {
                    break;
                }
                // 满页且本页带 code 却零新增：假分页（同页重复），终止翻页；
                // 页内全部 code-less（无法按 code 判重）时保守继续，防丢数据
                if got >= 100 && page_has_code && page_new == 0 {
                    break;
                }
                page += 1;
            }
        }
    }

    // summary 自带包：仅补 paid/free 未覆盖的 PackageCode（无到期信息）
    for p in packages_from(&body) {
        let dup = p
            .get("code")
            .and_then(Value::as_str)
            .map(|c| enriched_codes.contains(c))
            .unwrap_or(false);
        if dup {
            continue;
        }
        enriched.push(p);
    }
    // 诊断（issue #179）：此前「总分在、包空」与「包在、到期全空」两条路径完全静默
    let diag = if enriched.is_empty() && balance.is_some() {
        Some(packages_diag(
            Some(&body),
            status,
            codes.len(),
            paid_status,
            free_status,
            true,
        ))
    } else if !codes.is_empty() && paid_status != 200 && free_status != 200 {
        let mut d = packages_diag(None, status, codes.len(), paid_status, free_status, balance.is_some());
        d["warn"] = json!("paid/free 到期回查全失败，包明细将无到期时间");
        Some(d)
    } else {
        None
    };
    (enriched, balance, saw_auth, false, diag)
}

/// 一次取数：summary（余额+包）→ paid/free 带 PackageCodes 回查到期 →
/// 全 401 刷新一次仅重试失败分支 → 旧接口回退。
/// 主域名整体网络不可达时切备用域名重试一轮（§2.2 域名双探测，仅一次、不循环）。
/// 返回 (packages, balance, source, new_creds, diag)——diag 仅异常形态非空（issue #179）。
/// source ∈ cloud/legacy/local_quota/fetch_failed/auth_dead（issue #298 P1-1：
/// auth_dead = 凭证级刷新被拒，调用方据此细分失败文案）。
fn fetch_credits_once(
    state: &AppState,
    agent: &ureq::Agent,
    aid: &str,
    creds: &wb_common::Creds,
) -> (
    Vec<Value>,
    Option<f64>,
    &'static str,
    Option<wb_common::Creds>,
    Option<Value>,
) {
    let headers = wb_common::build_auth_headers(creds, true);
    let (summary_url, paid_url, free_url, old_url) = billing_urls(&creds.domain);
    let (mut pkgs, mut balance, mut saw_auth, net_down, mut diag) =
        fetch_round(agent, &headers, (&summary_url, &paid_url, &free_url));
    if net_down && pkgs.is_empty() && balance.is_none() {
        // 双探测（§2.2）：主域名网络不可达 → 备用域名重试一轮
        let alt = wb_common::billing_bases(&creds.domain)[1];
        let (s2, p2, f2) = (
            format!("{alt}/billing/meter/get-user-resource-summary"),
            format!("{alt}/billing/meter/get-user-resource-paid-packages"),
            format!("{alt}/billing/meter/get-user-resource-free-packages"),
        );
        let r = fetch_round(agent, &headers, (&s2, &p2, &f2));
        pkgs = r.0;
        balance = r.1;
        saw_auth = r.2;
        diag = r.4;
    }
    let mut new_creds = None;
    let mut auth_dead = false;
    if saw_auth && pkgs.is_empty() && balance.is_none() {
        // issue #298 P1-1：观测到 401 即记账（P3 探活旁路共享基座）——积分链的
        // 401 自愈刷新不受惰性续期门限制，是签到关闭部署里唯一每日必跑的探活链
        wb_common::note_wb_401(aid);
        // H-1：加锁刷新 + 二次检查（他人已刷新落库直接复用）+ 内部落库
        //（原 refresh_token_once + 调用方 save，两步分离存在并发覆盖丢 token 面）
        // issue #298 P1-1：消费此前被丢弃的失败原因——refresh_token_once_locked
        // 走 issue #271 双源兜底重试后仍凭证级拒绝（Auth/NoRefreshToken）即真死，
        // 置信度最高（零误杀面），直接置位 needs_relogin
        let (nc, fail, detail) = wb_common::refresh_token_once_locked(state, agent, aid, creds);
        if let Some(nc) = nc {
            let headers2 = wb_common::build_auth_headers(&nc, true);
            let (p2, b2, saw2, _nd2, d2) = fetch_round(agent, &headers2, (&summary_url, &paid_url, &free_url));
            pkgs = p2;
            balance = b2;
            diag = d2;
            new_creds = Some(nc);
            // 审查修复（2026-12-24 D）：新凭证二次抓取仍见 401 时不清探活标记——
            // 凭证仍可疑，保留窗口内强制探活（原实现无条件清除，丢掉 _saw2 证据）
            if !saw2 {
                wb_common::clear_wb_401(aid);
            } else {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("wb: 账号 {aid} 刷新成功但新凭证取数仍 401（保留近期 401 探活标记）"),
                );
            }
        } else if matches!(
            fail,
            Some(wb_common::RefreshFail::Auth) | Some(wb_common::RefreshFail::NoRefreshToken)
        ) {
            // 三轮审查修复（B-M3，2026-12-24）：按 fail 细分归因并对齐 ensure_fresh
            // 口径——NoRefreshToken 是「无 refreshToken 未发起刷新」而非「被上游
            // 拒绝」，原一刀切文案误导排障；Auth 时拼入此前被丢弃的上游 detail
            // 五轮审查修复（C-L1）：主干改跨链常量——原「积分取数…」前缀与
            // ensure_fresh 主干分裂，跨链去重恒 miss；链路归因移入「；上游:」段
            let mut reason = if matches!(fail, Some(wb_common::RefreshFail::NoRefreshToken)) {
                wb_common::RELOGIN_REASON_NO_RT.to_string()
            } else {
                wb_common::RELOGIN_REASON_AUTH.to_string()
            };
            match detail.as_deref() {
                Some(d) => reason.push_str(&format!("；上游: {d}（积分取数链）")),
                None => reason.push_str("；上游: 积分取数链"),
            }
            wb_common::mark_needs_relogin(state, aid, &reason);
            auth_dead = true;
        }
    }
    if !pkgs.is_empty() || balance.is_some() {
        return (pkgs, balance, "cloud", new_creds, diag);
    }
    // 旧接口回退（F-20）。审查修复（四轮 C-L3，2026-12-24）：刷新成功后旧 AT
    // 已被轮换，legacy 回退同步改用新凭证 headers（无刷新则沿用原 headers），
    // 不再带作废旧凭证重放 401
    let legacy_headers = new_creds
        .as_ref()
        .map(|nc| wb_common::build_auth_headers(nc, true))
        .unwrap_or(headers);
    let (status, body) = wb_common::post_json(agent, &old_url, &legacy_headers, &old_body());
    if status == 200 {
        if let Some(b) = body.filter(|b| b.is_object()) {
            let pkgs = packages_from(&b);
            if !pkgs.is_empty() {
                let bal: f64 = pkgs
                    .iter()
                    .filter_map(|p| p.get("remaining").and_then(Value::as_f64))
                    .sum();
                return (pkgs, Some(bal), "legacy", new_creds, None);
            }
        }
    }
    // 本地 quota 端口发现兜底（T5.8/F-21）：云端全链失败 → 探测本机桌面服务
    //（issue #179：此分支余额有值但包明细恒空——「总分在、积分包没了」的降级根因之一，
    // 须携带诊断不静默）
    if let Some(local) = wb_common::local_quota_balance(agent) {
        return (
            vec![],
            Some(local),
            "local_quota",
            new_creds,
            Some(json!({
                "warn": "云端全链失败，余额来自本机 quota 端口兜底（无积分包明细/到期）",
                "diag": "检查凭证有效期与网络后「刷新数据」重试",
            })),
        );
    }
    // issue #298 P1-1：source 细分——凭证级刷新被拒（auth_dead）与普通接口/网络失败
    // 分开（fetch_account 按此选 message，前端 ExpiryTab 徽标透传原始值）
    (
        vec![],
        None,
        if auth_dead { "auth_dead" } else { "fetch_failed" },
        new_creds,
        None,
    )
}

/// 体验版（免费额度）是「按月下发」的：每月 1 日发放，次月 1 日 00:00（UTC+8）失效。
/// 上游 paid/free 的到期字段给的是**包本体**有效期（实测 2034-12-09 / 2035-01-23，
/// 约 10 年），与额度真实失效时刻不是一回事——直接用会让体验版包永远排在明细最后
/// （F-56 按到期升序）、到期日历里落在 10 年后、「即将到期」永不触发。
fn is_monthly_free_quota(name: &str) -> bool {
    name.contains("体验版")
}

/// 次月 1 日 00:00（UTC+8）的 Unix 秒；12 月跨年。极端时间戳（无法换算）回退当前值。
fn next_month_start_ts(now: i64) -> i64 {
    use chrono::{Datelike, TimeZone};
    let Some(cn) = chrono::FixedOffset::east_opt(8 * 3600) else {
        return now;
    };
    let Some(dt) = cn.timestamp_opt(now, 0).single() else {
        return now;
    };
    let (year, month) = if dt.month() == 12 {
        (dt.year() + 1, 1)
    } else {
        (dt.year(), dt.month() + 1)
    };
    chrono::NaiveDate::from_ymd_opt(year, month, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|n| cn.from_local_datetime(&n).single())
        .map(|d| d.timestamp())
        .unwrap_or(now)
}

/// 体验版包到期重算：名称命中体验版的包把 `expire_ts/end_time` 改写为次月 1 日 00:00；
/// 其余包原样保留。**改写取 min(原值, 次月 1 日)**——上游给的多为包本体 ~10 年有效期
/// （需改写），但限时体验包可能带早于次月 1 日的真实到期，此时保留原值，避免「即将
/// 到期」被推迟、到期日历失真。
fn apply_monthly_quota_expire(pkgs: &mut [Value], now: i64) {
    let ts = next_month_start_ts(now);
    for p in pkgs.iter_mut() {
        let hit = p
            .get("name")
            .and_then(Value::as_str)
            .map(is_monthly_free_quota)
            .unwrap_or(false);
        if !hit {
            continue;
        }
        if let Some(cur) = p.get("expire_ts").and_then(Value::as_i64) {
            if cur <= ts {
                continue;
            }
        }
        p["expire_ts"] = json!(ts);
        p["end_time"] = json!(fmt_ts(ts));
    }
}

/// 明细收尾（顺序即语义）：先纠正体验版到期，再按到期升序排（最先到期最前，F-56；
/// 无到期时间排最后），最后按纠正后的到期判 `expire_soon`（7 日内）。三步顺序颠倒会让
/// 体验版继续排在 2035 的位置、「即将到期」也永不触发，故收在一处并由单测锁定。
fn finalize_packages(pkgs: &mut [Value], now: i64) {
    apply_monthly_quota_expire(pkgs, now);
    pkgs.sort_by(|a, b| {
        let ta = a.get("expire_ts").and_then(Value::as_i64);
        let tb = b.get("expire_ts").and_then(Value::as_i64);
        match (ta, tb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
    });
    let soon_cut = now + 7 * 86400;
    for p in pkgs.iter_mut() {
        let exp = p.get("expire_ts").and_then(Value::as_i64);
        // 已过期（e <= now）不算「即将到期」——那是「已过期」，与 7 日内语义不同；
        // 二者共用一个布尔会把过期包伪装成即将到期
        p["expire_soon"] = json!(exp.map(|e| e > now && e < soon_cut).unwrap_or(false));
    }
}

/// 单账号取数 → 输出行（字段契约与 python fetch_account 一致）。
fn fetch_account(state: &AppState, agent: &ureq::Agent, acct: &Value) -> Value {
    let aid = acct.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let uid = acct.get("uid").and_then(Value::as_str).unwrap_or("");
    // python: nickname or uid[:8] or id
    let nick = acct.get("nickname").and_then(Value::as_str).unwrap_or("");
    let name = if !nick.is_empty() {
        nick.to_string()
    } else if !uid.is_empty() {
        uid.chars().take(8).collect()
    } else {
        aid.clone()
    };

    let creds = wb_common::effective_creds(state, &aid, uid);
    if creds.access_token.is_empty() {
        return json!({
            "user_id": aid, "name": name, "ok": false,
            "message": "无可用凭证", "balance": Value::Null,
            "packages": [], "source": "none",
        });
    }
    let (pkgs, balance, source, new_creds, diag) = fetch_credits_once(state, agent, &aid, &creds);
    // new_creds 已由 refresh_token_once_locked 内部落库（H-1），此处无须再 save
    if pkgs.is_empty() && balance.is_none() {
        // issue #298 P1-1：失败文案按错误类型细分——凭证级刷新被拒不叫「接口/网络」
        let message = if source == "auth_dead" {
            "凭证可能已失效（刷新被上游拒绝），请重新登录"
        } else {
            "积分查询失败（接口/网络）"
        };
        return json!({
            "user_id": aid, "name": name, "ok": false,
            "message": message, "balance": Value::Null,
            "packages": [], "source": source,
        });
    }
    // 诊断落日志（issue #179）：包明细空/到期回查失败/local_quota 降级此前完全静默
    if let Some(d) = &diag {
        fs_utils::app_log(
            &state.data_dir,
            &format!("[wb-credits] {name}({aid}) 包明细/到期诊断: {d}"),
        );
    }
    // ok=true 但包明细为空 → message 诚实标注（前端状态列透出；正常账号恒 null）
    let empty_packages = pkgs.is_empty() && balance.is_some();
    let empty_diag_top_level = diag
        .as_ref()
        .and_then(|d| d.get("top_level_balance"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut pkgs = pkgs;
    let balance = balance.unwrap_or_else(|| {
        pkgs.iter()
            .filter_map(|p| p.get("remaining").and_then(Value::as_f64))
            .sum()
    });
    // 明细收尾：体验版到期按自然月重算 → 按到期升序 → expire_soon（顺序即语义）
    finalize_packages(&mut pkgs, now_secs() as i64);
    // issue #260 差额兜底：余额 > Σ包明细（上游只给部分包打 PackageCode，其余积分只
    // 存在于 summary 分类汇总行/聚合容量）→ 旧接口补一轮明细；仍有差额时 message
    // 诚实标注（前端状态列透出 + 到期日历补汇总条目），不再静默少显。
    // 频控权衡：差额账号每轮实时刷新都会多发一次 legacy 请求（CACHE_TTL ≥10min +
    // 后台节流兜底）；上游稳定不打 code 时该请求恒空——「已知补不齐」的短周期记忆
    // 收益有限，暂不做。
    let mut diff_msg: Option<String> = None;
    if balance - packages_remaining_sum(&pkgs) > UNPACKED_DIFF_EPS {
        // 优先用主链路刷新后的凭证（new_creds）：中途刷新过 token 时旧凭证已失效，
        // 用它补明细只会 401 静默失败、误报差额
        let supp_creds = new_creds.as_ref().unwrap_or(&creds);
        let headers = wb_common::build_auth_headers(supp_creds, true);
        let old_url = billing_urls(&supp_creds.domain).3;
        let extra = supplement_from_legacy(agent, &headers, &old_url, &pkgs);
        let supplemented = !extra.is_empty();
        if supplemented {
            pkgs.extend(extra);
            // 追加包同样要过收尾三步（体验版重算/到期升序/expire_soon）
            finalize_packages(&mut pkgs, now_secs() as i64);
        }
        let diff = balance - packages_remaining_sum(&pkgs);
        // 包全空且补充无果时保留 issue #179 的专用 message（local_quota 降级/形状
        // 变化文案更具体），其余差额形态（含补充后仍有残余）用 #260 差额文案
        if diff > UNPACKED_DIFF_EPS && (!empty_packages || supplemented) {
            let msg = format!(
                "余额 {balance:.2} 与积分包明细合计 {sum:.2} 存在 {diff:.2} 差额（上游未下发对应逐包明细，到期日历以汇总条目兜底）",
                sum = balance - diff,
            );
            fs_utils::app_log(&state.data_dir, &format!("[wb-credits] {name}({aid}) {msg}"));
            diff_msg = Some(msg);
        }
    }
    let message = match diff_msg {
        Some(m) => json!(m),
        // 按补充后的实际状态判定（empty_packages 是补充前的旧值：补充成功补齐差额
        // 时包明细已非空，不能再报「包明细为空」文案）；balance 此处恒为 Some
        None if pkgs.is_empty() => json!(empty_packages_message(source, empty_diag_top_level)),
        None => Value::Null,
    };
    json!({
        "user_id": aid, "name": name, "ok": true, "balance": balance,
        "message": message, // 正常账号 null；包明细空（issue #179）/不全（issue #260）时诚实标注
        "packages": pkgs, "source": source, "fetched_at": fs_utils::now_ts(),
    })
}

fn filter_accounts(v: Value, uid: &str, key: &str) -> Value {
    let mut arr = v.as_array().cloned().unwrap_or_default();
    arr.retain(|a| a.get(key).and_then(Value::as_str) == Some(uid));
    Value::Array(arr)
}

/// 并行执行（≤workers 并发），结果与逐项耗时按**原序**回填；抽成泛型便于单测锁定
/// 「保序 + 确实并发」两条契约（f panic 就地捕获 → 槽位缺失返回 None，由调用方占位保序）。
fn parallel_ordered<T, R, F>(items: &[T], workers: usize, f: F) -> (Vec<Option<R>>, Vec<u128>)
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let workers = workers.clamp(1, items.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: std::sync::Mutex<Vec<Option<(R, u128)>>> =
        std::sync::Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let t0 = std::time::Instant::now();
                // panic 占位落实（2026-10-08 评审）：thread::scope 会向调用方传播未捕获
                // panic（令整轮取数 Err），此处就地捕获——单账号异常只占位失败行，
                // 对齐「单账号失败不拖垮整轮」语义
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&items[i])));
                let ms = t0.elapsed().as_millis();
                if let Ok(out) = out {
                    if let Ok(mut guard) = slots.lock() {
                        guard[i] = Some((out, ms));
                    }
                }
            });
        }
    });
    let mut results: Vec<Option<R>> = Vec::with_capacity(items.len());
    let mut durations: Vec<u128> = Vec::with_capacity(items.len());
    for slot in slots.into_inner().unwrap_or_else(|e| e.into_inner()) {
        match slot {
            Some((r, ms)) => {
                results.push(Some(r));
                durations.push(ms);
            }
            None => {
                results.push(None);
                durations.push(0);
            }
        }
    }
    (results, durations)
}

/// 全池取数（并发 ≤ MAX_FETCH_WORKERS），结果按账号原序返回；线程异常的账号占位为失败行，
/// 不让后续账号结果错位（对齐原有「单账号失败不拖垮整轮」语义）。
fn fetch_accounts_parallel(
    state: &AppState,
    agent: &ureq::Agent,
    accounts: &[Value],
) -> (Vec<Value>, Vec<u128>) {
    let (slots, durations) = parallel_ordered(accounts, MAX_FETCH_WORKERS, |acct| {
        fetch_account(state, agent, acct)
    });
    let rows = slots
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            r.unwrap_or_else(|| {
                json!({
                    "user_id": accounts[i].get("id").cloned().unwrap_or(json!("")),
                    "name": accounts[i].get("nickname").cloned().unwrap_or(json!("")),
                    "ok": false,
                    "message": "取数任务异常退出",
                    "balance": Value::Null,
                    "packages": [],
                    "source": "none",
                })
            })
        })
        .collect();
    (rows, durations)
}

/// 积分查询主入口（对齐 python main）：缓存 → 全池/单账号取数 → stale-on-error →
/// 回写缓存。返回值即原 python stdout 末行 JSON（credits.rs 消费契约）。
pub fn fetch_credits(state: &AppState, user_id: Option<&str>, fresh: bool) -> Result<Value, String> {
    let agent = http_agent(30);
    let store = crate::store::db(&state.data_dir);
    let cache: Value = store.kv_get("workbuddy_credits_cache");
    let fetched_ts = cache.get("fetched_ts").and_then(Value::as_f64).unwrap_or(0.0);
    let cache_ok = fetched_ts > 0.0;

    if !fresh && cache_ok && now_secs() - fetched_ts < CACHE_TTL_SECS {
        let cached_accounts = cache.get("accounts").cloned().unwrap_or(json!([]));
        let accounts = match user_id {
            Some(uid) => filter_accounts(cached_accounts, uid, "user_id"),
            None => cached_accounts,
        };
        return Ok(json!({"ok": true, "cached": true, "accounts": accounts}));
    }

    let pool: Value = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
    let mut accounts: Vec<Value> = pool
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(uid) = user_id {
        accounts.retain(|a| a.get("id").and_then(Value::as_str) == Some(uid));
    }

    let t_all = std::time::Instant::now();
    let (results, durations) = fetch_accounts_parallel(state, &agent, &accounts);
    if !accounts.is_empty() {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "[wb-credits] 取数 {} 账号 共 {}ms（并发 {} 路；逐账号 {}ms）",
                accounts.len(),
                t_all.elapsed().as_millis(),
                accounts.len().min(MAX_FETCH_WORKERS),
                durations
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join("/"),
            ),
        );
    }

    // stale-on-error（F-59）：刷新失败（全部账号 ok=false）且存在历史缓存 →
    // 回退输出过期缓存并标注 stale=true，不让看板空屏。
    // 同时不把全失败结果写回缓存（否则摧毁下次回退的数据源）。
    let all_failed = !results.is_empty()
        && results
            .iter()
            .all(|r| r.get("ok").and_then(Value::as_bool) != Some(true));
    if all_failed && cache_ok {
        let cached_accounts = cache.get("accounts").cloned().unwrap_or(json!([]));
        let filtered = match user_id {
            Some(uid) => filter_accounts(cached_accounts, uid, "user_id"),
            None => cached_accounts,
        };
        if filtered.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            return Ok(json!({"ok": true, "cached": true, "stale": true, "accounts": filtered}));
        }
    }

    let any_ok = results
        .iter()
        .any(|r| r.get("ok").and_then(Value::as_bool) == Some(true));
    let total_balance: f64 = results
        .iter()
        .filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| r.get("balance").and_then(Value::as_f64))
        .sum();
    let out = json!({
        "ok": true, "cached": false, "accounts": results, "total_balance": total_balance,
    });
    // 缓存回写（池级）：至少一个账号成功才回写，全失败保留旧缓存作回退数据源。
    // 单账号过滤路径（user_id=Some）不回写——结果只是池级缓存的子集（目标账号
    // 不存在时为空集），回写会在 TTL 内把池级缓存污染成残缺/空列表，
    // 之后不带 uid 的池级查询会命中并返回空账号
    if user_id.is_none() && (any_ok || results.is_empty()) {
        let _ = store.kv_set(
            "workbuddy_credits_cache",
            &json!({
                "fetched_ts": now_secs(),
                "fetched_at": fs_utils::now_ts(),
                "accounts": out.get("accounts").cloned().unwrap_or(json!([])),
            }),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod wb_credits_tests {
    use super::*;

    #[test]
    fn to_ts_handles_timestamps_and_dates() {
        // 毫秒 → 秒
        assert_eq!(to_ts(Some(&json!(1_700_000_000_000i64))), Some(1_700_000_000));
        // 秒
        assert_eq!(to_ts(Some(&json!(1_700_000_000i64))), Some(1_700_000_000));
        // 过小（剩余量）非时间戳
        assert_eq!(to_ts(Some(&json!(123.0))), None);
        // ISO 字符串（Z 后缀 → RFC3339）
        assert_eq!(to_ts(Some(&json!("2099-12-31T23:59:59Z"))).is_some(), true);
        // 纯日期 → 23:59:59（UTC+8）
        let ts = to_ts(Some(&json!("2099-12-31"))).unwrap();
        let s = fmt_ts(ts);
        assert_eq!(s, "2099-12-31 23:59:59");
        // 日期分隔符变体
        assert!(to_ts(Some(&json!("2099/12/31"))).is_some());
        // 布尔/空串拒绝
        assert_eq!(to_ts(Some(&json!(true))), None);
        assert_eq!(to_ts(Some(&json!(""))), None);
    }

    #[test]
    fn packages_from_walks_nested_paths() {
        // data.data.Accounts 双层信封嵌套（F-20 的 6 种路径之一）
        let body = json!({
            "data": {
                "data": {
                    "Accounts": [
                        {
                            "PackageName": "体验包",
                            "PackageCode": "p_free",
                            "CycleCapacitySize": 100,
                            "CycleCapacityRemainPrecise": 37.5,
                            "PackageEndTime": 1_700_000_000_000i64,
                            "UsedCapacity": 62.5,
                        }
                    ]
                }
            }
        });
        let pkgs = packages_from(&body);
        assert_eq!(pkgs.len(), 1);
        let p = &pkgs[0];
        assert_eq!(p.get("name").and_then(Value::as_str), Some("体验包"));
        assert_eq!(p.get("code").and_then(Value::as_str), Some("p_free"));
        assert_eq!(p.get("remaining").and_then(Value::as_f64), Some(37.5));
        assert_eq!(p.get("total").and_then(Value::as_f64), Some(100.0));
        assert_eq!(p.get("used").and_then(Value::as_f64), Some(62.5));
        // 毫秒时间戳 → expire_ts 有值，end_time 统一形态
        assert_eq!(p.get("expire_ts").and_then(Value::as_i64), Some(1_700_000_000));
        assert_eq!(
            p.get("end_time").and_then(Value::as_str),
            Some("2023-11-15 06:13:20")
        );
    }

    #[test]
    fn remaining_falls_back_to_total_minus_used() {
        let pkg = json!({"CycleTotalCapacity": 200.0, "UsedCapacity": 50.0});
        assert_eq!(remaining_of(&pkg, total_of(&pkg)), Some(150.0));
        // 倒推不为负
        let pkg2 = json!({"CycleTotalCapacity": 10.0, "UsedCapacity": 90.0});
        assert_eq!(remaining_of(&pkg2, total_of(&pkg2)), Some(0.0));
    }

    #[test]
    fn balance_from_summary_prefers_top_level() {
        assert_eq!(
            balance_from_summary(&json!({"RemainingCapacity": 88.0})),
            Some(88.0)
        );
        // 新结构：Packages[] 各包 CycleRemainCapacity 求和
        let body = json!({"data": {"Packages": [
            {"CycleRemainCapacity": 10.0}, {"CycleRemainCapacity": 32.0}
        ]}});
        assert_eq!(balance_from_summary(&body), Some(42.0));
    }

    #[test]
    fn balance_from_summary_no_double_count_with_packages() {
        // issue #120 翻倍形态：聚合父字段与 Packages[] 明细并存 → 仅按明细求和
        //（修复前：父 800 + 包 500+300 = 1600 = 2× 真实余额，签到差值兜底随之翻倍）
        let body = json!({"data": {
            "CycleRemainCapacity": 800.0,
            "Packages": [
                {"PackageCode": "p_a", "CycleRemainCapacity": 500.0},
                {"PackageCode": "p_b", "CycleRemainCapacity": 300.0}
            ]
        }});
        assert_eq!(balance_from_summary(&body), Some(800.0));
        // 全部无 PackageCode 的旧形态：回退全量和（原行为不变）
        let legacy = json!({"data": {
            "CycleRemainCapacity": 30.0,
            "Accounts": [{"RemainingCapacity": 10.0}]
        }});
        assert_eq!(balance_from_summary(&legacy), Some(40.0));
    }

    /// 分类汇总行（无 code，数值是同类明细包的合计）不得出现在积分包列表里。
    /// 余额在 M3 之后已只加明细包，但包列表仍会把汇总行当包（实测包数多出 4 条）。
    #[test]
    fn summary_rows_not_listed_as_packages() {
        let body = json!({"data": {
            "Packages": [
                {"PackageCode": "p_reward", "PackageName": "裂变包",
                 "CycleRemainCapacity": 100.0, "CycleTotalCapacity": 100.0},
                {"PackageCode": "p_base", "PackageName": "基础包",
                 "CycleRemainCapacity": 50.5, "CycleTotalCapacity": 50.5}
            ],
            "Summary": [
                {"Name": "平台奖励积分", "CycleRemainCapacity": 100.0},
                {"Name": "套餐基础积分", "CycleRemainCapacity": 50.5}
            ]
        }});
        assert_eq!(packages_from(&body).len(), 2, "汇总行不是积分包");
        assert_eq!(balance_from_summary(&body), Some(150.5));
    }

    /// 顶层无余额字段时，不能把某个包的 remaining 当成总余额
    ///（`fs_utils::dig` 只沿 ENVELOPE_KEYS 信封键 + 数组逐层下钻，`data.Packages[]`
    /// 内的包级容量键不会被命中——首个候选即顶层余额字段，不存在「抢先返回包值」）。
    #[test]
    fn balance_does_not_use_single_package_as_total() {
        let body = json!({"data": {"Packages": [
            {"PackageCode": "p_a", "RemainingCapacity": 100.0},
            {"PackageCode": "p_b", "RemainingCapacity": 50.0}
        ]}});
        assert_eq!(balance_from_summary(&body), Some(150.0));
    }

    /// 混排形态：带 code 明细包 + 无 code 但**不是**已知分类汇总行的真实包，
    /// 后者必须保留（只按 code 过滤会少计），余额与包列表同口径。
    #[test]
    fn mixed_uncoded_real_package_is_kept() {
        let body = json!({"data": {"Packages": [
            {"PackageCode": "p_a", "PackageName": "裂变包", "CycleRemainCapacity": 100.0},
            {"PackageName": "老结构体验包", "CycleRemainCapacity": 50.0}
        ]}});
        assert_eq!(packages_from(&body).len(), 2, "无 code 真实包不应被丢弃");
        assert_eq!(balance_from_summary(&body), Some(150.0));
    }

    /// PackageCode 为数值型（上游序列化差异）时同样算明细包，
    /// 不能误判为无 code 汇总行而丢弃。
    #[test]
    fn numeric_package_code_counts_as_detail() {
        let body = json!({"data": {"Packages": [
            {"PackageCode": 123456, "PackageName": "裂变包", "CycleRemainCapacity": 100.0},
            {"PackageCode": "p_b", "PackageName": "基础包", "CycleRemainCapacity": 20.0},
            {"Name": "平台奖励积分", "CycleRemainCapacity": 120.0}
        ]}});
        assert_eq!(packages_from(&body).len(), 2);
        assert_eq!(balance_from_summary(&body), Some(120.0));
    }

    /// 明细包只带总量、没有剩余（上游换字段名/新口径）时宁缺勿错：不得回退
    /// 「全量和」把分类汇总行加回来（那是翻倍的另一种触发路径）。
    #[test]
    fn unreadable_details_do_not_fall_back_to_summary_rows() {
        let body = json!({"data": {
            "Packages": [{"PackageCode": "p_a", "PackageName": "裂变包", "CapacitySize": 100.0}],
            "Summary": [{"Name": "平台奖励积分", "CycleRemainCapacity": 100.0}]
        }});
        assert_eq!(balance_from_summary(&body), None);
    }

    /// issue #120 评论区 5 账号实测形态（回归锁定）：聚合父字段与明细并存 + 无 code
    /// 分类汇总行「平台奖励积分」（== coded Σ）+「套餐基础积分 ↔ CodeBuddy个人体验版」
    /// 同值双口径对 → coded Σ + 体验版值；汇总行/父容器不进包列表。
    #[test]
    fn balance_from_summary_issue120_comment_shape() {
        let body = json!({"data": {
            "CycleRemainCapacity": 1386.5,
            "Packages": [
                {"PackageName": "每日签到裂变包", "PackageCode": "TCACA_code_007_a",
                 "CycleRemainCapacity": 1200.0},
                {"PackageName": "平台奖励积分", "CycleRemainCapacity": 1200.0},
                {"PackageName": "套餐基础积分", "CycleRemainCapacity": 186.5},
                {"PackageName": "CodeBuddy个人体验版", "CycleRemainCapacity": 186.5}
            ]
        }});
        assert_eq!(balance_from_summary(&body), Some(1386.5));
        assert_eq!(packages_from(&body).len(), 2, "汇总行与父容器不是积分包");
    }

    #[test]
    fn balance_from_summary_uncoded_pair_and_aggregate() {
        // issue #120 评论区 5 账号实测形态：coded 明细 + 无 code「聚合父包」
        //（== coded Σ，不计）+「套餐基础积分 ↔ 个人体验版」同值双口径（只计
        // 其一）→ coded Σ + 套餐值，而非漏算套餐
        let body = json!({"data": {"Packages": [
            {"PackageName": "每日签到裂变包", "PackageCode": "TCACA_code_007_a", "CycleRemainCapacity": 1200.0},
            {"PackageName": "平台奖励积分", "CycleRemainCapacity": 1200.0},
            {"PackageName": "套餐基础积分", "CycleRemainCapacity": 186.5},
            {"PackageName": "CodeBuddy个人体验版", "CycleRemainCapacity": 186.5}
        ]}});
        assert_eq!(balance_from_summary(&body), Some(1386.5));
        // 已知汇总行一律不计（它本身就是同类明细的合计视图，无明细可对照也不放行——
        // 按值放行在「子集合计」形态下必然翻倍，见 category_summary_subtotal_…）；
        // 未识别的无 code 真实包保留（42.5），不按值去重（见 balance_equals_… 末形态）
        let distinct = json!({"data": {"Packages": [
            {"PackageCode": "p_a", "CycleRemainCapacity": 500.0},
            {"PackageName": "平台奖励积分", "CycleRemainCapacity": 500.0},
            {"PackageName": "套餐基础积分", "CycleRemainCapacity": 186.5},
            {"PackageName": "其他权益包", "CycleRemainCapacity": 42.5}
        ]}});
        assert_eq!(balance_from_summary(&distinct), Some(542.5));
    }

    /// 分类汇总行是**多个明细的子集合计**：既不等 coded Σ，也不等任何单条明细，
    /// 按值判重漏杀 → 余额被再加一遍（实测该形态下余额约为明细合计的 2 倍，
    /// 多出来的正是「平台奖励积分 = 裂变 + 拉新」这条子集合计）。
    #[test]
    fn category_summary_subtotal_does_not_double_count() {
        let body = json!({"data": {
            "CycleRemainCapacity": 9862.36,
            "Packages": [
                {"PackageCode": "p_share", "PackageName": "个人版国内运营裂变包",
                 "CycleRemainCapacity": 9000.0},
                {"PackageCode": "p_share", "PackageName": "个人版国内运营裂变包",
                 "CycleRemainCapacity": 162.36},
                {"PackageCode": "p_new", "PackageName": "个人版拉新权益包",
                 "CycleRemainCapacity": 50.0},
                {"PackageCode": "p_new", "PackageName": "个人版拉新权益包",
                 "CycleRemainCapacity": 150.0},
                {"PackageCode": "p_free", "PackageName": "CodeBuddy个人体验版",
                 "CycleRemainCapacity": 500.0},
                // 分类汇总行：裂变 + 拉新 两个分类的合计（9162.36 + 200）
                {"PackageName": "平台奖励积分", "CycleRemainCapacity": 9362.36},
                // 与单条明细同值
                {"PackageName": "套餐基础积分", "CycleRemainCapacity": 500.0}
            ]
        }});
        assert_eq!(balance_from_summary(&body), Some(9862.36));
        assert_eq!(packages_from(&body).len(), 5, "只有明细包进列表");
    }

    /// 余额必须恒等于包列表（悬停明细）的合计：两条口径共用一个跳过谓词、
    /// 都不做按值去重，任何「余额 ≠ 明细合计」的形态都是回归。
    #[test]
    fn balance_equals_sum_of_listed_packages() {
        let shapes = [
            json!({"data": {"Packages": [
                {"PackageCode": "p_a", "CycleRemainCapacity": 1200.0},
                {"PackageName": "平台奖励积分", "CycleRemainCapacity": 1200.0},
                {"PackageName": "套餐基础积分", "CycleRemainCapacity": 186.5},
                {"PackageName": "CodeBuddy个人体验版", "CycleRemainCapacity": 186.5}
            ]}}),
            json!({"data": {
                "CycleRemainCapacity": 9862.36,
                "Packages": [
                    {"PackageCode": "p_a", "CycleRemainCapacity": 9162.36},
                    {"PackageCode": "p_b", "CycleRemainCapacity": 200.0},
                    {"PackageCode": "p_c", "CycleRemainCapacity": 500.0},
                    {"PackageName": "平台奖励积分", "CycleRemainCapacity": 9362.36}
                ]
            }}),
            json!({"data": {"Packages": [
                {"PackageCode": "p_a", "PackageName": "裂变包", "CycleRemainCapacity": 100.0},
                {"PackageName": "旧结构体验包", "CycleRemainCapacity": 20.0}
            ]}}),
            json!({"data": {"Accounts": [
                {"PackageName": "体验包", "RemainingCapacity": 37.5}
            ]}}),
            // 同值无 code 对（2026-11-01 审查修正的盲区）：按值去重曾让余额少计
            // 一条（150 vs 200）且与列表口径分裂——不按值去重后余额恒等明细合计
            json!({"data": {"Packages": [
                {"PackageCode": "p_a", "CycleRemainCapacity": 100.0},
                {"PackageName": "旧结构包A", "CycleRemainCapacity": 50.0},
                {"PackageName": "旧结构包B", "CycleRemainCapacity": 50.0}
            ]}}),
        ];
        for body in shapes {
            let sum: f64 = packages_from(&body)
                .iter()
                .filter_map(|p| p.get("remaining").and_then(Value::as_f64))
                .sum();
            assert_eq!(
                balance_from_summary(&body),
                Some(sum),
                "余额与明细合计必须一致（body={body}）"
            );
        }
    }

    /// 上游分包多数不带 UsedCapacity：缺省落 0 会让明细每行都显示「已用 0.00」
    ///（remaining=0 / total=1500 也显示 0），改按「总额 − 剩余」倒推（不为负）。
    #[test]
    fn used_falls_back_to_total_minus_remaining() {
        let body = json!({"data": {"Packages": [
            {"PackageCode": "p_a", "CycleRemainCapacity": 0.0, "CycleTotalCapacity": 1500.0},
            {"PackageCode": "p_b", "CycleRemainCapacity": 100.0, "CycleTotalCapacity": 100.0},
            {"PackageCode": "p_c", "CycleRemainCapacity": 5.0, "CycleTotalCapacity": 10.0,
             "UsedCapacity": 4.0}
        ]}});
        let pkgs = packages_from(&body);
        assert_eq!(pkgs[0]["used"], json!(1500.0));
        assert_eq!(pkgs[1]["used"], json!(0.0));
        assert_eq!(pkgs[2]["used"], json!(4.0), "上游给了已用就不要倒推");
    }

    /// 体验版按月下发：到期是次月 1 日 00:00（UTC+8），不是上游给的包本体 10 年有效期。
    #[test]
    fn next_month_start_ts_rolls_to_first_day() {
        let at = |s: &str| to_ts(Some(&json!(s))).unwrap();
        // 月中 / 月末 / 12 月跨年
        assert_eq!(
            next_month_start_ts(at("2026-11-01 10:00:00")),
            at("2026-12-01 00:00:00")
        );
        assert_eq!(
            next_month_start_ts(at("2026-11-30 23:59:00")),
            at("2026-12-01 00:00:00")
        );
        assert_eq!(
            next_month_start_ts(at("2026-12-15 08:00:00")),
            at("2027-01-01 00:00:00")
        );
    }

    #[test]
    fn trial_package_expire_is_rewritten_and_resorted() {
        let now = to_ts(Some(&json!("2026-11-01 10:00:00"))).unwrap();
        let next_month = to_ts(Some(&json!("2026-12-01 00:00:00"))).unwrap();
        let mut pkgs = vec![
            json!({"name": "CodeBuddy个人体验版", "remaining": 500.0,
                   "expire_ts": to_ts(Some(&json!("2035-01-23 10:00:00"))), "expire_soon": false}),
            json!({"name": "个人版国内运营裂变包", "remaining": 100.0,
                   "expire_ts": to_ts(Some(&json!("2026-11-05 00:00:00"))), "expire_soon": false}),
        ];
        finalize_packages(&mut pkgs, now);
        assert_eq!(pkgs[0]["name"], json!("个人版国内运营裂变包"), "按纠正后的到期升序");
        assert_eq!(pkgs[1]["expire_ts"], json!(next_month), "体验版到期改为次月 1 日 00:00");
        assert_eq!(pkgs[1]["expire_soon"], json!(false), "次月到期不算 7 日内");
        assert_eq!(pkgs[0]["expire_soon"], json!(true));
    }

    /// 体验版改写取 min(原值, 次月 1 日)：限时体验包真实到期早于次月 1 日时保留原值，
    /// 不得被推迟（否则「即将到期」延后触发、到期日历失真）。
    #[test]
    fn trial_package_with_earlier_real_expire_is_kept() {
        let now = to_ts(Some(&json!("2026-11-01 10:00:00"))).unwrap();
        let real_expire = to_ts(Some(&json!("2026-11-10 00:00:00"))).unwrap();
        let mut pkgs = vec![json!({"name": "限时体验版", "remaining": 500.0,
               "expire_ts": real_expire, "expire_soon": false})];
        finalize_packages(&mut pkgs, now);
        assert_eq!(pkgs[0]["expire_ts"], json!(real_expire), "更早的真实到期不被改写");
        assert_eq!(pkgs[0]["expire_soon"], json!(false), "距 now 9 日 > 7 日，不算即将到期");
    }

    /// 已过期（expire_ts <= now）不算「即将到期」：那是「已过期」，与 7 日内语义不同。
    #[test]
    fn expired_package_is_not_marked_expire_soon() {
        let now = to_ts(Some(&json!("2026-11-01 10:00:00"))).unwrap();
        let past = to_ts(Some(&json!("2026-10-30 00:00:00"))).unwrap();
        let future = to_ts(Some(&json!("2026-11-05 00:00:00"))).unwrap();
        let mut pkgs = vec![
            json!({"name": "已过期包", "remaining": 1.0, "expire_ts": past, "expire_soon": false}),
            json!({"name": "即将到期包", "remaining": 1.0, "expire_ts": future, "expire_soon": false}),
        ];
        finalize_packages(&mut pkgs, now);
        assert_eq!(pkgs[0]["expire_soon"], json!(false), "已过期不算即将到期");
        assert_eq!(pkgs[1]["expire_soon"], json!(true));
    }

    /// 审查 #9 回归：无 code 项同值判重不得吞掉真实独立同值包——非汇总行且
    /// 不同名的两个无 code 包即使同值也必须都计（修复前按值去重只计其一）。
    #[test]
    fn uncoded_same_value_distinct_names_both_counted() {
        let body = json!({"data": {"Packages": [
            {"PackageCode": "p_a", "CycleRemainCapacity": 500.0},
            {"PackageName": "权益包A", "CycleRemainCapacity": 186.5},
            {"PackageName": "权益包B", "CycleRemainCapacity": 186.5}
        ]}});
        assert_eq!(balance_from_summary(&body), Some(873.0));
    }

    /// 双视图对与顺序无关：体验版在前、汇总行在后（新项是汇总行）同样只计其一。
    #[test]
    fn uncoded_summary_pair_dedup_order_independent() {
        let body = json!({"data": {"Packages": [
            {"PackageCode": "p_a", "CycleRemainCapacity": 1200.0},
            {"PackageName": "CodeBuddy个人体验版", "CycleRemainCapacity": 186.5},
            {"PackageName": "套餐基础积分", "CycleRemainCapacity": 186.5}
        ]}});
        assert_eq!(balance_from_summary(&body), Some(1386.5));
    }

    #[test]
    fn package_codes_dedup_preserve_order() {
        let body = json!({"data": {"Accounts": [
            {"PackageCode": "p_b", "CapacitySize": 1},
            {"PackageCode": "p_a", "CapacitySize": 1},
            {"PackageCode": "p_b", "CapacitySize": 2},
        ]}});
        assert_eq!(package_codes_from(&body), vec!["p_b", "p_a"]);
    }

    // ── issue #179 诊断（包明细空/到期回查失败不再静默）─────────────────────

    /// 骨架：长字符串截断为长度标记，数组取前 2 个元素（防日志膨胀）
    #[test]
    fn shape_skeleton_truncates_and_caps() {
        let v = json!({
            "long": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "arr": [1, 2, 3, 4, 5],
        });
        let s = shape_skeleton(&v, 0);
        assert_eq!(s["long"], json!("str(len=42)"));
        assert_eq!(s["arr"].as_array().unwrap().len(), 2);
    }

    /// 顶层余额链命中判定：旧结构顶层字段 / 新结构内嵌小写键均命中；仅明细包响应不误报
    #[test]
    fn top_level_balance_hit_distinguishes_sources() {
        assert!(top_level_balance_hit(&json!({"data": {"RemainingCapacity": 100}})));
        assert!(top_level_balance_hit(&json!({"Balance": 5})));
        assert!(!top_level_balance_hit(&json!({
            "data": {"Packages": [{"PackageCode": "p", "CycleRemainCapacity": 10}]}
        })));
    }

    /// 「总分在、包空」诊断：携带骨架 + 解析计数（walk/coded/skipped）
    #[test]
    fn packages_diag_reports_counts_and_shape() {
        let body = json!({"data": {"SomeNewContainer": [
            {"PackageCode": "p_a", "CapacitySize": 10},
            {"PackageName": "平台奖励积分", "UsedCapacity": 3},
        ]}});
        let d = packages_diag(Some(&body), 200, 0, 0, 0, true);
        assert_eq!(d["walk_dicts"], json!(2), "CapacitySize/UsedCapacity 均命中容量键集");
        assert_eq!(d["coded_dicts"], json!(1));
        assert_eq!(d["skipped_dicts"], json!(1), "黑名单汇总行被跳过");
        assert_eq!(d["top_level_balance"], json!(false), "body 无顶层余额字段，不误报");
        let shape = d["shape"].to_string();
        assert!(shape.contains("SomeNewContainer"), "骨架暴露新容器名供定位");
        // 带顶层余额字段的形态（上游形状变化候选）：命中标记为 true
        let d2 = packages_diag(
            Some(&json!({"data": {"remaining": 100, "Foo": []}})),
            200,
            0,
            0,
            0,
            true,
        );
        assert_eq!(d2["top_level_balance"], json!(true));
    }

    /// ok=true 且包空时的诚实 message：local_quota 降级 / 顶层余额 / 通用三态
    #[test]
    fn empty_packages_message_variants() {
        assert!(empty_packages_message("local_quota", false).contains("本机客户端兜底"));
        assert!(empty_packages_message("cloud", true).contains("上游响应形状可能变化"));
        assert!(empty_packages_message("cloud", false).contains("app.log"));
    }

    // ── issue #260 差额兜底：剩余合计 / 补充包去重 ─────────────────────

    #[test]
    fn packages_remaining_sum_sums_remaining_and_treats_missing_as_zero() {
        let pkgs = vec![
            json!({"name": "a", "remaining": 500.0}),
            json!({"name": "b", "remaining": 60.25}),
            json!({"name": "c"}), // remaining 缺失按 0
        ];
        assert!((packages_remaining_sum(&pkgs) - 560.25).abs() < 1e-9);
        assert_eq!(packages_remaining_sum(&[]), 0.0);
    }

    #[test]
    fn dedup_supplement_candidates_skips_dup_and_drained() {
        let existing = vec![
            json!({"name": "CodeBuddy个人体验版", "code": "p_free", "remaining": 500.0}),
        ];
        let candidates = vec![
            // 同 code：跳过（上游两接口同包）
            json!({"name": "体验版", "code": "p_free", "remaining": 500.0}),
            // 同 (name, remaining) 且无 code：兜底去重跳过
            json!({"name": "CodeBuddy个人体验版", "remaining": 500.0}),
            // 已用完：不补
            json!({"name": "旧包", "remaining": 0.0}),
            // 新包：保留
            json!({"name": "裂变包", "remaining": 1200.0}),
            // 同名不同剩余：视为新包保留（弱键允许的误放行，宁多勿少显）
            json!({"name": "CodeBuddy个人体验版", "remaining": 186.5}),
        ];
        let out = dedup_supplement_candidates(&existing, candidates);
        assert_eq!(out.len(), 2, "只保留 裂变包 与 同名不同剩余 两条");
        assert_eq!(out[0]["name"], json!("裂变包"));
        assert_eq!(out[1]["remaining"], json!(186.5));
    }

    #[test]
    fn dedup_supplement_candidates_dedupes_within_candidates() {
        // 旧接口响应内部同包出现两次（一次带 code 一次不带）→ 只保留编码版一条；
        // 无 code 候选相互去重；编码候选优于命名冲突（先收带 code 版）
        let existing = vec![json!({"name": "A", "code": "c1", "remaining": 100.0})];
        let candidates = vec![
            json!({"name": "B", "code": "c2", "remaining": 50.0}),
            json!({"name": "B", "remaining": 50.0}),
            json!({"name": "B", "code": "c2", "remaining": 50.0}),
            json!({"name": "C", "remaining": 7.0}),
            json!({"name": "C", "remaining": 7.0}),
        ];
        let out = dedup_supplement_candidates(&existing, candidates);
        assert_eq!(out.len(), 2, "只保留编码版 B 与 C");
        assert_eq!(out[0]["code"], json!("c2"));
        assert_eq!(out[1]["name"], json!("C"));
    }

    /// 弱键含 expire_ts（审查问题9 回归）：同名同剩余但不同到期的两张真实双包
    /// 不再被 (name, remaining) 误判为同一张漏补；双侧 expire_ts 缺省退化原口径
    #[test]
    fn dedup_supplement_candidates_distinguishes_same_name_by_expire_ts() {
        let existing = vec![json!({
            "name": "裂变包", "remaining": 100.0, "expire_ts": 1_800_000_000i64
        })];
        let candidates = vec![
            // 同 (name, remaining, expire_ts)：兜底去重跳过
            json!({"name": "裂变包", "remaining": 100.0, "expire_ts": 1_800_000_000i64}),
            // 同 (name, remaining) 但 expire_ts 不同：真实双包，保留
            json!({"name": "裂变包", "remaining": 100.0, "expire_ts": 1_900_000_000i64}),
            // 候选缺 expire_ts vs existing 有值：键不同，保留（宁多勿少显）
            json!({"name": "裂变包", "remaining": 100.0}),
        ];
        let out = dedup_supplement_candidates(&existing, candidates);
        assert_eq!(out.len(), 2, "不同到期的双包与缺到期候选均保留");
        assert_eq!(out[0]["expire_ts"], json!(1_900_000_000i64));
        assert_eq!(out[1].get("expire_ts"), None);
        // 双侧缺 expire_ts（旧接口无到期字段形态）：退化原 (name, remaining) 口径
        let plain_existing = vec![json!({"name": "旧包", "remaining": 50.0})];
        let plain_candidates = vec![json!({"name": "旧包", "remaining": 50.0})];
        let out2 = dedup_supplement_candidates(&plain_existing, plain_candidates);
        assert!(out2.is_empty(), "双侧缺省退化原口径：同名同剩余仍去重");
    }

    // ── 并发取数 / SWR 缓存三态（2026-10-08 提速修订）────────────────────

    fn temp_state(tag: &str) -> AppState {
        let dir = std::env::temp_dir().join(format!("aiwork_wbcredits_{tag}_{}", std::process::id()));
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

    #[test]
    fn 并行取数保序且确实并发() {
        let items: Vec<u32> = (0..8).collect();
        let live = std::sync::atomic::AtomicUsize::new(0);
        let max_live = std::sync::atomic::AtomicUsize::new(0);
        let (out, durations) = parallel_ordered(&items, 4, |x| {
            let cur = live.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            max_live.fetch_max(cur, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            x * 2
        });
        let out: Vec<u32> = out.into_iter().map(|v| v.expect("槽位应齐全")).collect();
        assert_eq!(out, vec![0, 2, 4, 6, 8, 10, 12, 14], "结果必须按原序回填");
        assert_eq!(durations.len(), 8);
        assert!(
            max_live.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "应观察到并发执行（≥2 路同时在跑）"
        );
    }

    #[test]
    fn 并发取数panic占位不传播() {
        // 2026-10-08 评审：f panic 必须就地捕获占位 None——thread::scope 会传播未捕获
        // panic，若不捕获则单账号异常令整轮取数 Err（占位语义回归锁定）
        let items: Vec<u32> = vec![1, 2, 3];
        let (out, durations) = parallel_ordered(&items, 2, |x| {
            if *x == 2 {
                panic!("模拟单账号取数异常");
            }
            x * 10
        });
        assert_eq!(out[0], Some(10));
        assert!(out[1].is_none(), "panic 项应占位 None");
        assert_eq!(out[2], Some(30));
        assert_eq!(durations[1], 0, "panic 项耗时占位 0");
    }

    #[test]
    fn 缓存过期才先回旧值() {
        let st = temp_state("stale_reply");
        let store = crate::store::db(&st.data_dir);
        // 无缓存 → None（交调用方同步拉）
        assert!(stale_reply(&st, None).is_none());
        // TTL 内 → None（照常命中缓存，无需转后台）
        let _ = store.kv_set(
            "workbuddy_credits_cache",
            &json!({"fetched_ts": now_secs() - 60.0, "accounts": [{"user_id": "u1", "balance": 1.0}]}),
        );
        assert!(stale_reply(&st, None).is_none());
        // 过期 → 先回旧值 + refreshing 标记；不打 stale
        //（stale 是 F-59「刷新失败回退」语义，SWR 只是转后台刷新，并未失败）
        let _ = store.kv_set(
            "workbuddy_credits_cache",
            &json!({
                "fetched_ts": now_secs() - CACHE_TTL_SECS - 1.0,
                "accounts": [{"user_id": "u1", "balance": 1.0}],
            }),
        );
        let reply = stale_reply(&st, None).expect("过期缓存应能先回旧值");
        assert_eq!(reply["cached"], json!(true));
        assert_eq!(reply["refreshing"], json!(true));
        assert!(reply.get("stale").is_none(), "SWR 回旧值不应打 stale");
        assert_eq!(reply["accounts"].as_array().unwrap().len(), 1);
        // 单账号过滤：命中 1 条；未命中 → None（回空旧值无意义，交调用方同步拉全量）
        assert_eq!(
            stale_reply(&st, Some("u1")).unwrap()["accounts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            stale_reply(&st, Some("nope")).is_none(),
            "uid 未命中不回空旧值，交调用方同步拉取"
        );
        // 账号明细为空的缓存视为无缓存 → None（无数据可展示，只能同步拉）
        let _ = store.kv_set(
            "workbuddy_credits_cache",
            &json!({"fetched_ts": now_secs(), "accounts": []}),
        );
        assert!(stale_reply(&st, None).is_none());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }
}
