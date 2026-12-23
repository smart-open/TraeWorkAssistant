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
//! 凭证红线：JWT 仅进请求头（复用 ide_query_post），不进日志/返回值。

use chrono::TimeZone;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tauri::State;

use crate::state::AppState;

/// 首次全量拉取窗口（天）
const FULL_PULL_DAYS: i64 = 365;
/// 拉取分块窗口（天）：对齐官方控制台请求粒度，过大区间会被参数校验拒绝（400/9004）
const CHUNK_DAYS: i64 = 30;
/// 单账号单块分页安全上限（防 total 异常导致死循环；50 页 × 20 = 1000 会话/块）
const MAX_PAGES: u32 = 50;
/// 单页大小（对齐官方控制台实测值 20）
const PAGE_SIZE: u32 = 20;
/// 用量类型 7 = Cloud-IDE 会话积分消耗（实测口径）
const USAGE_TYPE: i64 = 7;

const USAGE_URL: &str = "https://api.trae.cn/trae/api/v1/pay/query_user_usage_group_by_session";
/// 新用量接口（Trae CN 1.107.1 / 3.4.42 起）：会话级主聚合 / 子明细
const USAGE_PRIMARY_URL: &str = "https://api.trae.cn/trae/api/v1/pay/query_user_usage_primary";
const USAGE_DETAIL_URL: &str = "https://api.trae.cn/trae/api/v1/pay/query_user_usage_detail";
/// 新接口单页上限（实测 page_size > 20 返回 400）
const USAGE_PAGE_LIMIT: u32 = 20;
/// 单日 / 单会话分页安全上限
const USAGE_MAX_PAGES: u32 = 200;
/// 新接口首次全量拉取窗口（天）：按日查询 primary 分页，控制首次请求量；
/// 旧历史统计无保留价值，迁移时直接重建近 31 天。
const NEW_FULL_PULL_DAYS: i64 = 31;
/// 缓存 schema 版本：v2 = 新接口会话级缓存（旧 v1 数据迁移时整体丢弃重建）
const USAGE_SCHEMA_VERSION: u32 = 2;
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

/// 新接口 primary item 的模型信息（model = 上游原始名，display_name = 展示名）
#[derive(Serialize, serde::Deserialize, Clone, Default)]
pub struct UsageModelInfo {
    pub model: String,
    pub display_name: String,
}

/// 新接口 detail item 的模型计费拆项
#[derive(Serialize, serde::Deserialize, Clone, Default)]
pub struct UsageModelAmount {
    pub model: String,
    pub credits: f64,
}

/// 新接口会话子明细（query_user_usage_detail item）
#[derive(Serialize, serde::Deserialize, Clone, Default)]
pub struct UsageConversationDetail {
    /// secondary_aggregation_id
    pub id: String,
    /// first_occurred_at（Unix 秒）
    pub ts: i64,
    /// last_occurred_at（Unix 秒）
    pub ts_end: i64,
    pub credits: f64,
    /// secondary_display_name（子消息预览）
    pub preview: String,
    /// 展示用模型名（单模型取模型名，多模型取「多个模型」）
    pub model: String,
    /// 模型计费拆项（用于每日模型分布归因）
    pub pricing: Vec<UsageModelAmount>,
}

/// 新接口会话级行（query_user_usage_primary item；按本地日落盘）
#[derive(Serialize, serde::Deserialize, Clone, Default)]
pub struct UsageConversationRow {
    /// primary_aggregation_id（会话身份）
    pub conversation_id: String,
    /// last_occurred_at（Unix 秒；详情加载后回填为首次发生时间）
    pub ts: i64,
    /// last_occurred_at（Unix 秒）
    pub ts_end: i64,
    pub credits: f64,
    pub trae_credits: f64,
    pub doubao_credits: f64,
    /// primary_display_name（会话标题/项目名称）
    pub title: String,
    pub models: Vec<UsageModelInfo>,
    /// 子明细（懒加载：展开时或同步多模型会话时补齐）
    #[serde(default)]
    pub details: Option<Vec<UsageConversationDetail>>,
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
    /// 旧接口会话级行明细（date → 行列表；serde default 兼容旧缓存文件）
    #[serde(default)]
    sessions: BTreeMap<String, Vec<UsageSessionRow>>,
    /// 新接口会话级缓存（date → 会话列表；schema v2 起 Trae 会话明细主数据源）
    #[serde(default)]
    conversations: BTreeMap<String, Vec<UsageConversationRow>>,
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Default)]
struct CacheFile {
    fetched_at: Option<i64>,
    /// 缓存 schema：None/1 = 旧接口数据，2 = 新接口会话级数据
    #[serde(default)]
    schema: Option<u32>,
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
/// 失败返回 Err（调用方沿用缓存）。
fn fetch_account_usage(
    jwt: &str,
    start_ts: i64,
    end_ts: i64,
) -> Result<
    (
        BTreeMap<String, UsageDayStat>,
        BTreeMap<String, Vec<UsageSessionRow>>,
    ),
    String,
> {
    let agent = crate::commands::accounts::pay_status_agent();

    let mut agg: BTreeMap<String, UsageDayStat> = BTreeMap::new();
    let mut sessions: BTreeMap<String, Vec<UsageSessionRow>> = BTreeMap::new();
    let mut chunk_end = end_ts;
    loop {
        let chunk_start = (chunk_end - CHUNK_DAYS * 86400 + 1).max(start_ts);
        fetch_chunk(&agent, jwt, chunk_start, chunk_end, &mut agg, &mut sessions)?;
        if chunk_start <= start_ts {
            break;
        }
        chunk_end = chunk_start - 1;
    }
    Ok((agg, sessions))
}

/// 会话说明截断（200 字符，防异常长文本撑爆缓存与表格）
fn truncate_preview(s: &str) -> String {
    s.chars().take(200).collect()
}

// ==================== 新用量接口（schema v2：会话级主聚合 + 子明细） ====================

/// 毫秒时间戳 → Unix 秒（容忍上游偶发返回秒级值）
fn ms_to_secs(ms: i64) -> i64 {
    if ms <= 0 {
        0
    } else if ms > 100_000_000_000 {
        ms / 1000
    } else {
        ms
    }
}

/// 解析 query_user_usage_primary 单条 item → 会话行。
/// 字段缺失用安全默认值；conversation_id 为空时返回 None（不伪造会话）。
fn parse_primary_item(s: &Value) -> Option<UsageConversationRow> {
    let conversation_id = s
        .get("primary_aggregation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|x| !x.is_empty())?
        .to_string();
    let usage_amount = s.get("usage_amount").and_then(Value::as_f64).unwrap_or(0.0);
    let trae = s
        .pointer("/billing_source_usage_count/trae")
        .and_then(Value::as_f64)
        .unwrap_or(usage_amount);
    let doubao = s
        .pointer("/billing_source_usage_count/doubao")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ts = ms_to_secs(s.get("last_occurred_at").and_then(Value::as_i64).unwrap_or(0));
    let title = truncate_preview(
        s.get("primary_display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or(""),
    );
    let models = s
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let model = m
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    let display_name = m
                        .get("model_display_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| model.clone());
                    if model.is_empty() && display_name.is_empty() {
                        None
                    } else {
                        Some(UsageModelInfo { model, display_name })
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    // 仅统计 Trae 来源（source_product=1）；doubao 来源单独留存但不混入 Trae 消耗
    let credits = if trae > 0.0 || doubao <= 0.0 { trae } else { 0.0 };
    Some(UsageConversationRow {
        conversation_id,
        ts,
        ts_end: ts,
        credits,
        trae_credits: trae,
        doubao_credits: doubao,
        title,
        models,
        details: None,
    })
}

/// 解析 query_user_usage_detail 单条 item → 会话子明细。
fn parse_detail_item(s: &Value, fallback_models: &[UsageModelInfo]) -> UsageConversationDetail {
    let id = s
        .get("secondary_aggregation_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let credits = s.get("usage_amount").and_then(Value::as_f64).unwrap_or(0.0);
    let first_ms = s.get("first_occurred_at").and_then(Value::as_i64).unwrap_or(0);
    let last_ms = s
        .get("last_occurred_at")
        .and_then(Value::as_i64)
        .unwrap_or(first_ms);
    let ts = ms_to_secs(first_ms);
    let ts_end = ms_to_secs(last_ms);
    let preview = truncate_preview(
        s.get("secondary_display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or(""),
    );
    let mut pricing: Vec<UsageModelAmount> = Vec::new();
    if let Some(arr) = s.get("pricing_details").and_then(Value::as_array) {
        for p in arr {
            if let Some(name) = p
                .get("user_selected_model_display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|x| !x.is_empty())
            {
                pricing.push(UsageModelAmount {
                    model: name.to_string(),
                    credits: p.get("usage_amount").and_then(Value::as_f64).unwrap_or(0.0),
                });
            }
        }
    }
    if pricing.is_empty() {
        let names: Vec<String> = fallback_models
            .iter()
            .map(|m| m.display_name.clone())
            .filter(|x| !x.is_empty())
            .collect();
        if names.len() == 1 {
            pricing.push(UsageModelAmount {
                model: names[0].clone(),
                credits,
            });
        }
    }
    let mut names: Vec<String> = Vec::new();
    for p in &pricing {
        if !p.model.is_empty() && !names.iter().any(|n| n == &p.model) {
            names.push(p.model.clone());
        }
    }
    let model = match names.len() {
        0 => "未知模型".to_string(),
        1 => names[0].clone(),
        _ => "多个模型".to_string(),
    };
    UsageConversationDetail {
        id,
        ts,
        ts_end,
        credits,
        preview,
        model,
        pricing,
    }
}

/// 拉取某一天的会话级主聚合（cursor 分页，page_size 固定 20）。
fn fetch_primary_day(
    agent: &ureq::Agent,
    jwt: &str,
    date: &str,
) -> Result<Vec<UsageConversationRow>, String> {
    let mut out = Vec::new();
    let mut cursor = String::new();
    for _ in 0..USAGE_MAX_PAGES {
        let mut body = json!({
            "start_date": date,
            "end_date": date,
            "sort_order": "desc",
            "page_size": USAGE_PAGE_LIMIT,
        });
        if !cursor.is_empty() {
            body["cursor"] = json!(cursor);
        }
        let resp = web_usage_post(agent, jwt, USAGE_PRIMARY_URL, body)?;
        let items = resp
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &items {
            if let Some(row) = parse_primary_item(item) {
                out.push(row);
            }
        }
        let has_more = resp.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        let next = resp
            .get("next_cursor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !has_more || next.is_empty() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(out)
}

/// 拉取单个会话在 [start_date, end_date] 内的子明细（cursor 分页）。
fn fetch_detail_all(
    agent: &ureq::Agent,
    jwt: &str,
    start_date: &str,
    end_date: &str,
    conversation_id: &str,
    fallback_models: &[UsageModelInfo],
) -> Result<Vec<UsageConversationDetail>, String> {
    let mut out = Vec::new();
    let mut cursor = String::new();
    for _ in 0..USAGE_MAX_PAGES {
        let mut body = json!({
            "start_date": start_date,
            "end_date": end_date,
            "primary_aggregation_id": conversation_id,
            "primary_aggregation_type": 3,
            "source_product": 1,
            "page_size": USAGE_PAGE_LIMIT,
        });
        if !cursor.is_empty() {
            body["cursor"] = json!(cursor);
        }
        let resp = web_usage_post(agent, jwt, USAGE_DETAIL_URL, body)?;
        let items = resp
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &items {
            out.push(parse_detail_item(item, fallback_models));
        }
        let has_more = resp.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        let next = resp
            .get("next_cursor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !has_more || next.is_empty() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(out)
}

/// 单日会话行 → UsageDayStat（模型分布：单模型直接归因；多模型按子明细拆项；
/// 无模型/取不到明细归「未知模型」「多个模型」）。
fn aggregate_day_from_conversations(date: &str, rows: &[UsageConversationRow]) -> UsageDayStat {
    let mut stat = UsageDayStat {
        date: date.to_string(),
        ..Default::default()
    };
    for row in rows {
        let credits = row.trae_credits;
        stat.credits += credits;
        stat.sessions += 1;
        if row.models.len() == 1 {
            let name = if !row.models[0].display_name.is_empty() {
                row.models[0].display_name.clone()
            } else if !row.models[0].model.is_empty() {
                row.models[0].model.clone()
            } else {
                "未知模型".to_string()
            };
            *stat.models.entry(name).or_insert(0.0) += credits;
        } else if row.models.len() > 1 {
            if let Some(details) = &row.details {
                let mut attributed = 0.0;
                for d in details {
                    if d.pricing.is_empty() {
                        *stat.models.entry(d.model.clone()).or_insert(0.0) += d.credits;
                        attributed += d.credits;
                    } else {
                        for p in &d.pricing {
                            let name = if p.model.is_empty() {
                                "未知模型".to_string()
                            } else {
                                p.model.clone()
                            };
                            *stat.models.entry(name).or_insert(0.0) += p.credits;
                            attributed += p.credits;
                        }
                    }
                }
                if credits - attributed > 0.0001 {
                    *stat.models.entry("多个模型".to_string()).or_insert(0.0) += credits - attributed;
                }
            } else {
                *stat.models.entry("多个模型".to_string()).or_insert(0.0) += credits;
            }
        } else {
            *stat.models.entry("未知模型".to_string()).or_insert(0.0) += credits;
        }
    }
    stat
}

/// 按日拉取 [start_date, end_date] 新接口数据：返回日聚合 + 会话级行。
/// 多模型会话同步时补拉 detail（数量极少，用于模型分布拆分与展开秒开）。
fn fetch_account_usage_v2(
    jwt: &str,
    start_date: &str,
    end_date: &str,
) -> Result<
    (
        BTreeMap<String, UsageDayStat>,
        BTreeMap<String, Vec<UsageConversationRow>>,
    ),
    String,
> {
    let start = chrono::NaiveDate::parse_from_str(start_date, "%Y-%m-%d")
        .map_err(|e| format!("起始日期无效({start_date}): {e}"))?;
    let end = chrono::NaiveDate::parse_from_str(end_date, "%Y-%m-%d")
        .map_err(|e| format!("结束日期无效({end_date}): {e}"))?;
    let agent = crate::commands::accounts::pay_status_agent();
    let mut agg: BTreeMap<String, UsageDayStat> = BTreeMap::new();
    let mut conversations: BTreeMap<String, Vec<UsageConversationRow>> = BTreeMap::new();
    let mut day = start;
    while day <= end {
        let ds = day.format("%Y-%m-%d").to_string();
        let mut rows = fetch_primary_day(&agent, jwt, &ds).map_err(|e| format!("{ds}: {e}"))?;
        if !rows.is_empty() {
            for row in rows.iter_mut() {
                if row.models.len() > 1 {
                    if let Ok(details) =
                        fetch_detail_all(&agent, jwt, &ds, &ds, &row.conversation_id, &row.models)
                    {
                        if !details.is_empty() {
                            let first = details.iter().map(|d| d.ts).filter(|t| *t > 0).min();
                            let last = details.iter().map(|d| d.ts_end).filter(|t| *t > 0).max();
                            if let Some(f) = first {
                                row.ts = f;
                            }
                            if let Some(l) = last {
                                row.ts_end = l;
                            }
                            row.details = Some(details);
                        }
                    }
                }
            }
            let stat = aggregate_day_from_conversations(&ds, &rows);
            agg.insert(ds.clone(), stat);
            conversations.insert(ds, rows);
        }
        day = day
            .succ_opt()
            .ok_or_else(|| "日期递进溢出".to_string())?;
    }
    Ok((agg, conversations))
}

/// 会话积分提取（T1.5 回归口径）：credits_float 优先，旧版字段 amount_float 兜底；
/// 均缺失或非数值时为 0.0（不伪造积分）
fn extract_session_credits(s: &Value) -> f64 {
    s.get("credits_float")
        .and_then(Value::as_f64)
        .or_else(|| s.get("amount_float").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

/// 单分块（≤30 天）分页拉取并聚合进 agg，同时产出会话级行明细（issue #82）
fn fetch_chunk(
    agent: &ureq::Agent,
    jwt: &str,
    start_ts: i64,
    end_ts: i64,
    agg: &mut BTreeMap<String, UsageDayStat>,
    sessions: &mut BTreeMap<String, Vec<UsageSessionRow>>,
) -> Result<(), String> {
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
        // 终止条件（G9）：total 明确时取满即止；total 字段缺失按满页判断继续拉取
        //（原实现缺失被当作 0，第一页后即终止静默截断），至 MAX_PAGES 上限如实
        // 返回已取行；本页不满页大小（服务端截断页）照常终止
        if matches!(total, Some(n) if got >= n)
            || (arr.len() as u32) < PAGE_SIZE
            || page >= MAX_PAGES
        {
            break;
        }
        page += 1;
    }
    Ok(())
}

/// 拉取全部账号的积分消耗历史（按本地日聚合），落盘缓存供查询展示。
/// fresh=false：纯缓存读取（零网络）；fresh=true：增量拉取（无缓存账号全量近一年，
/// 已有账号从上次拉取日 00:00 起重拉并替换该日期及之后的聚合）。
/// async 派发：逐账号串行分页网络请求（每请求最长 60s），同步命令会冻住 UI。
#[tauri::command(async)]
pub fn usage_history_fetch(
    state: State<AppState>,
    fresh: Option<bool>,
) -> Result<UsageHistoryResult, String> {
    usage_history_fetch_impl(&state, fresh.unwrap_or(false))
}

/// Trae 逐包精确到期（issue #82 T5.1）：`POST /trae/api/v2/pay/expired_ents` 实时查询，
/// 返回含已过期包——credit_packs 缓存只含「剩余>0 且未过期」的包，本接口补齐到期日历的
/// 已过期展示（前端按「包名+到期时间」去重后并入）。头部复用 web_usage_post 的 Web 路由
/// 形态（浏览器 UA + origin/referer，不带 IDE 指纹头）；JWT 仅进请求头（凭证红线）。
/// 无分页无缓存、轻请求：随看板进入/手动刷新触发，调度器静默同步不触发。
/// 单账号失败行内注明（对齐部分失败惯例）；无 JWT 占位账号行内注明原因、不发请求。
#[tauri::command(async)]
pub fn trae_expired_ents(state: State<AppState>) -> Result<TraeExpiredEntsResult, String> {
    let now_ms = chrono::Local::now().timestamp_millis();
    let agent = crate::commands::accounts::pay_status_agent();
    let accounts = crate::vault::load_accounts(&state);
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
    // schema v1 旧缓存不直接返回：首次打开自动走下方 fresh 迁移，避免页面继续展示旧口径数据
    if !fresh {
        let cache: CacheFile = serde_json::from_value(
            crate::store::docs::usage_history_load(&crate::store::db(&state.data_dir)),
        )
        .unwrap_or_default();
        if cache.schema.unwrap_or(1) >= USAGE_SCHEMA_VERSION {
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
                accounts: out,
            });
        }
    }

    // fresh 拉取：全程持表级互斥（load→网络→save；并发拉取串行化防丢增量）
    let _guard = USAGE_HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::db(&state.data_dir);
    let mut cache: CacheFile = serde_json::from_value(
        crate::store::docs::usage_history_load(&db),
    )
    .unwrap_or_default();

    // schema 迁移：旧接口历史统计无保留价值（2026-12-23 产品确认），整体丢弃按新口径重建
    let migrating = cache.schema.unwrap_or(1) < USAGE_SCHEMA_VERSION;
    if migrating {
        cache = CacheFile {
            fetched_at: None,
            schema: Some(USAGE_SCHEMA_VERSION),
            accounts: BTreeMap::new(),
        };
    }

    let today_date = chrono::Local::now().date_naive();
    let today = today_date.format("%Y-%m-%d").to_string();
    let full_start_date =
        (today_date - chrono::Duration::days(NEW_FULL_PULL_DAYS - 1)).format("%Y-%m-%d").to_string();

    struct FetchJob {
        uid: String,
        name: String,
        jwt: String,
        start_date: String,
        refetch_from: String,
    }
    let mut jobs: Vec<FetchJob> = Vec::new();
    for a in &accounts.accounts {
        let Some(uid) = a.user_id.clone().filter(|u| !u.is_empty()) else {
            continue;
        };
        if a.jwt.trim().is_empty() {
            // 占位账号（无 JWT）：保留既有缓存，不发起请求
            continue;
        }
        let (start_date, refetch_from) = if migrating {
            (full_start_date.clone(), String::new())
        } else {
            match cache.accounts.get(&uid).and_then(|c| c.last_fetch_end_ts) {
                Some(last_end) => {
                    let from_date = local_date_of(last_end)
                        .or_else(|| local_date_of(now_ts))
                        .unwrap_or_else(|| today.clone());
                    (from_date.clone(), from_date)
                }
                None => (full_start_date.clone(), String::new()),
            }
        };
        jobs.push(FetchJob {
            uid,
            name: a.name.clone(),
            jwt: a.jwt.clone(),
            start_date,
            refetch_from,
        });
    }
    let attempted = jobs.len();

    // 账号间并行拉取（各线程独立 Agent；首次 31 天重建约 6 路并发，避免串行拖长）
    let results: Vec<(
        String,
        Result<
            (
                BTreeMap<String, UsageDayStat>,
                BTreeMap<String, Vec<UsageConversationRow>>,
            ),
            String,
        >,
    )> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|job| {
                scope.spawn(|| {
                    let r = fetch_account_usage_v2(&job.jwt, &job.start_date, &today);
                    (job.uid.clone(), r)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    (String::new(), Err("拉取线程异常退出".to_string()))
                })
            })
            .collect()
    });
    let mut result_map: BTreeMap<String, _> = results.into_iter().collect();
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    for job in &jobs {
        match result_map.remove(&job.uid) {
            Some(Ok((new_agg, new_conversations))) => {
                let entry = cache.accounts.entry(job.uid.clone()).or_default();
                entry.name = job.name.clone();
                apply_conversation_fetch_result(entry, new_agg, new_conversations, &job.refetch_from);
                entry.last_fetch_end_ts = Some(now_ts);
            }
            Some(Err(e)) => {
                errors.insert(job.uid.clone(), e);
            }
            None => {
                errors.insert(job.uid.clone(), "拉取结果缺失".to_string());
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

    if migrating {
        if let Err(e) = crate::store::docs::usage_history_reset(&db) {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!("[usage_history] 旧缓存清理失败（继续写入新 schema）: {e}"),
            );
        }
    }
    cache.fetched_at = Some(now_ts);
    cache.schema = Some(USAGE_SCHEMA_VERSION);
    // 审查修复：落库失败不再静默——lock_conn 超时兜底后现实可达，批量版一次失败
    // 丢整批且调用方仍报成功，留痕可观测（旧数据完好，下次重拉自愈）
    if let Err(e) = serde_json::to_value(&cache)
        .map_err(|e| e.to_string())
        .and_then(|v| crate::store::docs::usage_history_save(&db, &v))
    {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("[usage_history] 消耗明细落库失败（旧缓存保留，下次同步自愈）: {e}"),
        );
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
                out.push(acc);
            }
            None => out.push(UsageHistoryAccount {
                error: errors.get(&uid).cloned(),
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
        accounts: out,
    })
}

/// 新接口拉取结果落库：全量整体替换 / 增量替换 refetch_from 及之后本地日；
/// 新 schema 不再写旧 sessions 表，并清理该账号旧 sessions 防残留。
fn apply_conversation_fetch_result(
    entry: &mut CachedAccount,
    mut new_agg: BTreeMap<String, UsageDayStat>,
    new_conversations: BTreeMap<String, Vec<UsageConversationRow>>,
    refetch_from: &str,
) {
    for (d, v) in new_agg.iter_mut() {
        if v.date.is_empty() {
            v.date = d.clone();
        }
    }
    if refetch_from.is_empty() {
        entry.daily = new_agg;
        entry.conversations = new_conversations;
    } else {
        entry.daily.retain(|d, _| d.as_str() < refetch_from);
        for (d, v) in new_agg {
            entry.daily.insert(d, v);
        }
        entry.conversations.retain(|d, _| d.as_str() < refetch_from);
        for (d, v) in new_conversations {
            entry.conversations.insert(d, v);
        }
    }
    entry.sessions.clear();
}

fn is_machine_injected_text(text: &str) -> bool {
    let t = text.trim_start();
    [
        "Time sampled while preparing turn",
        "REVIEW_POLICY",
        "Team message from",
        "Background subagent",
        "background job",
        "You are an AI agent built on DeepSeek Harness",
        "You are repeating the exact same tool call",
        "Current runtime context.",
        "Update the session t",
        "Generate the session t",
        "Image \"",
        "Attached image(s) from tool result:",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

/// 剥掉 <system-reminder> 块与 <user_input> 包裹标签
fn strip_reminder_tags(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(i) = rest.find("<system-reminder") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        match tail.find("</system-reminder>") {
            Some(end) => rest = &tail[end + "</system-reminder>".len()..],
            None => break,
        }
    }
    loop {
        let Some(i) = out.find("<user_input") else { break };
        let Some(rel) = out[i..].find('>') else { break };
        out.replace_range(i..i + rel + 1, " ");
    }
    out = out.replace("</user_input>", " ");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
// ==================== 新接口会话明细查询（官网会话口径） ====================

/// 会话标题展示清洗：上游 `primary_display_name` 仅回传前 20 字符，常把
/// `<system-reminder>` / `<env>` 等注入块截断成半截标签；展示前剥离可识别噪声，
/// 无有效正文返回空串，由调用方回退为「未命名会话」。
pub(crate) fn sanitize_conversation_title(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    // 标题维护请求（上游 20 字符截断后仍可识别前缀）
    if t.starts_with("Update the session t") || t.starts_with("Generate the session") {
        return "会话标题维护".to_string();
    }
    // 其他机器注入前缀（含截断形态）→ 无有效标题
    if is_machine_injected_text(t) || t.starts_with("Time sampled while") {
        return String::new();
    }
    let starts_tag = |s: &str| {
        let s = s.trim_start();
        s.starts_with("<system-reminder")
            || s.starts_with("<env")
            || s.starts_with("<environment_context")
            || s.starts_with("<user_input")
    };
    if starts_tag(t) || t.contains("<system-reminder") {
        let cleaned = strip_reminder_tags(t);
        let cleaned = cleaned.trim();
        if cleaned.is_empty() || cleaned.starts_with('<') {
            let head = t.trim_start();
            if head.starts_with("<env") || head.starts_with("<environment_context") {
                return "环境上下文".to_string();
            }
            return String::new();
        }
        return cleaned.to_string();
    }
    t.to_string()
}

/// 展示标题统一入口：原始为空保持空（前端显示 —）；非空但清洗后为空时回退
/// 「未命名会话」，避免裸注入标签上屏。
fn display_conversation_title(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let cleaned = sanitize_conversation_title(raw);
    if cleaned.is_empty() {
        "未命名会话".to_string()
    } else {
        cleaned
    }
}

fn conversation_model_names(row: &UsageConversationRow) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in &row.models {
        let name = if !m.display_name.is_empty() {
            &m.display_name
        } else {
            &m.model
        };
        if !name.is_empty() && !out.iter().any(|x| x == name) {
            out.push(name.clone());
        }
    }
    out
}

fn model_label_from_names(names: &[String]) -> String {
    match names.len() {
        0 => "未知模型".to_string(),
        1 => names[0].clone(),
        _ => "多个模型".to_string(),
    }
}

struct ConversationAgg {
    uid: String,
    account_name: String,
    conversation_id: String,
    title: String,
    credits: f64,
    ts: i64,
    ts_end: i64,
    models: Vec<String>,
    first_date: String,
    title_date: String,
}

/// 把缓存中的按日会话行按 (uid, conversation_id) 合并成跨天会话视图（官网分组口径）。
fn collect_conversation_groups(
    cache: &CacheFile,
    start: &str,
    end: &str,
    uid_filter: Option<&str>,
) -> Vec<ConversationAgg> {
    let mut map: HashMap<(String, String), ConversationAgg> = HashMap::new();
    for (uid, acc) in &cache.accounts {
        if uid_filter.is_some_and(|f| uid != f) {
            continue;
        }
        for (date, list) in &acc.conversations {
            if date.as_str() < start || date.as_str() > end {
                continue;
            }
            for row in list {
                let names = conversation_model_names(row);
                let key = (uid.clone(), row.conversation_id.clone());
                let e = map.entry(key).or_insert_with(|| ConversationAgg {
                    uid: uid.clone(),
                    account_name: acc.name.clone(),
                    conversation_id: row.conversation_id.clone(),
                    title: String::new(),
                    credits: 0.0,
                    ts: row.ts,
                    ts_end: row.ts_end,
                    models: Vec::new(),
                    first_date: date.clone(),
                    title_date: String::new(),
                });
                e.credits += row.credits;
                if row.ts > 0 && (e.ts == 0 || row.ts < e.ts) {
                    e.ts = row.ts;
                }
                if row.ts_end > e.ts_end {
                    e.ts_end = row.ts_end;
                }
                if e.ts_end == 0 && row.ts > 0 {
                    e.ts_end = row.ts;
                }
                if !row.title.is_empty()
                    && (e.title.is_empty() || date.as_str() >= e.title_date.as_str())
                {
                    e.title = row.title.clone();
                    e.title_date = date.clone();
                }
                for n in names {
                    if !e.models.iter().any(|x| x == &n) {
                        e.models.push(n);
                    }
                }
                if date.as_str() < e.first_date.as_str() {
                    e.first_date = date.clone();
                }
            }
        }
    }
    let mut out: Vec<ConversationAgg> = map.into_values().collect();
    // 标题展示清洗 + 空标题兜底（历史缓存里的截断注入标签不再裸上屏）
    for g in &mut out {
        g.title = display_conversation_title(&g.title);
    }
    // 排序按会话组「最新条目时间」倒序：早前创建、后续继续对话的会话排到最前，
    // 不必因起始时间早而翻页查找；同刻按 conversation_id 稳定排序
    out.sort_by(|a, b| {
        b.ts_end
            .max(b.ts)
            .cmp(&a.ts_end.max(a.ts))
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    out
}

fn conv_matches_model(g: &ConversationAgg, filter: &str) -> bool {
    g.models.iter().any(|m| m.eq_ignore_ascii_case(filter))
        || model_label_from_names(&g.models).eq_ignore_ascii_case(filter)
}

/// 下钻：收集指定会话在区间内的子明细；未缓存 detail 的日期按需调用新接口并回写缓存。
fn collect_conversation_details(
    state: &AppState,
    cache: &CacheFile,
    start: &str,
    end: &str,
    uid: &str,
    conversation_id: &str,
) -> Vec<UsageSessionView> {
    let mut out: Vec<UsageSessionView> = Vec::new();
    let Some(acc) = cache.accounts.get(uid) else {
        return out;
    };
    let accounts = crate::vault::load_accounts(state);
    let jwt = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(uid))
        .map(|a| a.jwt.clone())
        .unwrap_or_default();
    let mut patches: Vec<(String, String, Vec<UsageConversationDetail>)> = Vec::new();
    for (date, list) in &acc.conversations {
        if date.as_str() < start || date.as_str() > end {
            continue;
        }
        for row in list {
            if row.conversation_id != conversation_id {
                continue;
            }
            let details = match &row.details {
                Some(d) => d.clone(),
                None => {
                    let mut fetched = Vec::new();
                    if !jwt.trim().is_empty() {
                        let agent = crate::commands::accounts::pay_status_agent();
                        if let Ok(d) =
                            fetch_detail_all(&agent, &jwt, date, date, conversation_id, &row.models)
                        {
                            if !d.is_empty() {
                                fetched = d;
                            }
                        }
                    }
                    if fetched.is_empty() {
                        // 详情拉取失败/无凭证：用会话行兜底，避免展开为空
                        fetched.push(UsageConversationDetail {
                            id: conversation_id.to_string(),
                            ts: row.ts,
                            ts_end: row.ts_end,
                            credits: row.credits,
                            preview: row.title.clone(),
                            model: model_label_from_names(&conversation_model_names(row)),
                            pricing: Vec::new(),
                        });
                    } else {
                        patches.push((date.clone(), conversation_id.to_string(), fetched.clone()));
                    }
                    fetched
                }
            };
            for d in details {
                let ddate = local_date_of(d.ts).unwrap_or_else(|| date.clone());
                out.push(UsageSessionView {
                    user_id: uid.to_string(),
                    account_name: acc.name.clone(),
                    session_id: conversation_id.to_string(),
                    ts: d.ts,
                    date: ddate,
                    model: d.model.clone(),
                    mode: String::new(),
                    credits: d.credits,
                    cost_money: 0.0,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    preview: display_conversation_title(&d.preview),
                    record_id: d.id.clone(),
                    call_count: 1,
                    ts_end: d.ts_end.max(d.ts),
                    group_id: String::new(),
                });
            }
        }
    }
    if !patches.is_empty() {
        persist_conversation_details(state, uid, &patches);
    }
    out.sort_by(|a, b| a.ts.cmp(&b.ts));
    out
}

/// 把懒加载得到的子明细回写缓存（持表级互斥，避免与同步写互相覆盖）。
fn persist_conversation_details(
    state: &AppState,
    uid: &str,
    patches: &[(String, String, Vec<UsageConversationDetail>)],
) {
    let _guard = USAGE_HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::db(&state.data_dir);
    let mut cache: CacheFile =
        serde_json::from_value(crate::store::docs::usage_history_load(&db)).unwrap_or_default();
    let Some(acc) = cache.accounts.get_mut(uid) else {
        return;
    };
    for (date, conversation_id, details) in patches {
        if let Some(list) = acc.conversations.get_mut(date) {
            for row in list.iter_mut() {
                if row.conversation_id == *conversation_id && row.details.is_none() {
                    let first = details.iter().map(|d| d.ts).filter(|t| *t > 0).min();
                    let last = details.iter().map(|d| d.ts_end).filter(|t| *t > 0).max();
                    if let Some(f) = first {
                        row.ts = f;
                    }
                    if let Some(l) = last {
                        row.ts_end = l;
                    }
                    row.details = Some(details.clone());
                }
            }
        }
    }
    if let Err(e) = serde_json::to_value(&cache)
        .map_err(|e| e.to_string())
        .and_then(|v| crate::store::docs::usage_history_save(&db, &v))
    {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("[usage_history] 会话子明细回写失败: {e}"),
        );
    }
}

/// schema v2 的 Trae 会话明细查询：直接输出官网会话级分组 + 展开子明细。
fn query_trae_conversations(
    state: &AppState,
    cache: &CacheFile,
    start: &str,
    end: &str,
    model_filter: Option<&str>,
    uid_filter: Option<&str>,
    page: u32,
    page_size: u32,
    group_id: Option<&str>,
) -> UsageSessionsResult {
    let fetched_at = cache.fetched_at.unwrap_or(0);
    // 账号清单以 vault 为准（与旧 v1 路径口径一致）：已删除账号的缓存行不展示
    let allowed_uids: std::collections::HashSet<String> = crate::vault::load_accounts(state)
        .accounts
        .iter()
        .filter_map(|a| a.user_id.clone().filter(|u| !u.is_empty()))
        .collect();
    let mut all_groups = collect_conversation_groups(cache, start, end, uid_filter);
    all_groups.retain(|g| allowed_uids.contains(&g.uid));
    // 清空全部后的水位线过滤：刷新/增量重拉从官网写回的旧会话（最后活动早于清空时刻）
    // 不再展示；清空后仍有新活动的会话（最新条目时间 >= 水位线）正常展示
    let cutoff = crate::commands::sessions_admin::sessions_clear_cutoff(state, "trae");
    if cutoff > 0 {
        all_groups.retain(|g| g.ts_end.max(g.ts) >= cutoff);
    }
    let mut models_set: BTreeSet<String> = BTreeSet::new();
    for g in &all_groups {
        if g.models.is_empty() {
            models_set.insert("未知模型".to_string());
        } else {
            for m in &g.models {
                models_set.insert(m.clone());
            }
        }
    }
    let models: Vec<String> = models_set.into_iter().collect();

    // 下钻：group_id = c:<uid>:<conversation_id>
    if let Some(gid) = group_id {
        if let Some(rest) = gid.strip_prefix("c:") {
            let mut parts = rest.splitn(2, ':');
            let uid = parts.next().unwrap_or("");
            let conv_id = parts.next().unwrap_or("");
            if !allowed_uids.contains(uid) {
                return UsageSessionsResult {
                    fetched_at,
                    page: 1,
                    page_size: 1,
                    models,
                    ..Default::default()
                };
            }
            let rows = collect_conversation_details(state, cache, start, end, uid, conv_id);
            let n = rows.len() as u64;
            return UsageSessionsResult {
                fetched_at,
                total: n,
                credits_total: rows.iter().map(|r| r.credits).sum(),
                page: 1,
                page_size: n.max(1) as u32,
                rows,
                models,
                calls_total: n,
            };
        }
    }

    let mut filtered: Vec<&ConversationAgg> = all_groups
        .iter()
        .filter(|g| model_filter.map_or(true, |f| conv_matches_model(g, f)))
        .collect();
    filtered.sort_by(|a, b| {
        b.ts_end
            .max(b.ts)
            .cmp(&a.ts_end.max(a.ts))
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let total = filtered.len() as u64;
    let credits_total = filtered.iter().map(|g| g.credits).sum();
    // primary 接口不返回子请求数，calls_total 无可靠口径：返回会话数（与 total 相等，
    // 前端不再把未知请求数展示为「N 次请求」）；子明细条数以展开后实际返回行数为准
    let calls_total = total;
    let total_pages = total.div_ceil(page_size as u64).max(1) as u32;
    let page = page.min(total_pages);
    let begin = ((page as u64 - 1).saturating_mul(page_size as u64)) as usize;
    let rows: Vec<UsageSessionView> = filtered
        .into_iter()
        .skip(begin)
        .take(page_size as usize)
        .map(|g| {
            // 展示时间取会话组最新条目时间：排序与时间列口径一致，
            // 早前创建的会话后续继续对话时会显示最近活动时间并排到最前
            let latest_ts = g.ts_end.max(g.ts);
            UsageSessionView {
                user_id: g.uid.clone(),
                account_name: g.account_name.clone(),
                session_id: g.conversation_id.clone(),
                ts: latest_ts,
                date: local_date_of(latest_ts).unwrap_or_else(|| g.first_date.clone()),
                model: model_label_from_names(&g.models),
                mode: String::new(),
                credits: g.credits,
                cost_money: 0.0,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                preview: g.title.clone(),
                record_id: String::new(),
                // 0 = 未知子明细条数（官网 primary 未提供，展开时懒加载实际明细）
                call_count: 0,
                ts_end: latest_ts,
                group_id: format!("c:{}:{}", g.uid, g.conversation_id),
            }
        })
        .collect();
    UsageSessionsResult {
        fetched_at,
        total,
        credits_total,
        page,
        page_size,
        rows,
        models,
        calls_total,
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
    /// 会话内子明细条数（0 = 未知，官网 primary 不返回；展开时懒加载实际明细）
    #[serde(default)]
    pub call_count: u32,
    /// 会话最后活动时间（Unix 秒；旧行 = ts）
    #[serde(default)]
    pub ts_end: i64,
    /// 会话聚合组稳定 id（前端展开下钻用；旧行为空）
    #[serde(default)]
    pub group_id: String,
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
    /// 过滤后请求总数（官网新接口会话口径下 = 会话数）
    #[serde(default)]
    pub calls_total: u64,
}

/// 会话明细查询（纯缓存零网络；issue #82 会话明细 Tab）。
/// 区间 [start, end] 按本地日字符串（YYYY-MM-DD 字典序即时间序）比较；
/// model/user_id 可选过滤；按会话时间倒序分页返回。
#[tauri::command(async)]
pub fn usage_sessions_query(
    state: State<AppState>,
    start: String,
    end: String,
    model: Option<String>,
    user_id: Option<String>,
    page: Option<u32>,
    page_size: Option<u32>,
    // 合并显示参数：官网新接口（schema v2）已直接返回会话级分组，保留参数兼容前端
    grouped: Option<bool>,
    gap_seconds: Option<i64>,
    // 下钻：传入会话聚合组 id 时返回该组全部子明细行（不分页）
    group_id: Option<String>,
) -> Result<UsageSessionsResult, String> {
    let _ = (grouped, gap_seconds);
    let cache: CacheFile = serde_json::from_value(
        crate::store::docs::usage_history_load(&crate::store::db(&state.data_dir)),
    )
    .unwrap_or_default();

    let page = page.unwrap_or(1).max(1);
    let page_size = page_size.unwrap_or(50).clamp(1, 200);
    let model_filter = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let uid_filter = user_id.as_deref().map(str::trim).filter(|u| !u.is_empty());

    // schema v2（新用量接口）：Trae 会话明细直接以官网会话分组为准
    if cache.schema.unwrap_or(1) >= USAGE_SCHEMA_VERSION {
        return Ok(query_trae_conversations(
            &state,
            &cache,
            start.trim(),
            end.trim(),
            model_filter,
            uid_filter,
            page,
            page_size,
            group_id
                .as_deref()
                .map(str::trim)
                .filter(|g| !g.is_empty()),
        ));
    }

    // 账号清单以 vault 为准（与聚合视图口径一致：已删除账号的缓存行不展示）
    let accounts = crate::vault::load_accounts(&state);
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
                    call_count: 1,
                    ts_end: r.ts,
                    group_id: String::new(),
                });
            }
        }
    }

    // 新会话在前（同 ts 按 session_id 稳定排序）
    rows.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.session_id.cmp(&a.session_id)));
    let total = rows.len() as u64;
    let credits_total = rows.iter().map(|r| r.credits).sum();
    // 页码夹取：越界页回夹到最后一页（数据减少后翻页不再出现空页）；乘法 u64 饱和
    let total_pages = total.div_ceil(page_size as u64).max(1) as u32;
    let page = page.min(total_pages);
    let begin = ((page as u64 - 1).saturating_mul(page_size as u64)) as usize;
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
        calls_total: total,
    })
}

/// 清理 Trae 会话明细缓存（before_date=None 清空全部；Some(d) 删除 date < d 的记录）。
/// 只删会话明细（usage_history_conversations / 旧 usage_history_sessions），保留
/// usage_history_days 日聚合（积分/Token 统计不受影响）。
pub fn clear_trae_sessions_detail(state: &AppState, before_date: Option<&str>) -> Result<u64, String> {
    let _guard = USAGE_HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::db(&state.data_dir);
    let mut deleted = 0u64;
    db.with_conn(|c| {
        let n = match before_date {
            Some(d) => c.execute("DELETE FROM usage_history_conversations WHERE date < ?1", [d])?,
            None => c.execute("DELETE FROM usage_history_conversations", [])?,
        };
        let m = match before_date {
            Some(d) => c.execute("DELETE FROM usage_history_sessions WHERE date < ?1", [d])?,
            None => c.execute("DELETE FROM usage_history_sessions", [])?,
        };
        deleted += (n + m) as u64;
        Ok(())
    })?;
    Ok(deleted)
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

    /// 回归：增量重拉当日时新接口会话行必须被替换而非叠加（与 daily 同语义）
    #[test]
    fn conversations_refetch_replaces_same_day_without_duplication() {
        let mut entry = CachedAccount::default();
        entry.conversations.insert(
            "2026-09-09".into(),
            vec![UsageConversationRow {
                conversation_id: "c-old".into(),
                credits: 1.0,
                ..Default::default()
            }],
        );
        entry.conversations.insert(
            "2026-09-10".into(),
            vec![
                UsageConversationRow {
                    conversation_id: "c1".into(),
                    credits: 2.0,
                    ..Default::default()
                },
                UsageConversationRow {
                    conversation_id: "c2".into(),
                    credits: 3.0,
                    ..Default::default()
                },
            ],
        );
        entry.sessions.insert(
            "2026-09-10".into(),
            vec![UsageSessionRow {
                ts: 1,
                ..Default::default()
            }],
        );

        let mut new_agg = BTreeMap::new();
        new_agg.insert("2026-09-10".into(), UsageDayStat::default());
        let mut new_conversations: BTreeMap<String, Vec<UsageConversationRow>> = BTreeMap::new();
        new_conversations.insert(
            "2026-09-10".into(),
            vec![UsageConversationRow {
                conversation_id: "c-new".into(),
                credits: 4.0,
                ..Default::default()
            }],
        );

        apply_conversation_fetch_result(&mut entry, new_agg, new_conversations, "2026-09-10");
        // 当日重拉：旧会话行被替换，不叠加；旧 sessions 表清空
        assert_eq!(entry.conversations["2026-09-10"].len(), 1);
        assert_eq!(entry.conversations["2026-09-10"][0].conversation_id, "c-new");
        assert!(entry.sessions.is_empty());
        // 更早日期保持不动
        assert_eq!(entry.conversations["2026-09-09"].len(), 1);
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
/// 新接口：primary item 字段映射（会话 id/标题/模型/分源积分/毫秒时间）
    #[test]
    fn parse_primary_item_maps_new_api_fields() {
        let v = json!({
            "primary_aggregation_id": "conv-1",
            "primary_display_name": "同步main分支并优化dev分支",
            "usage_amount": 12.5,
            "billing_source_usage_count": { "trae": 12.5, "doubao": 0 },
            "last_occurred_at": 1_795_955_159_301i64,
            "models": [
                { "model": "deepseek-v4.1-flash", "model_display_name": "DeepSeek-V4.1-Flash" }
            ]
        });
        let row = parse_primary_item(&v).unwrap();
        assert_eq!(row.conversation_id, "conv-1");
        assert_eq!(row.title, "同步main分支并优化dev分支");
        assert!((row.credits - 12.5).abs() < 1e-9);
        assert!((row.trae_credits - 12.5).abs() < 1e-9);
        assert_eq!(row.ts, 1_795_955_159);
        assert_eq!(row.ts_end, row.ts);
        assert_eq!(row.models.len(), 1);
        assert_eq!(row.models[0].display_name, "DeepSeek-V4.1-Flash");
        assert!(row.details.is_none());
        // 空 conversation_id 不伪造会话
        assert!(parse_primary_item(&json!({"primary_display_name": "x"})).is_none());
    }

    /// 新接口：detail item 字段映射（子消息、模型计费拆项、时间）
    #[test]
    fn parse_detail_item_maps_pricing_and_models() {
        let v = json!({
            "secondary_aggregation_id": "turn-1",
            "secondary_display_name": "现在只要一通过网关使用Trae就出现如图",
            "usage_amount": 11.38,
            "first_occurred_at": 1_795_959_617_377i64,
            "last_occurred_at": 1_795_959_791_901i64,
            "pricing_details": [
                { "discount_type": "discount", "usage_amount": 11.38, "user_selected_model_display_name": "DeepSeek-V4.1-Flash-1214" }
            ]
        });
        let d = parse_detail_item(&v, &[]);
        assert_eq!(d.id, "turn-1");
        assert_eq!(d.preview, "现在只要一通过网关使用Trae就出现如图");
        assert!((d.credits - 11.38).abs() < 1e-9);
        assert_eq!(d.ts, 1_795_959_617);
        assert_eq!(d.ts_end, 1_795_959_791);
        assert_eq!(d.model, "DeepSeek-V4.1-Flash-1214");
        assert_eq!(d.pricing.len(), 1);
        // pricing 缺失时回落会话单模型
        let fallback = vec![UsageModelInfo {
            model: "m".into(),
            display_name: "模型A".into(),
        }];
        let d2 = parse_detail_item(&json!({"usage_amount": 1.0}), &fallback);
        assert_eq!(d2.model, "模型A");
        assert_eq!(d2.pricing.len(), 1);
    }

    /// 新接口：单日聚合模型分布（单模型直归 / 多模型按明细拆项 / 空模型归未知）
    #[test]
    fn aggregate_day_from_conversations_splits_models() {
        let single = UsageConversationRow {
            conversation_id: "c1".into(),
            trae_credits: 2.0,
            credits: 2.0,
            models: vec![UsageModelInfo {
                model: "m1".into(),
                display_name: "模型A".into(),
            }],
            ..Default::default()
        };
        let multi = UsageConversationRow {
            conversation_id: "c2".into(),
            trae_credits: 3.0,
            credits: 3.0,
            models: vec![
                UsageModelInfo { model: "m1".into(), display_name: "模型A".into() },
                UsageModelInfo { model: "m2".into(), display_name: "模型B".into() },
            ],
            details: Some(vec![
                UsageConversationDetail {
                    credits: 1.0,
                    pricing: vec![UsageModelAmount { model: "模型A".into(), credits: 1.0 }],
                    ..Default::default()
                },
                UsageConversationDetail {
                    credits: 2.0,
                    pricing: vec![UsageModelAmount { model: "模型B".into(), credits: 2.0 }],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let unknown = UsageConversationRow {
            conversation_id: "c3".into(),
            trae_credits: 0.5,
            credits: 0.5,
            ..Default::default()
        };
        let stat = aggregate_day_from_conversations("2026-12-23", &[single, multi, unknown]);
        assert_eq!(stat.date, "2026-12-23");
        assert!((stat.credits - 5.5).abs() < 1e-9);
        assert_eq!(stat.sessions, 3);
        assert!((stat.models["模型A"] - 3.0).abs() < 1e-9);
        assert!((stat.models["模型B"] - 2.0).abs() < 1e-9);
        assert!((stat.models["未知模型"] - 0.5).abs() < 1e-9);
    }

    /// 新接口：跨天会话按 conversation_id 合并（标题/模型并集/积分求和/时间范围）
    #[test]
    fn collect_conversation_groups_merges_across_days() {
        let mut cache = CacheFile::default();
        let mut acc = CachedAccount::default();
        acc.name = "甲".into();
        acc.conversations.insert(
            "2026-12-22".into(),
            vec![UsageConversationRow {
                conversation_id: "conv-1".into(),
                ts: 100,
                ts_end: 200,
                credits: 1.5,
                title: "旧标题".into(),
                models: vec![UsageModelInfo { model: "m1".into(), display_name: "模型A".into() }],
                ..Default::default()
            }],
        );
        acc.conversations.insert(
            "2026-12-23".into(),
            vec![UsageConversationRow {
                conversation_id: "conv-1".into(),
                ts: 300,
                ts_end: 400,
                credits: 2.5,
                title: "新标题".into(),
                models: vec![UsageModelInfo { model: "m2".into(), display_name: "模型B".into() }],
                ..Default::default()
            }],
        );
        cache.accounts.insert("u1".into(), acc);
        let groups = collect_conversation_groups(&cache, "2026-12-22", "2026-12-23", None);
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert!((g.credits - 4.0).abs() < 1e-9);
        assert_eq!(g.ts, 100);
        assert_eq!(g.ts_end, 400);
        assert_eq!(g.title, "新标题");
        assert_eq!(g.models, vec!["模型A".to_string(), "模型B".to_string()]);
    }

    /// 会话组排序：按组内最新条目时间倒序（早前创建后续继续对话的组排最前）
    #[test]
    fn collect_conversation_groups_sorts_by_latest_entry() {
        let mut cache = CacheFile::default();
        let mut acc = CachedAccount::default();
        acc.name = "甲".into();
        acc.conversations.insert(
            "2026-12-22".into(),
            vec![
                UsageConversationRow {
                    conversation_id: "early-start-late-end".into(),
                    ts: 100,
                    ts_end: 900,
                    ..Default::default()
                },
                UsageConversationRow {
                    conversation_id: "later-only".into(),
                    ts: 500,
                    ts_end: 500,
                    ..Default::default()
                },
                UsageConversationRow {
                    conversation_id: "mid".into(),
                    ts: 200,
                    ts_end: 600,
                    ..Default::default()
                },
            ],
        );
        cache.accounts.insert("u1".into(), acc);
        let groups = collect_conversation_groups(&cache, "2026-12-22", "2026-12-22", None);
        let ids: Vec<&str> = groups.iter().map(|g| g.conversation_id.as_str()).collect();
        assert_eq!(ids, vec!["early-start-late-end", "mid", "later-only"]);
    }

    /// 上游 20 字符截断标题的展示清洗：半截注入标签/标题维护前缀不再裸上屏
    #[test]
    fn sanitize_conversation_title_handles_truncated_injection_tags() {
        assert_eq!(sanitize_conversation_title("<system-reminder>\nTi"), "");
        assert_eq!(sanitize_conversation_title("<system-reminder>\nS"), "");
        assert_eq!(sanitize_conversation_title("<env>\n\n- Primary wor"), "环境上下文");
        assert_eq!(sanitize_conversation_title("Update the session t"), "会话标题维护");
        assert_eq!(sanitize_conversation_title("Generate the session"), "会话标题维护");
        assert_eq!(
            sanitize_conversation_title("<system-reminder>注意规范</system-reminder>继续"),
            "继续"
        );
        assert_eq!(sanitize_conversation_title("正常标题"), "正常标题");
    }

    /// 会话组标题清洗后为空时回退「未命名会话」，避免出现裸标签
    #[test]
    fn collect_conversation_groups_sanitizes_title_with_fallback() {
        let mut cache = CacheFile::default();
        let mut acc = CachedAccount::default();
        acc.name = "甲".into();
        acc.conversations.insert(
            "2026-12-23".into(),
            vec![
                UsageConversationRow {
                    conversation_id: "c1".into(),
                    ts: 100,
                    ts_end: 100,
                    title: "<system-reminder>\nTi".into(),
                    ..Default::default()
                },
                UsageConversationRow {
                    conversation_id: "c2".into(),
                    ts: 200,
                    ts_end: 200,
                    title: "Update the session t".into(),
                    ..Default::default()
                },
                UsageConversationRow {
                    conversation_id: "c3".into(),
                    ts: 300,
                    ts_end: 300,
                    title: "正常标题".into(),
                    ..Default::default()
                },
            ],
        );
        cache.accounts.insert("u1".into(), acc);
        let groups = collect_conversation_groups(&cache, "2026-12-23", "2026-12-23", None);
        let title_of = |id: &str| {
            groups
                .iter()
                .find(|g| g.conversation_id == id)
                .map(|g| g.title.as_str())
                .unwrap()
        };
        assert_eq!(title_of("c1"), "未命名会话");
        assert_eq!(title_of("c2"), "会话标题维护");
        assert_eq!(title_of("c3"), "正常标题");
    }
}
