//! Trae Work 积分消耗历史（`POST /trae/api/v1/pay/query_user_usage_group_by_session`）。
//!
//! 此前积分看板的「消耗」口径是 credits_daily 快照的余额差值推算（含签到获得等噪声）；
//! 本模块改为直连接口拉取会话级用量（credits_float / model_name / token 明细），按本地
//! 自然日聚合落盘 data/usage_history.json，供积分趋势图查询展示。
//!
//! 增量语义（避免重复计数）：
//! - 首次拉取（无缓存）：全量拉取近一年（FULL_PULL_DAYS）；
//! - 后续拉取（fresh=true）：从「上次拉取 end_time 所在本地日的 00:00」起重拉，
//!   并**替换**缓存中该日期及之后的日聚合（当天多次拉取不叠加；更早的历史保持不动）；
//! - fresh=false：纯缓存读取，零网络。
//!
//! 请求形态（2026-09-13 代理日志实测）：
//! `{"start_time":<unix秒>,"end_time":<unix秒>,"page_size":N,"page_num":1,"usage_type":[7]}`
//! 响应：`{"total":<会话总数>,"user_usage_group_by_sessions":[{usage_time, credits_float,
//! model_name, extra_info:{input_token,output_token,cache_read_token}, ...}]}`
//!
//! 双源分段（issue #296，2026-12-22 起）：旧接口漏计新客户端用量，该本地日（含）起改用
//! 新接口 query_user_usage_primary/detail（完整口径，实测与 window 总量对账吻合）；
//! 之前日期仍走旧接口（token/preview/mode 等明细仅旧接口提供）。切换日前历史缓存零迁移。
//! v2 特性差异：cursor 分页（非 page_num）、page_size 上限 20、时间为毫秒、模型为 models[]、
//! 无 token/preview/mode/cost_money 字段（前端已有空值兜底）；跨天会话按天查询返回当天
//! 消耗，故 v2 按本地日逐日查询，正好匹配本模块 per-day 存储模型。
//!
//! 凭证红线：JWT 仅进请求头（复用 ide_query_post），不进日志/返回值。

use chrono::TimeZone;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use crate::state::AppState;

/// 首次全量拉取窗口（天）
const FULL_PULL_DAYS: i64 = 365;
/// 拉取分块窗口（天）：对齐官方控制台请求粒度，过大区间会被参数校验拒绝（400/9004）
const CHUNK_DAYS: i64 = 30;
/// 单账号单块分页安全上限（防 total 异常导致死循环；50 页 × 20 = 1000 会话/块）
const MAX_PAGES: u32 = 50;

/// v2 多模型会话明细拆分请求上限（单账号单次拉取窗口）：每个 detail 一次上游
/// 串行往返，多模型会话密集且分页近上限时最坏每账号数百次请求，放大限流/
/// 风控风险并拉长调度任务时长——超限后剩余多模型会话直接落「多个模型」占位
///（credits 完整，仅模型维度粗化），并落 app_log 留观测
const MAX_V2_DETAIL_REQUESTS: usize = 200;
/// 单页大小（对齐官方控制台实测值 20）
const PAGE_SIZE: u32 = 20;
/// 用量类型 7 = Cloud-IDE 会话积分消耗（实测口径）
const USAGE_TYPE: i64 = 7;

const USAGE_URL: &str = "https://api.trae.cn/trae/api/v1/pay/query_user_usage_group_by_session";
/// 新客户端用量口径切换日（issue #296）：上游自 2026-12-22 起旧接口漏计新客户端用量，
/// 该本地日（含）起改走 v2 新接口；此前日期仍走旧接口。上游数据属性，硬编码即可。
const V2_SWITCH_DATE: &str = "2026-12-22";
const V2_PRIMARY_URL: &str = "https://api.trae.cn/trae/api/v1/pay/query_user_usage_primary";
const V2_DETAIL_URL: &str = "https://api.trae.cn/trae/api/v1/pay/query_user_usage_detail";
/// 已过期/临期权益包查询（issue #82 T5.1：TraeTools GetExpiredEntsAsync 同接口）。
/// 返回含已过期包——credit_packs 缓存只含「剩余>0 且未过期」的包，本接口补齐到期日历的已过期展示
const EXPIRED_ENTS_URL: &str = "https://api.trae.cn/trae/api/v2/pay/expired_ents";

/// 单日聚合（date → 消耗合计 / 会话数 / 模型分布 / token 明细）
#[derive(Serialize, serde::Deserialize, Clone, Default)]
pub struct UsageDayStat {
    pub date: String,
    pub credits: f64,
    pub sessions: u64,
    pub models: BTreeMap<String, f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
}

/// 会话级行明细（按本地日落盘 date → rows，供「会话明细」Tab 查询；issue #82）。
/// 与 UsageDayStat 同源采集（fetch_chunk 内一次遍历同时产出聚合与行明细）。
#[derive(Serialize, serde::Deserialize, Clone, Default)]
pub struct UsageSessionRow {
    pub session_id: String,
    /// usage_time（Unix 秒）
    pub ts: i64,
    pub model: String,
    /// 会话模式（agent/chat 等；上游缺失为空串）
    pub mode: String,
    /// 消耗积分（credits_float，兜底 amount_float）
    pub credits: f64,
    /// 消耗金额（cost_money_float；上游缺失为 0）
    pub cost_money: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// 会话说明（user_input_preview，截断 200 字符）
    pub preview: String,
}

#[derive(Serialize, Clone, Default)]
pub struct UsageHistoryAccount {
    pub user_id: String,
    pub name: String,
    pub ok: bool,
    /// 本次增量拉取失败但已沿用缓存时的说明；无缓存时为失败原因
    pub error: Option<String>,
    /// 按日期升序
    pub daily: Vec<UsageDayStat>,
}

#[derive(Serialize, Clone)]
pub struct UsageHistoryResult {
    pub fetched_at: i64,
    /// true = 纯缓存读取（未发起网络请求）
    pub cached: bool,
    /// true = 本次拉取中有账号的部分时段会话数超单块分页上限（该时段数据可能不完整）
    pub truncated: bool,
    pub accounts: Vec<UsageHistoryAccount>,
}

/// 已过期/临期权益包（issue #82 T5.1：/trae/api/v2/pay/expired_ents 实时查询）
#[derive(Serialize, Clone, Default)]
pub struct TraeExpiredEnt {
    /// 包名（与 credit_packs[].source 同源口径，前端按「包名+到期时间」去重）
    pub name: String,
    /// 包总额度（credits_limit）
    pub credits_limit: f64,
    /// 过期时间（Unix 毫秒，上游原值；前端转秒展示）
    pub expire_time_ms: i64,
}

#[derive(Serialize, Clone, Default)]
pub struct TraeExpiredEntsAccount {
    pub user_id: String,
    pub name: String,
    pub ok: bool,
    /// 单账号查询失败原因（其余账号不受影响）
    pub error: Option<String>,
    pub expired: Vec<TraeExpiredEnt>,
}

#[derive(Serialize, Clone)]
pub struct TraeExpiredEntsResult {
    pub fetched_at: i64,
    pub accounts: Vec<TraeExpiredEntsAccount>,
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Default)]
struct CachedAccount {
    name: String,
    /// 上次拉取的 end_time（Unix 秒）——增量起点 = 该时刻所在本地日的 00:00
    last_fetch_end_ts: Option<i64>,
    daily: BTreeMap<String, UsageDayStat>,
    /// 会话级行明细（date → 行列表；serde default 兼容旧缓存文件）
    #[serde(default)]
    sessions: BTreeMap<String, Vec<UsageSessionRow>>,
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Default)]
struct CacheFile {
    fetched_at: Option<i64>,
    accounts: BTreeMap<String, CachedAccount>,
}

fn account_summary(name: String, uid: String, daily: &BTreeMap<String, UsageDayStat>) -> UsageHistoryAccount {
    // 防御：date 一律从映射键回填（旧缓存条目的 date 字段可能为空串）
    let daily = daily
        .iter()
        .map(|(k, v)| {
            let mut d = v.clone();
            d.date = k.clone();
            d
        })
        .collect();
    UsageHistoryAccount {
        user_id: uid,
        name,
        ok: true,
        error: None,
        daily,
    }
}

/// Unix 秒 → 本地自然日（YYYY-MM-DD）
fn local_date_of(ts: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
}

/// 本地自然日 → 当日 00:00 的 Unix 秒（本地时区；无效日期回退 None）
fn local_midnight_ts(date: &str) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    match chrono::Local
        .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
    {
        chrono::LocalResult::Single(dt) => Some(dt.timestamp()),
        chrono::LocalResult::Ambiguous(dt, _) => Some(dt.timestamp()),
        chrono::LocalResult::None => None,
    }
}

/// 官网控制台（Web 端）形态请求：对齐 2026-09-13 代理抓包的成功请求——
/// 浏览器 UA + origin/referer www.trae.cn + sec-fetch cors/same-site，
/// **不带** IDE 客户端指纹头（x-market-*/x-device-id 等；该接口按 Web 路由校验，
/// 客户端头 + 大分页/大区间组合返回 400 code=9004 参数错误）。
/// T5.1 起泛化 url 参数：usage 拉取与 expired_ents 逐包到期共用同一头部惯例。
fn web_usage_post(
    agent: &ureq::Agent,
    jwt: &str,
    url: &str,
    body: serde_json::Value,
) -> Result<Value, String> {
    let auth = if jwt.starts_with("Cloud-IDE-JWT ") {
        jwt.to_string()
    } else {
        format!("Cloud-IDE-JWT {}", jwt.trim())
    };
    let resp = agent
        .post(url)
        .set("accept", "application/json, text/plain, */*")
        .set("accept-language", "zh-CN,zh;q=0.9")
        .set("authorization", &auth)
        .set("content-type", "application/json")
        .set("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36")
        .set("origin", "https://www.trae.cn")
        .set("referer", "https://www.trae.cn/")
        .set("sec-fetch-dest", "empty")
        .set("sec-fetch-mode", "cors")
        .set("sec-fetch-site", "same-site")
        .send_json(body)
        .map_err(|e| match e {
            ureq::Error::Status(code, resp) => {
                let body = resp.into_string().unwrap_or_default();
                let snippet: String = body.chars().take(200).collect();
                format!("API 请求失败: status code {code}，响应: {snippet}")
            }
            other => format!("API 请求失败: {other}"),
        })?;
    resp.into_json().map_err(|e| format!("解析响应失败: {e}"))
}

/// 单账号拉取 [start_ts, end_ts] 区间并按本地日聚合。
/// 大区间按 30 天分块（对齐官方控制台请求窗口；chunk 间边界无缝不重叠）。
/// issue #296 双源分段：本地日 >= V2_SWITCH_DATE 走 v2 新接口（完整口径），
/// 之前走旧接口（token/preview 等明细仅旧接口提供）；两段各自分块/分页。
/// 返回 (日聚合, truncated)：truncated=true 表示某块会话数超单块分页上限、该块尾部
/// 数据被丢弃（其余块继续拉取）；调用方需在结果中注明数据可能不完整。
/// 失败返回 Err（调用方沿用缓存）。
fn fetch_account_usage(
    jwt: &str,
    start_ts: i64,
    end_ts: i64,
) -> Result<(
    BTreeMap<String, UsageDayStat>,
    BTreeMap<String, Vec<UsageSessionRow>>,
    bool,
), String> {
    let agent = crate::commands::accounts::pay_status_agent();

    let mut agg: BTreeMap<String, UsageDayStat> = BTreeMap::new();
    let mut sessions: BTreeMap<String, Vec<UsageSessionRow>> = BTreeMap::new();
    let mut truncated = false;
    let (legacy_win, v2_win) = split_windows(start_ts, end_ts);
    // 旧段：30 天分块（窗口参数校验拒绝过大区间）
    if let Some((s, e)) = legacy_win {
        let mut chunk_end = e;
        loop {
            let chunk_start = (chunk_end - CHUNK_DAYS * 86400 + 1).max(s);
            if !fetch_chunk(&agent, jwt, chunk_start, chunk_end, &mut agg, &mut sessions)? {
                truncated = true;
            }
            if chunk_start <= s {
                break;
            }
            chunk_end = chunk_start - 1;
        }
    }
    // v2 段：按本地日逐日查询（跨天会话上游按天返回当天消耗），无需分块；
    // v2 截断并入 truncated（A1 审查修复，对齐 legacy 段口径）
    if let Some((s, e)) = v2_win {
        if fetch_v2_chunk(&agent, jwt, s, e, &mut agg, &mut sessions)? {
            truncated = true;
        }
    }
    Ok((agg, sessions, truncated))
}

/// 会话说明截断（200 字符，防异常长文本撑爆缓存与表格）
fn truncate_preview(s: &str) -> String {
    s.chars().take(200).collect()
}

/// 本地日区间 [start_ts, end_ts] → 覆盖的自然日列表（升序 YYYY-MM-DD）。
/// 边界日按本地日归属：start_ts 所在日即使只剩 1 秒也计入。
fn each_local_date(start_ts: i64, end_ts: i64) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = start_ts;
    while cur <= end_ts {
        let Some(date) = local_date_of(cur) else {
            break;
        };
        out.push(date);
        // 跳到下一天 00:00；解析失败（DST 跳变日等极端形态）诚实终止——
        // 重复枚举同日会让聚合 += 双计，宁缺勿双
        match local_midnight_ts(&{
            let next = chrono::DateTime::from_timestamp(cur, 0)
                .map(|dt| dt.with_timezone(&chrono::Local))
                .map(|dt| (dt.date_naive() + chrono::Duration::days(1)).format("%Y-%m-%d").to_string());
            next.unwrap_or_default()
        }) {
            Some(mid) => cur = mid,
            None => break,
        }
    }
    out
}

/// 双源分段（issue #296）：本地日 >= V2_SWITCH_DATE 走 v2 新接口，< 走旧接口。
/// 返回 (旧段, 新段) 两个日窗口；任一段为空时 ts 窗口为 None。
fn split_windows(
    start_ts: i64,
    end_ts: i64,
) -> (
    Option<(i64, i64)>,
    Option<(i64, i64)>,
) {
    let switch_mid = local_midnight_ts(V2_SWITCH_DATE);
    let Some(switch_mid) = switch_mid else {
        // 切换日不可解析（理论不可达）：整体走旧接口——退化为现状漏计（可观测），
        // 不把远超窗口的历史丢给 v2 单日查询接口、也不丢 token/preview 明细
        return (Some((start_ts, end_ts)), None);
    };
    if end_ts < switch_mid {
        return (Some((start_ts, end_ts)), None);
    }
    if start_ts >= switch_mid {
        return (None, Some((start_ts, end_ts)));
    }
    (Some((start_ts, switch_mid - 1)), Some((switch_mid, end_ts)))
}

/// v2 会话积分提取：usage_amount；缺失/非数值为 0.0（不伪造积分）
fn extract_v2_credits(s: &Value) -> f64 {
    s.get("usage_amount")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

/// v2 primary item 解析（cursor 分页单页内的一个聚合会话行）：
/// 返回 (primary_aggregation_id, credits, models, last_occurred_at_ms)。
/// 缺 primary_aggregation_id 的行丢弃；models 过滤空值，为空时调用方走「未知模型」占位。
fn parse_v2_primary_item(s: &Value) -> Option<(String, f64, Vec<String>, i64)> {
    let id = s
        .get("primary_aggregation_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if id.is_empty() {
        return None;
    }
    let credits = extract_v2_credits(s);
    let models: Vec<String> = s
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    let ts_ms = s
        .get("last_occurred_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Some((id, credits, models, ts_ms))
}

/// v2 detail pricing_details 拆分（多模型会话）：按各模型 usage_amount 归一化拆 credits。
/// 详情缺失/全零时回退 None（调用方记「多个模型」占位）。
fn split_v2_by_pricing(credits: f64, detail: &Value) -> Option<Vec<(String, f64)>> {
    let parts: Vec<(String, f64)> = detail
        .get("pricing_details")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|p| {
            let name = p
                .get("user_selected_model_display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())?;
            let amount = p.get("usage_amount").and_then(Value::as_f64)?;
            Some((name.to_string(), amount))
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    let sum: f64 = parts.iter().map(|(_, a)| *a).sum();
    if sum <= 0.0 {
        return None;
    }
    // 上游明细合计与 primary usage_amount 可能有微小浮点差，按比例归一化
    let scale = credits / sum;
    Some(
        parts
            .into_iter()
            .map(|(name, amount)| (name, amount * scale))
            .collect(),
    )
}

/// v2 单条 primary 会话落账（纯函数便于单测，2026-12-24 G）：同日 primary_aggregation_id
/// 重复丢弃（v2 cursor 分页跨页可能重复返回同一聚合行，不去重会双计积分），返回是否计入。
/// split 为 Some 时按明细拆分入账（多模型会话，sessions 行仍记 credits 总额），
/// None 时整笔计入 model。
#[allow(clippy::too_many_arguments)]
fn account_v2_item(
    agg: &mut BTreeMap<String, UsageDayStat>,
    sessions: &mut BTreeMap<String, Vec<UsageSessionRow>>,
    seen_ids: &mut HashSet<String>,
    date: &str,
    ts: i64,
    id: &str,
    credits: f64,
    model: &str,
    split: Option<Vec<(String, f64)>>,
) -> bool {
    if !seen_ids.insert(id.to_string()) {
        return false;
    }
    let e = agg.entry(date.to_string()).or_default();
    e.date = date.to_string();
    e.sessions += 1;
    match split {
        Some(parts) => {
            for (name, amount) in parts {
                e.credits += amount;
                *e.models.entry(name).or_insert(0.0) += amount;
            }
        }
        None => {
            e.credits += credits;
            *e.models.entry(model.to_string()).or_insert(0.0) += credits;
        }
    }
    sessions.entry(date.to_string()).or_default().push(UsageSessionRow {
        session_id: id.to_string(),
        ts,
        model: model.to_string(),
        mode: String::new(),
        credits,
        cost_money: 0.0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        preview: String::new(),
    });
    true
}

/// v2 单日拉取（按本地日逐日查询；跨天会话上游按天返回当天消耗，匹配 per-day 存储）。
/// 单模型 primary item 直接用 models[0] 命名；多模型逐 item 调 detail 拆分，
/// detail 失败回退「多个模型」占位（credits 仍完整，只是模型维度粗化）。
/// cursor 分页：has_more=false 或本页不满 page_size 终止，MAX_PAGES 哨兵防死循环。
/// 重复去重（G）：按日维护已见 primary_aggregation_id 集合，跨页重复行丢弃并计数留观测。
/// 返回 Ok(true) = 发生截断（MAX_PAGES 耗尽或 cursor 链断，尾部数据丢弃）——四审修复
/// （2026-12-24）：此前两截断路径静默，结果仍报「完整」；现对齐 legacy 段口径并入
/// truncated 标志（fetch_account_usage 的 truncated_uids），并落 app_log 留痕
fn fetch_v2_chunk(
    agent: &ureq::Agent,
    jwt: &str,
    start_ts: i64,
    end_ts: i64,
    agg: &mut BTreeMap<String, UsageDayStat>,
    sessions: &mut BTreeMap<String, Vec<UsageSessionRow>>,
) -> Result<bool, String> {
    // M3 审查修复：明细拆分请求预算（跨整段拉取窗口共享），见 MAX_V2_DETAIL_REQUESTS
    let mut detail_budget: usize = MAX_V2_DETAIL_REQUESTS;
    let mut truncated = false;
    for date in each_local_date(start_ts, end_ts) {
        let Some(day_mid) = local_midnight_ts(&date) else {
            continue;
        };
        let mut cursor: Option<String> = None;
        let mut page: u32 = 1;
        // G（2026-12-24）：按日已见 primary_aggregation_id 集合——cursor 分页跨页
        // 重复返回同一聚合行时去重丢弃，防积分双计；重复数落 app_log 留观测
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut dup_count: usize = 0;
        loop {
            let mut body = json!({
                "start_date": date,
                "end_date": date,
                "sort_order": "desc",
                "page_size": PAGE_SIZE,
            });
            if let Some(c) = &cursor {
                body["cursor"] = json!(c);
            }
            let resp = web_usage_post(agent, jwt, V2_PRIMARY_URL, body)?;
            let items = resp
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in &items {
                let Some((id, credits, models, ts_ms)) = parse_v2_primary_item(item) else {
                    continue;
                };
                // A2 审查修复（2026-12-24）：重复行在 detail 请求前预跳过——跨页重复
                // 的多模型行每个白耗一次 detail 串行往返，加速 200 预算耗尽、使真实
                // 新行提前落「多个模型」占位；语义与 account_v2_item 内去重等价
                if seen_ids.contains(&id) {
                    dup_count += 1;
                    continue;
                }
                let mut split = None;
                let model = if models.len() == 1 {
                    models[0].clone()
                } else if models.len() > 1 {
                    // 多模型会话：调 detail 按 pricing_details 拆分；失败留痕并回退
                    //「多个模型」占位（credits 仍完整，只是模型维度粗化；不传播错误——
                    // 该日数据仍有效，下次增量起点已越过本日，粗化固化可接受）。
                    // M3 审查修复（2026-12-24）：detail 请求有总量预算——耗尽后剩余
                    // 多模型会话直接占位，不再无上限串行打上游（限流/风控放大面）
                    let placeholder = || format!("多个模型（{} 等）", models.join("、"));
                    if detail_budget == 0 {
                        crate::fs_utils::app_log_default_once(
                            "[usage_history] v2 明细拆分请求预算耗尽，剩余多模型会话落「多个模型」占位",
                        );
                        placeholder()
                    } else {
                        detail_budget -= 1;
                        let detail_body = json!({
                            "start_date": date,
                            "end_date": date,
                            "primary_aggregation_id": id,
                            "primary_aggregation_type": 3,
                            "source_product": 1,
                            "page_size": PAGE_SIZE,
                        });
                        match web_usage_post(agent, jwt, V2_DETAIL_URL, detail_body) {
                            Ok(d) => match split_v2_by_pricing(credits, &d) {
                                Some(parts) => {
                                    split = Some(parts);
                                    placeholder()
                                }
                                None => {
                                    crate::fs_utils::app_log_default(&format!(
                                        "[usage_history] v2 明细拆分回退占位（pricing_details 缺失/全零）: date={date} id={id}"
                                    ));
                                    placeholder()
                                }
                            },
                            Err(e) => {
                                crate::fs_utils::app_log_default(&format!(
                                    "[usage_history] v2 明细拆分请求失败（回退「多个模型」占位）: date={date} id={id} err={e}"
                                ));
                                placeholder()
                            }
                        }
                    }
                } else {
                    // models 空（上游缺失）：不丢行，占位口径
                    "未知模型".to_string()
                };
                // G：重复 primary_aggregation_id 去重丢弃（返回 false），计数留观测
                if account_v2_item(
                    agg,
                    sessions,
                    &mut seen_ids,
                    &date,
                    if ts_ms > 0 { ts_ms / 1000 } else { day_mid },
                    &id,
                    credits,
                    &model,
                    split,
                ) {
                    continue;
                }
                dup_count += 1;
            }
            // 终止条件（对齐 G9 纪律）：has_more 缺失（上游字段变化）不当作 false 哨兵
            // 提前截断——按满页判断：不满页=服务端尾页终止；满页且 next_cursor 存在才
            // 发起下一页（cursor 缺失如实截断）；MAX_PAGES 哨兵防死循环。
            // A1 审查修复（2026-12-24）：两条截断路径置位 truncated 并留痕，不再静默
            let full_page = (items.len() as u32) >= PAGE_SIZE;
            if !full_page {
                break;
            }
            if page >= MAX_PAGES {
                truncated = true;
                crate::fs_utils::app_log_default(&format!(
                    "[usage_history] v2 段达单日分页上限（MAX_PAGES={MAX_PAGES}），date={date} 尾部数据可能丢失"
                ));
                break;
            }
            // cursor 缺失但有下一页：无法继续（如实截断，不伪造终止）
            cursor = match resp.get("next_cursor").and_then(Value::as_str) {
                Some(c) if !c.is_empty() => Some(c.to_string()),
                _ => {
                    truncated = true;
                    crate::fs_utils::app_log_default(&format!(
                        "[usage_history] v2 段满页但 next_cursor 缺失，date={date} 尾部数据可能丢失"
                    ));
                    break;
                }
            };
            page += 1;
        }
        if dup_count > 0 {
            crate::fs_utils::app_log_default(&format!(
                "[usage_history] v2 分页重复 primary_aggregation_id 去重丢弃: date={date} count={dup_count}"
            ));
        }
    }
    Ok(truncated)
}

/// 会话积分提取（T1.5 回归口径）：credits_float 优先，旧版字段 amount_float 兜底；
/// 均缺失或非数值时为 0.0（不伪造积分）
fn extract_session_credits(s: &Value) -> f64 {
    s.get("credits_float")
        .and_then(Value::as_f64)
        .or_else(|| s.get("amount_float").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

/// 单分块（≤30 天）分页拉取并聚合进 agg，同时产出会话级行明细（issue #82）。
/// 返回 Ok(true) = 该块数据完整；Ok(false) = 达到单块分页安全上限（MAX_PAGES）仍未取完，
/// 该块尾部数据被丢弃（调用方需在结果中注明数据可能不完整，不再静默）。
fn fetch_chunk(
    agent: &ureq::Agent,
    jwt: &str,
    start_ts: i64,
    end_ts: i64,
    agg: &mut BTreeMap<String, UsageDayStat>,
    sessions: &mut BTreeMap<String, Vec<UsageSessionRow>>,
) -> Result<bool, String> {
    let mut page: u32 = 1;
    let mut got: usize = 0;
    let mut total: Option<usize> = None;

    loop {
        let body = json!({
            "start_time": start_ts,
            "end_time": end_ts,
            "page_size": PAGE_SIZE,
            "page_num": page,
            "usage_type": [USAGE_TYPE],
        });
        let resp = web_usage_post(agent, jwt, USAGE_URL, body)?;
        // total 字段缺失时不写入哨兵 0（G9）：保持 None，终止条件按满页判断继续
        if total.is_none() {
            if let Some(n) = resp.get("total").and_then(Value::as_u64) {
                total = Some(n as usize);
            }
        }
        let arr = resp
            .get("user_usage_group_by_sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if arr.is_empty() {
            break;
        }
        for s in &arr {
            let ts = s.get("usage_time").and_then(Value::as_i64).unwrap_or(0);
            if ts <= 0 {
                continue;
            }
            // usage_time 为 Unix 秒（实测 1789009361），转本地自然日
            let Some(date) = local_date_of(ts) else {
                continue;
            };
            let credits = extract_session_credits(s);
            let model = s
                .get("model_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("未知模型")
                .to_string();
            // 会话级行明细（issue #82）：与聚合同源同次遍历产出；字段缺失用安全默认值
            let extra = s.get("extra_info");
            let tok = |k: &str| -> u64 {
                extra
                    .and_then(|e| e.get(k))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            let row = UsageSessionRow {
                session_id: s
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                ts,
                model: model.clone(),
                mode: s
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                credits,
                cost_money: s
                    .get("cost_money_float")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                input_tokens: tok("input_token"),
                output_tokens: tok("output_token"),
                cache_read_tokens: tok("cache_read_token"),
                cache_write_tokens: tok("cache_write_token"),
                preview: s
                    .get("user_input_preview")
                    .and_then(Value::as_str)
                    .map(truncate_preview)
                    .unwrap_or_default(),
            };
            let e = agg.entry(date.clone()).or_default();
            e.date = date.clone();
            e.credits += credits;
            e.sessions += 1;
            *e.models.entry(model).or_insert(0.0) += credits;
            if let Some(extra) = s.get("extra_info") {
                e.input_tokens += extra.get("input_token").and_then(Value::as_u64).unwrap_or(0);
                e.output_tokens += extra.get("output_token").and_then(Value::as_u64).unwrap_or(0);
                e.cache_read_tokens += extra
                    .get("cache_read_token")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            }
            sessions.entry(date).or_default().push(row);
        }
        got += arr.len();
        // 终止条件：已取满 total / 本页不满页大小（服务端截断页）。
        // total 缺失（响应无该字段）不得当作 0「已取完」——那会在第一页后静默截断
        // 后续分页（审查 G9）；此时以「本页是否满页大小」判断是否还有更多，继续拉到
        // 取完或达 MAX_PAGES 上限（达上限如实返回 Ok(false) 上报截断，不静默丢弃）
        let reached_total = matches!(total, Some(n) if got >= n);
        if reached_total || (arr.len() as u32) < PAGE_SIZE {
            break;
        }
        // 页数安全上限已到但 total 未取完：如实在上报截断（不再静默丢弃差额）
        if page >= MAX_PAGES {
            return Ok(false);
        }
        page += 1;
    }
    Ok(true)
}

/// 拉取全部账号的积分消耗历史（按本地日聚合），落盘缓存供查询展示。
/// fresh=false：纯缓存读取（零网络）；fresh=true：增量拉取（无缓存账号全量近一年，
/// 已有账号从上次拉取日 00:00 起重拉并替换该日期及之后的聚合）。
/// 逐账号串行分页网络请求（每请求最长 60s），命令桥侧以异步任务派发避免阻塞。
pub fn usage_history_fetch(
    state: &AppState,
    fresh: Option<bool>,
) -> Result<UsageHistoryResult, String> {
    usage_history_fetch_impl(state, fresh.unwrap_or(false))
}

/// Trae 逐包精确到期（issue #82 T5.1）：`POST /trae/api/v2/pay/expired_ents` 实时查询，
/// 返回含已过期包——credit_packs 缓存只含「剩余>0 且未过期」的包，本接口补齐到期日历的
/// 已过期展示（前端按「包名+到期时间」去重后并入）。头部复用 web_usage_post 的 Web 路由
/// 形态（浏览器 UA + origin/referer，不带 IDE 指纹头）；JWT 仅进请求头（凭证红线）。
/// 无分页无缓存、轻请求：随看板进入/手动刷新触发，调度器静默同步不触发。
/// 单账号失败行内注明（对齐部分失败惯例）；无 JWT 占位账号行内注明原因、不发请求。
pub fn trae_expired_ents(state: &AppState) -> Result<TraeExpiredEntsResult, String> {
    let now_ms = chrono::Local::now().timestamp_millis();
    let agent = crate::commands::accounts::pay_status_agent();
    let accounts = crate::vault::load_accounts(state);
    let mut out: Vec<TraeExpiredEntsAccount> = Vec::new();
    for a in &accounts.accounts {
        let Some(uid) = a.user_id.clone().filter(|u| !u.is_empty()) else {
            continue;
        };
        let name = a.name.clone();
        // 占位账号（无 JWT）：不发请求，行内注明原因（原先静默跳过，前端无从感知，审查 P5）
        if a.jwt.trim().is_empty() {
            out.push(TraeExpiredEntsAccount {
                user_id: uid,
                name,
                ok: false,
                error: Some("无有效凭证（未登录），已跳过".to_string()),
                expired: Vec::new(),
            });
            continue;
        }
        // 接口无分页参数（实测响应 expired_ent_list 一次性返回），空 JSON 请求体
        let expired = match web_usage_post(&agent, &a.jwt, EXPIRED_ENTS_URL, json!({})) {
            Ok(resp) => resp
                .get("expired_ent_list")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .map(|e| TraeExpiredEnt {
                            name: e
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            credits_limit: e
                                .get("credits_limit")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0),
                            expire_time_ms: e
                                .get("expire_time_ms")
                                .and_then(Value::as_i64)
                                .unwrap_or(0),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            Err(e) => {
                out.push(TraeExpiredEntsAccount {
                    user_id: uid,
                    name,
                    ok: false,
                    error: Some(e),
                    expired: Vec::new(),
                });
                continue;
            }
        };
        out.push(TraeExpiredEntsAccount {
            user_id: uid,
            name,
            ok: true,
            error: None,
            expired,
        });
    }
    Ok(TraeExpiredEntsResult {
        fetched_at: now_ms,
        accounts: out,
    })
}

/// 实现（本命令与调度器 `trae-usage-sync` / CLI `--task-run trae-usage-sync` 共用，issue #61）。
/// 失败分流（对齐 qoder_credits::run_snapshot_task 惯例）：全部有凭证账号拉取失败 → Err
/// （不覆盖 fetched_at，调度器 30 分钟冷却重试）；部分失败 → Ok（保留旧缓存逐账号注明错误）。
/// 消耗明细表级读改写互斥（审查 P2-3）：调度器定时任务（scheduler.rs）、GUI 手动刷新、
/// CLI `--task-run trae-usage-sync`（tasks/mod.rs）三路共用本实现，并发 fresh 拉取时
/// 整表 load→save 互相覆盖丢增量（CHANGELOG 曾声称修复，但此前仅 Buddy 侧落实）。
/// 持锁覆盖 fresh 路径 load→网络→save 全程；只读缓存路径不持锁，不被网络往返阻塞。
/// 叶子锁：持锁期间不得再获取其他锁。跨进程并发由 SQLite 事务保证单次落库原子性，
/// 极端场景最坏丢一次增量，下轮拉取按 last_fetch_end_ts 区间覆盖自愈。
static USAGE_HISTORY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn usage_history_fetch_impl(
    state: &AppState,
    fresh: bool,
) -> Result<UsageHistoryResult, String> {
    let now_ts = chrono::Local::now().timestamp();
    let accounts = crate::vault::load_accounts(state);

    // 纯缓存读取（零网络；尚未拉取过的账号如实提示）——不持锁
    if !fresh {
        let cache: CacheFile = serde_json::from_value(
            crate::store::docs::usage_history_load(&crate::store::db(&state.data_dir)),
        )
        .unwrap_or_default();
        let mut out = Vec::new();
        for a in &accounts.accounts {
            let Some(uid) = a.user_id.clone().filter(|u| !u.is_empty()) else {
                continue;
            };
            match cache.accounts.get(&uid) {
                Some(c) => out.push(account_summary(c.name.clone(), uid, &c.daily)),
                None => out.push(UsageHistoryAccount {
                    user_id: uid,
                    name: a.name.clone(),
                    ok: false,
                    error: Some("尚未拉取消耗明细，点击「更新消耗明细」拉取".into()),
                    ..Default::default()
                }),
            }
        }
        return Ok(UsageHistoryResult {
            fetched_at: cache.fetched_at.unwrap_or(0),
            cached: true,
            truncated: false,
            accounts: out,
        });
    }

    // fresh 拉取：全程持表级互斥（load→网络→save；并发拉取串行化防丢增量）
    let _guard = USAGE_HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cache: CacheFile = serde_json::from_value(
        crate::store::docs::usage_history_load(&crate::store::db(&state.data_dir)),
    )
    .unwrap_or_default();

    // 增量拉取：无缓存账号全量近一年；已有账号从上次拉取日 00:00 重拉并替换该日及之后
    let full_start = now_ts - FULL_PULL_DAYS * 86400;
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    let mut attempted = 0usize;
    // 单块分页上限截断的账号（数据可能不完整，需在结果中注明并写运行日志）
    let mut truncated_uids: BTreeSet<String> = BTreeSet::new();
    for a in &accounts.accounts {
        let Some(uid) = a.user_id.clone().filter(|u| !u.is_empty()) else {
            continue;
        };
        let name = a.name.clone();
        if a.jwt.trim().is_empty() {
            // 占位账号（无 JWT）：保留既有缓存，不发起请求
            continue;
        }
        attempted += 1;
        // 旧缓存回填（issue #82）：会话级明细上线前的缓存只有 daily、sessions 为空
        // （serde(default)），增量路径只重拉最近一天，历史会话行永不回填，前端
        // 「会话明细」永远空白。检测「daily 有值但 sessions 无行」→ 该账号一次性
        // 走全量重拉（refetch_from 置空整体替换），拉成功后 sessions 非空自然恢复增量。
        let legacy_no_sessions = cache
            .accounts
            .get(&uid)
            .map(|c| !c.daily.is_empty() && c.sessions.values().all(|v| v.is_empty()))
            .unwrap_or(false);
        let (start_ts, refetch_from) =
            match cache.accounts.get(&uid).and_then(|c| c.last_fetch_end_ts) {
                Some(last_end) if !legacy_no_sessions => {
                    let from_date = local_date_of(last_end)
                        .or_else(|| local_date_of(now_ts))
                        .unwrap_or_default();
                    let midnight = local_midnight_ts(&from_date).unwrap_or(now_ts - 86400);
                    (midnight, from_date)
                }
                _ => (full_start, String::new()),
            };
        match fetch_account_usage(&a.jwt, start_ts, now_ts) {
            Ok((new_agg, new_sessions, truncated)) => {
                if truncated {
                    truncated_uids.insert(uid.clone());
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!("usage_history: 账号 {name}({uid}) 部分时段会话数超单块分页上限（{MAX_PAGES} 页），该时段数据可能不完整"),
                    );
                }
                let entry = cache.accounts.entry(uid.clone()).or_default();
                entry.name = name;
                apply_fetch_result(entry, new_agg, new_sessions, &refetch_from);
                entry.last_fetch_end_ts = Some(now_ts);
            }
            Err(e) => {
                // 拉取失败：保留旧缓存，错误在结果中注明
                errors.insert(uid, e);
            }
        }
    }

    // 全部有凭证账号拉取失败：暂态失败上抛（不覆盖 fetched_at、不落盘），
    // 交调度器 30 分钟冷却重试；部分失败仍 Ok（展示旧缓存 + 逐账号注明）
    if attempted > 0 && errors.len() == attempted {
        return Err(format!(
            "Trae 消耗明细拉取失败（{}/{} 账号）：{}",
            errors.len(),
            attempted,
            errors.values().next().map(String::as_str).unwrap_or("未知错误")
        ));
    }

    cache.fetched_at = Some(now_ts);
    if let Err(e) = serde_json::to_value(&cache)
        .map_err(|e| e.to_string())
        .and_then(|v| crate::store::docs::usage_history_save(&crate::store::db(&state.data_dir), &v))
    {
        // 落盘失败不再静默：写运行日志便于排查（结果仍返回内存数据）
        crate::fs_utils::app_log(&state.data_dir, &format!("usage_history 缓存落盘失败: {e}"));
    }

    let mut out = Vec::new();
    for a in &accounts.accounts {
        let Some(uid) = a.user_id.clone().filter(|u| !u.is_empty()) else {
            continue;
        };
        let name = a.name.clone();
        match cache.accounts.get(&uid) {
            Some(c) => {
                let mut acc = account_summary(c.name.clone(), uid.clone(), &c.daily);
                if let Some(e) = errors.get(&uid) {
                    acc.error = Some(format!("本次更新失败（展示已有缓存）：{e}"));
                }
                if truncated_uids.contains(&uid) {
                    acc.error = Some("部分时段会话数超单块分页上限（50 页 × 20 条/30 天），该时段数据可能不完整".into());
                }
                out.push(acc);
            }
            None => out.push(UsageHistoryAccount {
                // A3 审查修复（2026-12-24）：无缓存账号（fresh 拉取失败/首次同步未完成）
                // 补 error 说明——原 error=None 前端只见失败无原因；文案对齐 legacy
                // 无凭证占位口径
                error: Some(
                    errors
                        .get(&uid)
                        .cloned()
                        .unwrap_or_else(|| "无可用缓存数据（本次拉取未完成或账号无有效凭证）".into()),
                ),
                user_id: uid,
                name,
                ok: false,
                ..Default::default()
            }),
        }
    }
    Ok(UsageHistoryResult {
        fetched_at: now_ts,
        cached: false,
        truncated: !truncated_uids.is_empty(),
        accounts: out,
    })
}

/// 拉取结果落库（全量整体替换 / 增量替换 refetch_from 及之后的本地日）。
/// daily 与 sessions 同语义：同日重拉不叠加（issue #61 增量语义对会话行同样适用）。
fn apply_fetch_result(
    entry: &mut CachedAccount,
    mut new_agg: BTreeMap<String, UsageDayStat>,
    new_sessions: BTreeMap<String, Vec<UsageSessionRow>>,
    refetch_from: &str,
) {
    // date 从映射键回填（防上游遗漏导致 daily.date 为空、前端区间匹配失败）
    for (d, v) in new_agg.iter_mut() {
        if v.date.is_empty() {
            v.date = d.clone();
        }
    }
    if refetch_from.is_empty() {
        // 全量：整体替换
        entry.daily = new_agg;
        entry.sessions = new_sessions;
    } else {
        // 增量：替换 refetch_from 及之后的日聚合/会话行（当天多次拉取不叠加）
        entry.daily.retain(|d, _| d.as_str() < refetch_from);
        for (d, v) in new_agg {
            entry.daily.insert(d, v);
        }
        entry.sessions.retain(|d, _| d.as_str() < refetch_from);
        for (d, v) in new_sessions {
            entry.sessions.insert(d, v);
        }
    }
}

/// 会话明细视图行（缓存行 + 账号信息拼装）
#[derive(Serialize, Clone, Default)]
pub struct UsageSessionView {
    pub user_id: String,
    pub account_name: String,
    pub session_id: String,
    /// usage_time（Unix 秒）
    pub ts: i64,
    /// 本地自然日（YYYY-MM-DD）
    pub date: String,
    pub model: String,
    pub mode: String,
    pub credits: f64,
    pub cost_money: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub preview: String,
    /// 轮键（Qoder 侧 chat_record_id；Trae/Buddy 上游无此字段恒空）。
    /// 同一段消息 + 同一模型 + 同一输出上限派生同值——「展开会话看各轮」分组用
    pub record_id: String,
}

#[derive(Serialize, Clone, Default)]
pub struct UsageSessionsResult {
    pub fetched_at: i64,
    /// 过滤后总行数（分页前）
    pub total: u64,
    /// 过滤后区间总积分（分页前）
    pub credits_total: f64,
    pub page: u32,
    pub page_size: u32,
    pub rows: Vec<UsageSessionView>,
    /// 区间内出现过的模型清单（筛选下拉用，不受 model 过滤影响）
    pub models: Vec<String>,
}

/// 会话明细查询（纯缓存零网络；issue #82 会话明细 Tab）。
/// 区间 [start, end] 按本地日字符串（YYYY-MM-DD 字典序即时间序）比较；
/// model/user_id 可选过滤；按会话时间倒序分页返回。
pub fn usage_sessions_query(
    state: &AppState,
    start: String,
    end: String,
    model: Option<String>,
    user_id: Option<String>,
    page: Option<u32>,
    page_size: Option<u32>,
) -> Result<UsageSessionsResult, String> {
    let cache: CacheFile = serde_json::from_value(
        crate::store::docs::usage_history_load(&crate::store::db(&state.data_dir)),
    )
    .unwrap_or_default();

    let page = page.unwrap_or(1).max(1);
    let page_size = page_size.unwrap_or(50).clamp(1, 200);
    let model_filter = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let uid_filter = user_id.as_deref().map(str::trim).filter(|u| !u.is_empty());

    // 账号清单以 vault 为准（与聚合视图口径一致：已删除账号的缓存行不展示）
    let accounts = crate::vault::load_accounts(state);
    let mut rows: Vec<UsageSessionView> = Vec::new();
    let mut models: BTreeSet<String> = BTreeSet::new();
    for a in &accounts.accounts {
        let Some(uid) = a.user_id.clone().filter(|u| !u.is_empty()) else {
            continue;
        };
        if uid_filter.is_some_and(|f| uid != f) {
            continue;
        }
        let Some(c) = cache.accounts.get(&uid) else {
            continue;
        };
        for (date, list) in &c.sessions {
            if date.as_str() < start.as_str() || date.as_str() > end.as_str() {
                continue;
            }
            for r in list {
                models.insert(r.model.clone());
                if model_filter.is_some_and(|m| r.model != m) {
                    continue;
                }
                rows.push(UsageSessionView {
                    user_id: uid.clone(),
                    account_name: c.name.clone(),
                    session_id: r.session_id.clone(),
                    ts: r.ts,
                    date: date.clone(),
                    model: r.model.clone(),
                    mode: r.mode.clone(),
                    credits: r.credits,
                    cost_money: r.cost_money,
                    input_tokens: r.input_tokens,
                    output_tokens: r.output_tokens,
                    cache_read_tokens: r.cache_read_tokens,
                    cache_write_tokens: r.cache_write_tokens,
                    preview: r.preview.clone(),
                    record_id: String::new(),
                });
            }
        }
    }

    // 新会话在前（同 ts 按 session_id 稳定排序）
    rows.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.session_id.cmp(&a.session_id)));
    let total = rows.len() as u64;
    let credits_total = rows.iter().map(|r| r.credits).sum();
    // 审查修复：page 无上界，u32 乘法 (page-1)*page_size 会回绕导致 skip 错页/
    // 越界——页码夹取到最后一页（u64 中间量）后再算偏移，返回页码同步夹取，
    // 防前端显示越界页码
    let page = page.min(((total + page_size as u64 - 1) / page_size as u64).max(1) as u32);
    let begin = ((page as u64 - 1) * page_size as u64) as usize;
    let rows: Vec<UsageSessionView> = rows
        .into_iter()
        .skip(begin)
        .take(page_size as usize)
        .collect();

    Ok(UsageSessionsResult {
        fetched_at: cache.fetched_at.unwrap_or(0),
        total,
        credits_total,
        page,
        page_size,
        rows,
        models: models.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：聚合产物的 date 字段必须写入（此前仅存于映射键，响应 daily.date 恒为空串，
    /// 导致前端区间匹配全部失败、消耗折线/模型柱状图不显示）
    #[test]
    fn aggregated_day_stat_carries_date() {
        let ts = 1_789_009_361i64; // 2026-09-10（+8）
        let Some(dt) = chrono::DateTime::from_timestamp(ts, 0) else {
            panic!("timestamp out of range");
        };
        let date = dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string();
        let mut agg: BTreeMap<String, UsageDayStat> = BTreeMap::new();
        let e = agg.entry(date.clone()).or_default();
        e.date = date.clone();
        e.credits += 1.5;
        // account_summary 从映射键回填 date（含旧缓存 date 字段为空的条目）
        let mut legacy = BTreeMap::new();
        legacy.insert("2026-09-11".to_string(), UsageDayStat::default());
        let acc = account_summary("n".into(), "u".into(), &legacy);
        assert_eq!(acc.daily.len(), 1);
        assert_eq!(acc.daily[0].date, "2026-09-11");
        assert_eq!(agg[&date].date, date);
    }

    /// 回归（issue #82）：增量重拉当日时 sessions 行必须被替换而非叠加（与 daily 同语义）
    #[test]
    fn sessions_refetch_replaces_same_day_without_duplication() {
        let mut entry = CachedAccount::default();
        let mut old: BTreeMap<String, Vec<UsageSessionRow>> = BTreeMap::new();
        old.insert(
            "2026-09-09".into(),
            vec![UsageSessionRow {
                ts: 1,
                ..Default::default()
            }],
        );
        old.insert(
            "2026-09-10".into(),
            vec![
                UsageSessionRow {
                    ts: 2,
                    model: "m".into(),
                    ..Default::default()
                },
                UsageSessionRow {
                    ts: 3,
                    model: "m".into(),
                    ..Default::default()
                },
            ],
        );
        entry.sessions = old;

        let mut new_agg = BTreeMap::new();
        new_agg.insert("2026-09-10".into(), UsageDayStat::default());
        let mut new_sessions: BTreeMap<String, Vec<UsageSessionRow>> = BTreeMap::new();
        new_sessions.insert(
            "2026-09-10".into(),
            vec![UsageSessionRow {
                ts: 4,
                ..Default::default()
            }],
        );

        apply_fetch_result(&mut entry, new_agg, new_sessions, "2026-09-10");
        // 当日重拉：旧行被替换，不叠加
        assert_eq!(entry.sessions["2026-09-10"].len(), 1);
        assert_eq!(entry.sessions["2026-09-10"][0].ts, 4);
        // 更早日期保持不动
        assert_eq!(entry.sessions["2026-09-09"].len(), 1);
        assert_eq!(entry.daily["2026-09-10"].date, "2026-09-10");
    }

    /// 回归：会话说明截断 200 字符（防异常长文本撑爆缓存与表格）
    #[test]
    fn session_preview_truncated_to_200_chars() {
        let long = "x".repeat(500);
        assert_eq!(truncate_preview(&long).chars().count(), 200);
        assert_eq!(truncate_preview("短文本"), "短文本");
        assert_eq!(truncate_preview(""), "");
    }

    /// 回归（T1.5）：会话积分字段映射——credits_float 优先、旧版 amount_float 兜底、
    /// 双缺/非数值为 0（不伪造积分）
    #[test]
    fn session_credits_prefers_credits_float_with_amount_fallback() {
        let credits_first = json!({ "credits_float": 1.25, "amount_float": 9.0 });
        assert!((extract_session_credits(&credits_first) - 1.25).abs() < 1e-9);
        let amount_only = json!({ "amount_float": 0.5 });
        assert!((extract_session_credits(&amount_only) - 0.5).abs() < 1e-9);
        let neither = json!({ "model_name": "m" });
        assert_eq!(extract_session_credits(&neither), 0.0);
        let empty = json!({});
        assert_eq!(extract_session_credits(&empty), 0.0);
        // 非数值类型（字符串/null）不参与兜底链
        let bad_type = json!({ "credits_float": null, "amount_float": "3" });
        assert_eq!(extract_session_credits(&bad_type), 0.0);
    }

    /// 回归（T1.5）：会话行字段映射——上游 JSON → UsageSessionRow 安全默认值
    /// （session_id/mode/preview 缺省空串、token 缺省 0、model 缺省「未知模型」语义由调用方兜底）
    #[test]
    fn session_row_defaults_from_sparse_upstream_payload() {
        let s = json!({
            "usage_time": 1_789_009_361i64,
            "credits_float": 2.0,
            "extra_info": { "input_token": 10, "output_token": 5 }
        });
        let tok = |k: &str| -> u64 {
            s.get("extra_info")
                .and_then(|e| e.get(k))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let row = UsageSessionRow {
            session_id: s.get("session_id").and_then(Value::as_str).unwrap_or_default().to_string(),
            ts: s.get("usage_time").and_then(Value::as_i64).unwrap_or(0),
            model: String::new(),
            mode: s.get("mode").and_then(Value::as_str).unwrap_or_default().to_string(),
            credits: extract_session_credits(&s),
            cost_money: s.get("cost_money_float").and_then(Value::as_f64).unwrap_or(0.0),
            input_tokens: tok("input_token"),
            output_tokens: tok("output_token"),
            cache_read_tokens: tok("cache_read_token"),
            cache_write_tokens: tok("cache_write_token"),
            preview: s.get("user_input_preview").and_then(Value::as_str).map(truncate_preview).unwrap_or_default(),
        };
        assert_eq!(row.ts, 1_789_009_361);
        assert!((row.credits - 2.0).abs() < 1e-9);
        assert_eq!(row.input_tokens, 10);
        assert_eq!(row.output_tokens, 5);
        assert_eq!(row.cache_read_tokens, 0);
        assert_eq!(row.cache_write_tokens, 0);
        assert!(row.session_id.is_empty());
        assert!(row.mode.is_empty());
        assert!(row.preview.is_empty());
        assert_eq!(row.cost_money, 0.0);
    }

    /// 回归（issue #296）：双源分段——切换日前全走旧接口、后全走 v2、跨界两段各拉各的
    #[test]
    fn split_windows_segments_by_switch_date() {
        let switch_mid = local_midnight_ts(V2_SWITCH_DATE).expect("switch date must parse");
        // 全在切换日前：只有旧段
        let (legacy, v2) = split_windows(switch_mid - 86400, switch_mid - 60);
        assert!(legacy.is_some());
        assert!(v2.is_none());
        // 全在切换日（含）后：只有 v2 段
        let (legacy, v2) = split_windows(switch_mid, switch_mid + 86400);
        assert!(legacy.is_none());
        assert!(v2.is_some());
        // 跨界：两段都有，旧段终点 = 切换日 00:00 前一秒，v2 段起点 = 切换日 00:00
        let (legacy, v2) = split_windows(switch_mid - 86400, switch_mid + 86400);
        let (ls, le) = legacy.expect("legacy segment");
        let (vs, ve) = v2.expect("v2 segment");
        assert_eq!(le, switch_mid - 1);
        assert_eq!(vs, switch_mid);
        assert!(ls < le && vs <= ve);
    }

    /// 回归（issue #296）：本地日区间枚举——逐日升序、边界日归属正确、单日区间单元素
    #[test]
    fn each_local_date_enumerates_every_day() {
        let d1 = local_midnight_ts("2026-12-20").expect("parse");
        let d3 = local_midnight_ts("2026-12-22").expect("parse");
        let days = each_local_date(d1, d3 + 3600);
        assert_eq!(days, vec!["2026-12-20", "2026-12-21", "2026-12-22"]);
        // 同日区间：只出一个日期
        assert_eq!(each_local_date(d1, d1 + 60), vec!["2026-12-20"]);
    }

    /// 回归（issue #296）：v2 primary item 解析——缺 id 丢弃、models 过滤空值、毫秒时间
    #[test]
    fn parse_v2_primary_item_maps_sparse_payload() {
        let full = json!({
            "primary_aggregation_id": "agg-1",
            "usage_amount": 3.25,
            "models": [{ "model": "grok-4" }, { "model": "" }, {}],
            "last_occurred_at": 1_789_009_361_000i64
        });
        let (id, credits, models, ts_ms) = parse_v2_primary_item(&full).expect("full item");
        assert_eq!(id, "agg-1");
        assert!((credits - 3.25).abs() < 1e-9);
        assert_eq!(models, vec!["grok-4".to_string()]);
        assert_eq!(ts_ms, 1_789_009_361_000);
        // 缺 primary_aggregation_id：丢弃该行（不产出无主行）
        assert!(parse_v2_primary_item(&json!({ "usage_amount": 1.0 })).is_none());
        // models 缺失：返回空列表（调用方走「未知模型」占位，不丢行）
        let sparse = json!({ "primary_aggregation_id": "agg-2", "usage_amount": 0.5 });
        let (_, credits, models, ts_ms) = parse_v2_primary_item(&sparse).expect("sparse item");
        assert!((credits - 0.5).abs() < 1e-9);
        assert!(models.is_empty());
        assert_eq!(ts_ms, 0);
    }

    /// 回归（issue #296）：v2 credits 提取——usage_amount 缺失/非数值为 0（不伪造积分）
    #[test]
    fn v2_credits_defaults_on_missing_or_bad_type() {
        assert!((extract_v2_credits(&json!({ "usage_amount": 1.5 })) - 1.5).abs() < 1e-9);
        assert_eq!(extract_v2_credits(&json!({})), 0.0);
        assert_eq!(extract_v2_credits(&json!({ "usage_amount": "3" })), 0.0);
        assert_eq!(extract_v2_credits(&json!({ "usage_amount": null })), 0.0);
    }

    /// 回归（issue #296）：多模型会话 pricing_details 按比例归一化拆分；
    /// 明细缺失/全零/无模型名回退 None（调用方记「多个模型」占位，credits 不丢）
    #[test]
    fn v2_pricing_split_normalizes_to_credits_total() {
        let detail = json!({ "pricing_details": [
            { "user_selected_model_display_name": "ModelA", "usage_amount": 3.0 },
            { "user_selected_model_display_name": "ModelB", "usage_amount": 1.0 }
        ]});
        let parts = split_v2_by_pricing(2.0, &detail).expect("split");
        assert_eq!(parts.len(), 2);
        assert!((parts[0].1 - 1.5).abs() < 1e-9);
        assert!((parts[1].1 - 0.5).abs() < 1e-9);
        // 拆分合计守恒
        let total: f64 = parts.iter().map(|(_, a)| *a).sum();
        assert!((total - 2.0).abs() < 1e-9);
        // 无 pricing_details / 空数组 / 全零：回退 None
        assert!(split_v2_by_pricing(2.0, &json!({})).is_none());
        assert!(split_v2_by_pricing(2.0, &json!({ "pricing_details": [] })).is_none());
        let zero = json!({ "pricing_details": [
            { "user_selected_model_display_name": "M", "usage_amount": 0.0 }
        ]});
        assert!(split_v2_by_pricing(2.0, &zero).is_none());
        // 缺模型名：过滤后为空 → None
        let noname = json!({ "pricing_details": [ { "usage_amount": 5.0 } ]});
        assert!(split_v2_by_pricing(2.0, &noname).is_none());
    }

    /// G（2026-12-24）：v2 cursor 分页同 primary_aggregation_id 跨页重复去重——
    /// 模拟两页含同 id：重复项丢弃只计一次（积分不双计）；不同 id 与多模型拆分
    /// 路径正常入账
    #[test]
    fn v2_duplicate_primary_aggregation_id_counted_once() {
        let mut agg: BTreeMap<String, UsageDayStat> = BTreeMap::new();
        let mut sessions: BTreeMap<String, Vec<UsageSessionRow>> = BTreeMap::new();
        let mut seen = HashSet::new();
        let date = "2026-12-24";
        // 第一页：正常入账
        assert!(account_v2_item(
            &mut agg, &mut sessions, &mut seen, date, 100, "agg-1", 1.5, "model-a", None
        ));
        // 第二页：同 id 跨页重复 → 丢弃（去重命中）
        assert!(!account_v2_item(
            &mut agg, &mut sessions, &mut seen, date, 200, "agg-1", 1.5, "model-a", None
        ));
        let e = agg.get(date).unwrap();
        assert_eq!(e.sessions, 1, "重复 id 只计一次");
        assert!((e.credits - 1.5).abs() < 1e-9, "重复 id 积分不得双计");
        assert_eq!(sessions.get(date).unwrap().len(), 1);
        // 其他 id 正常计入；多模型拆分路径同样受去重保护
        assert!(account_v2_item(
            &mut agg, &mut sessions, &mut seen, date, 300, "agg-2", 2.0, "model-b", None
        ));
        assert!(account_v2_item(
            &mut agg,
            &mut sessions,
            &mut seen,
            date,
            400,
            "agg-3",
            2.0,
            "多个模型（x、y）",
            Some(vec![("x".to_string(), 1.2), ("y".to_string(), 0.8)]),
        ));
        let e = agg.get(date).unwrap();
        assert_eq!(e.sessions, 3);
        assert!((e.credits - 5.5).abs() < 1e-9);
        assert!((e.models["x"] - 1.2).abs() < 1e-9);
        assert!((e.models["y"] - 0.8).abs() < 1e-9);
    }
}
