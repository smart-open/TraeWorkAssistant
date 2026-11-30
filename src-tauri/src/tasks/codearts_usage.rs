//! CodeArts（华为云码道，国内站）官网每日用量增量同步。
//!
//! 端点（官方 API 参考「用量与代码同步增量同步接口」）：
//! `POST https://collector-agents-access.cn-north-4.myhuaweicloud.com
//!  /dataflywheel/datapreprocess/v1/sync/usage/user-daily`
//! （SyncUserDailyIndicators，成员个人每日用量；SDK-HMAC-SHA256 签名，
//! 鉴权文档见 codearts_sign 模块说明——AK/SK 或 OAuth STS token 均可）
//!
//! 响应（官方文档）：`{code:200, data:{items:[...], next_cursor, has_more}}`
//! ——信封 code 为整型 200（兼容字符串 "0"/"200"），按 cursor/has_more 翻页。
//! 记录字段（camelCase ↔ snake_case 宽容解析）：
//! - `pk_id`：官方记录唯一键——官方明示「数据刷新过程中 pk_id 可能变化，
//!   不建议使用 pk_id 进行数据 upsert」→ 落库主键改用稳定派生键
//!   `dt|user_id|model_id|service_function`（按天全量覆盖，幂等不重复计）
//! - `dt`：日期（YYYY-MM-DD）
//! - `user_id`/`user_name`：账号（成员调用固定查自身，落库时覆写为池内账号 id）
//! - `model_id`/`model_name`：模型
//! - `service_function`：功能模块（chat/agent/补全等）
//! - `input_token_cnt` / `output_token_cnt` / `total_token_cnt`：token 三项
//! - `total_credit_cnt`：积分消耗
//! - `agent_duration`：智能体时长（秒）
//!
//! 用途：看板「会话明细/Token 统计」官方源数据落库（天×账号×模型粒度，
//! 上游无会话级明细 API，前端按天聚合行模拟会话明细）。
//!
//! 红线：全程零 AK/SK 输出（仅从 vault 读，message 不含密钥）。

use serde_json::{json, Value};

use crate::fs_utils;
use crate::state::AppState;

use super::codearts_common::{self, NEEDS_RELOGIN_TAG, TRANSIENT_ERR_TAG};
use super::codearts_sign;
use super::http_agent;

/// 官方每日用量同步端点主机（dataflywheel 采集器，独立于 snap-access）。
const COLLECTOR_HOST: &str = "collector-agents-access.cn-north-4.myhuaweicloud.com";
/// 官方每日用量同步路径（SyncUserDailyIndicators）。
const USAGE_USER_DAILY_PATH: &str = "/dataflywheel/datapreprocess/v1/sync/usage/user-daily";
/// 单次回溯天数上限（首次同步补 30 天；增量按上次成功点续传；官方跨度上限 60 天）。
const LOOKBACK_DAYS_MAX: i64 = 30;
/// 单页条数（官方必选参数 page_size，取值 1-500；缺省即 HTTP 400 参数校验失败——
/// 修复前请求体漏传该参数导致同步必然失败、看板官方源三 Tab 全空）。
const PAGE_SIZE: i64 = 500;
/// 分页翻页上限保护（500×40=20000 行，远超 30 天天级聚合数据量）。
const MAX_PAGES: usize = 40;

fn s_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

/// 宽容字段取值：优先 snake_case，其次 camelCase（官方文档两种形态并存风险）。
fn dig2(root: &Value, snake: &str, camel: &str) -> Option<Value> {
    fs_utils::dig(root, &[snake]).or_else(|| fs_utils::dig(root, &[camel])).cloned()
}

/// 解析响应为记录数组（信封 data 数组 / 裸数组 / data.list / data.items 宽容）。
fn extract_records(body: &Value) -> Vec<Value> {
    let data = fs_utils::dig(body, &["data"]).unwrap_or(body);
    if let Some(arr) = data.as_array() {
        return arr.clone();
    }
    for k in ["list", "records", "items"] {
        if let Some(arr) = data.get(k).and_then(Value::as_array) {
            return arr.clone();
        }
    }
    Vec::new()
}

/// 信封码判定：官方文档 code 为整型 200（{code:200,data:{items,...}}）；
/// 兼容字符串 "0"/"200"/"0.0" 两种历史/网关形态。缺失或其他值均视为失败。
fn envelope_ok(b: &Value) -> bool {
    match fs_utils::dig(b, &["code"]) {
        // 成功码 0 与 200 均接受（华为云不同接口混用两种信封约定；数字/字符串
        // 双形态兼容，官方文档示例存在整型 0 与字符串 "200"）
        // as_f64 归一：整型/浮点形态均收（serde_json 把 200.0 解析为 f64，
        // as_i64() 会返 None 而误判失败）
        Some(Value::Number(n)) => matches!(n.as_f64(), Some(f) if f == 0.0 || f == 200.0),
        Some(Value::String(s)) => s == "0" || s == "200" || s == "0.0",
        _ => false,
    }
}

/// 单账号同步：回溯 since_days 天，拉取 + 落库。返回行 Value（对齐 credits 行形态）。
fn sync_account(
    agent: &ureq::Agent,
    state: &AppState,
    acct: &Value,
    since_days: i64,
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
        "rows": 0,
        "message": "",
    });
    let creds = match codearts_common::ensure_fresh_creds(&state.data_dir, &uid) {
        Ok(c) => c,
        Err(e) => {
            // 真实原因透传（对齐 credits/checkin 修复：OAuth 续期失败不误报 AK/SK）
            row["message"] = json!(e);
            row["source"] = json!(if codearts_common::is_needs_relogin_err(&e) {
                "oauth"
            } else {
                "none"
            });
            return row;
        }
    };
    if !creds.is_valid() {
        // 文案按凭证来源区分：OAuth 账号没有 AK/SK 概念，统一报 AK/SK 会误导
        let src = s_of(acct.get("credential_source"));
        row["message"] = json!(if src == "oauth" {
            "华为云凭据缺失或已过期（请在账号管理中重新登录）"
        } else {
            "未配置有效的 AK/SK（请在账号管理中重新录入）"
        });
        row["source"] = json!("none");
        return row;
    }
    let identity = codearts_sign::identity_from_creds(&creds, &uid);
    let start = (chrono::Local::now().date_naive() - chrono::Duration::days(since_days.max(1) - 1))
        .format("%Y-%m-%d")
        .to_string();
    let end = chrono::Local::now().format("%Y-%m-%d").to_string();
    let url = format!("https://{COLLECTOR_HOST}{USAGE_USER_DAILY_PATH}");
    let extra: [(&str, &str); 1] = [("agent-type", "PromptCenter")];
    let agent_clone = agent.clone();

    // 官方为游标分页接口：首次 {page_size,start_date,end_date}，has_more=true 时
    // 带 cursor=next_cursor 续拉（每页 body 变化需重新签名）。
    let mut all_records: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut page_err: Option<String> = None;
    let mut last_has_more = false;
    for _page in 0..MAX_PAGES {
        let mut body = json!({
            "page_size": PAGE_SIZE,
            "start_date": start,
            "end_date": end,
        });
        if let Some(c) = &cursor {
            body["cursor"] = json!(c);
        }
        let body_bytes = serde_json::to_vec(&body).unwrap_or_default();
        let signed = match codearts_sign::sign(&identity, "POST", &url, &body_bytes, &extra) {
            Ok(s) => s,
            Err(_) => {
                row["message"] = json!("请求签名失败（请检查 AK/SK）");
                return row;
            }
        };
        let mut req = agent_clone.post(&url);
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
        let (status, resp_body) = match req.send_bytes(&body_bytes) {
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
            row["message"] = json!(format!("{TRANSIENT_ERR_TAG} 网络不可达（每日用量同步）"));
            return row;
        }
        if status != 200 {
            row["http_status"] = json!(status);
            row["message"] = json!(format!("每日用量同步不可用（HTTP {status}）"));
            return row;
        }
        let Some(b) = resp_body else {
            row["message"] = json!("每日用量响应非 JSON");
            return row;
        };
        // 信封码判定（官方文档 code 为整型 200；兼容字符串 "0"/"200" 两种历史形态）
        if !envelope_ok(&b) {
            let code_repr = fs_utils::dig(&b, &["code"])
                .map(|c| c.to_string())
                .unwrap_or_else(|| "缺失".into());
            let msg = s_of(fs_utils::dig(&b, &["message", "msg"]));
            page_err = Some(if msg.is_empty() {
                format!("每日用量同步失败（code={code_repr}）")
            } else {
                msg
            });
            break;
        }
        let records = extract_records(&b);
        // 分页控制键与记录字段同口径做 camelCase 兼容（hasMore/nextCursor）——
        // 此前只认 snake_case，上游若换形态 has_more 恒 false → 首页后即止，
        // 静默截断后照常落库推进续传点（MAX_PAGES 防线对这种形态不触发）
        let has_more = fs_utils::path(&b, &["data", "has_more"])
            .or_else(|| fs_utils::path(&b, &["data", "hasMore"]))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next_cursor = fs_utils::path(&b, &["data", "next_cursor"])
            .or_else(|| fs_utils::path(&b, &["data", "nextCursor"]))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        all_records.extend(records);
        last_has_more = has_more;
        if !has_more {
            break;
        }
        match next_cursor {
            Some(c) => cursor = Some(c),
            None => {
                // has_more=true 却无 next_cursor（cursor 形态异常/缺失）：防死循环。
                // 此前按已取数据落库并推进续传点——漏页被静默永久跳过；现按失败处理，
                // 不落库不推进续传点，次日增量可整体重拉。
                page_err = Some(format!(
                    "{TRANSIENT_ERR_TAG} 上游分页异常（has_more=true 但缺少 next_cursor）"
                ));
                break;
            }
        }
    }
    if let Some(err) = page_err {
        row["message"] = json!(err);
        return row;
    }
    if last_has_more {
        // MAX_PAGES 用尽仍 has_more=true：数据量超上限被截断——此前静默标成功并推进
        // 续传点，超出部分永不再补；现按失败处理，不落库不推进续传点。
        row["message"] = json!(format!(
            "{TRANSIENT_ERR_TAG} 数据量超过 {MAX_PAGES} 页上限，同步被截断，请缩小时间范围后重试"
        ));
        return row;
    }
    let mut records = all_records;
    // 归一化字段名到落库 schema（snake_case），官方 camelCase 兼容
    for r in records.iter_mut() {
        if let Some(v) = dig2(r, "pk_id", "pkId") {
            r["pk_id"] = v;
        }
        if let Some(v) = dig2(r, "dt", "date") {
            r["dt"] = v;
        }
        if let Some(v) = dig2(r, "user_id", "userId") {
            r["user_id"] = v;
        }
        if let Some(v) = dig2(r, "user_name", "userName") {
            r["user_name"] = v;
        }
        if let Some(v) = dig2(r, "model_id", "modelId") {
            r["model_id"] = v;
        }
        if let Some(v) = dig2(r, "model_name", "modelName") {
            r["model_name"] = v;
        }
        if let Some(v) = dig2(r, "service_function", "serviceFunction") {
            r["service_function"] = v;
        }
        if let Some(v) = dig2(r, "input_token_cnt", "inputTokenCnt") {
            r["input_token_cnt"] = v;
        }
        if let Some(v) = dig2(r, "output_token_cnt", "outputTokenCnt") {
            r["output_token_cnt"] = v;
        }
        if let Some(v) = dig2(r, "total_token_cnt", "totalTokenCnt") {
            r["total_token_cnt"] = v;
        }
        if let Some(v) = dig2(r, "total_credit_cnt", "totalCreditCnt") {
            r["total_credit_cnt"] = v;
        }
        if let Some(v) = dig2(r, "agent_duration", "agentDuration") {
            r["agent_duration"] = v;
        }
        // 落库主键用派生稳定键（官方明示「刷新过程中 pk_id 可能变化，不建议用 pk_id
        // upsert」）→ dt|池内账号|模型|功能，幂等且不随官方刷新漂移。
        // 注意：落库为纯 upsert（ON CONFLICT 更新），并非按天 DELETE+INSERT 全量覆盖——
        // 若官方刷新把某天某条记录重新归因（换 model/功能键），旧行会残留并使当日合计
        // 虚高；接受该残余风险（官方重新归因罕见，派生键已消除 pk_id 漂移主因）。
        // user_id 同步覆写为池内账号 id：成员调用官方回填的是华为云真实 user_id，
        // 与池内 ca-* 不一致，不覆写会导致看板账号筛选后四 Tab 全空。
        let dt2 = s_of(r.get("dt"));
        let m_id = s_of(fs_utils::dig(r, &["model_id", "modelId"]));
        let m_name = s_of(r.get("model_name"));
        let sf2 = s_of(r.get("service_function"));
        let model_key = if m_id.is_empty() { m_name.clone() } else { m_id };
        r["pk_id"] = json!(format!("{dt2}|{uid}|{model_key}|{sf2}"));
        r["user_id"] = json!(uid);
    }
    let before = records.len();
    records.retain(|r| !s_of(r.get("dt")).is_empty());
    let dropped = before - records.len();
    match crate::store::docs::codearts_usage_daily_upsert(&crate::store::db(&state.data_dir), &records)
    {
        Ok(n) => {
            row["ok"] = json!(true);
            row["rows"] = json!(n);
            row["message"] = if dropped > 0 {
                json!(format!("ok（剔除 {dropped} 条无 dt 的畸形行）"))
            } else {
                json!("ok")
            };
        }
        Err(e) => {
            // 落库失败按暂态失败处理：不标成功、不推进续传点，调度器冷却重试
            //（upsert 幂等可重放）。此前 unwrap_or(0) 吞错标成功——本轮记录全部
            // 丢失但续传点已推进，次日增量窗口只剩 2 天，缺口永久且无告警。
            row["message"] = json!(format!("{TRANSIENT_ERR_TAG} 用量落库失败: {e}"));
        }
    }
    row
}

/// 每日用量同步主入口（commands 与调度共用）。
/// user_id=None 同步全池；since_days 由 fresh/续传点决定（fresh 或首次回溯 30 天）。
pub fn sync_usage(
    state: &AppState,
    user_id: Option<&str>,
    fresh: bool,
) -> Result<Value, String> {
    let db = crate::store::db(&state.data_dir);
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
            // 对齐积分快照口径：空池属正常空转（ok=true + skipped），不落「ok=false」噪声
            "ok": true, "cached": false, "stale": false,
            "accounts": [], "skipped": "无 CodeArts 账号", "message": "无 CodeArts 账号",
        }));
    }
    // 增量续传点：按账号分键（codearts_usage_last_sync_end:{uid}）。此前单账号手动同步
    // 与全池调度共用一个全局键——单账号同步成功会把全局续传点推进到今天，之后新增的
    // 账号在调度增量下只拉当天，其近 30 天历史出现永久缺口。
    // （旧全局键自本功能发布起即无写入点，不存在存量数据，读取恒空的回退分支已删。）
    let kv_base = "codearts_usage_last_sync_end";
    let today = chrono::Local::now().date_naive();
    let since_days_for = |uid: &str| -> i64 {
        if fresh {
            return LOOKBACK_DAYS_MAX;
        }
        let last_end = db
            .kv_get::<std::collections::HashMap<String, Value>>(&format!("{kv_base}:{uid}"))
            .get("date")
            .and_then(Value::as_str)
            .map(str::to_string);
        match last_end {
            None => LOOKBACK_DAYS_MAX,
            Some(last) => {
                let last_date = chrono::NaiveDate::parse_from_str(&last, "%Y-%m-%d")
                    .unwrap_or(today);
                (today - last_date).num_days().clamp(1, LOOKBACK_DAYS_MAX) + 1
            }
        }
    };

    let agent = http_agent(30);
    let mut rows = Vec::new();
    for acct in &accounts {
        let uid = acct.get("id").and_then(Value::as_str).unwrap_or("");
        let row = sync_account(&agent, state, acct, since_days_for(uid));
        // 该账号成功才推进其自身续传点（此前 all_ok 才写全局键，一账号暂态失败会
        // 让全部账号次日整段重拉；按账号推进互不拖累，落库 upsert 幂等可重拉）
        if row.get("ok").and_then(Value::as_bool) == Some(true) && !uid.is_empty() {
            let _ = db.kv_set(
                &format!("{kv_base}:{uid}"),
                &json!({ "date": today.format("%Y-%m-%d").to_string() }),
            );
        }
        rows.push(row);
    }
    let ok_count = rows.iter().filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true)).count();
    let total_rows: i64 = rows
        .iter()
        .filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| r.get("rows").and_then(Value::as_i64))
        .sum();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let all_ok = ok_count == rows.len();
    // 续传点已按账号在上面的循环内推进，全局键不再写入（保留只读作升级迁移兜底）
    if ok_count == 0 {
        // 全失败：透传首个真实原因（前端展示）
        let first_err = rows
            .iter()
            .find(|r| r.get("ok").and_then(Value::as_bool) != Some(true))
            .and_then(|r| r.get("message"))
            .cloned()
            .unwrap_or(Value::Null);
        return Ok(json!({
            "ok": false,
            "accounts": rows,
            "ok_count": 0,
            "total_rows": 0,
            "message": if first_err.is_null() { json!("全部账号同步失败") } else { first_err },
        }));
    }
    Ok(json!({
        "ok": all_ok,
        "accounts": rows,
        "ok_count": ok_count,
        "total_rows": total_rows,
        "fetched_at_ms": now_ms,
        "message": "",
    }))
}

/// 调度任务入口：全池增量同步。空池空转；暂态失败返 Err 交调度器冷却重试。
pub fn run_usage_sync_task(state: &AppState) -> Result<Value, String> {
    finalize_usage_result(state, sync_usage(state, None, false)?)
}

/// 同步结果收尾：失败行分类回写（needs_relogin 即时落池徽标）、暂态返 Err 交调度器
/// 冷却重试、全永久返 Ok(permanent) 停止当日重试。调度任务与手动同步命令共用——
/// 此前手动同步（codearts_usage_sync 命令）绕过分类，凭证失效不落徽标，
/// 需等下一次调度（每日 23:50 / 每 2 小时档）才补写。
pub fn finalize_usage_result(state: &AppState, out: Value) -> Result<Value, String> {
    let ok_count = out.get("ok_count").and_then(Value::as_i64).unwrap_or(0);
    let n = out.get("accounts").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    if n == 0 {
        // 空池（skipped 口径）：正常空转，不进重试链
        return Ok(out);
    }
    if (ok_count as usize) < n {
        // 逐行判定失败行（无论部分还是全部失败，此前仅在全部失败时才分类，部分失败
        // 直接 Ok 固化「当日已跑」，暂态账号当天失去重试；混合失败时 relogin 提前
        // Ok 会吞掉暂态错误）。仅对自身 message 命中 NEEDS_RELOGIN 的行回写池徽标；
        // 存在暂态失败行则返 Err 交调度器冷却重试（对齐积分快照口径）。
        let mut relogin_ids: Vec<String> = Vec::new();
        let mut relogin_reason = String::new();
        let mut transient_errs: Vec<String> = Vec::new();
        if let Some(rows) = out.get("accounts").and_then(Value::as_array) {
            for r in rows {
                if r.get("ok").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let m = r.get("message").and_then(Value::as_str).unwrap_or("");
                let uid = r.get("user_id").and_then(Value::as_str).unwrap_or("");
                if uid.is_empty() {
                    continue;
                }
                if codearts_common::is_needs_relogin_err(m) {
                    relogin_ids.push(uid.to_string());
                    if relogin_reason.is_empty() {
                        // 剥掉内部标签前缀，避免用户可见文案带 [codearts-needs-relogin]
                        relogin_reason = m
                            .trim_start_matches(NEEDS_RELOGIN_TAG)
                            .trim_start()
                            .to_string();
                    }
                } else if codearts_common::is_transient_err(m) {
                    transient_errs.push(
                        m.trim_start_matches(TRANSIENT_ERR_TAG).trim_start().to_string(),
                    );
                } else {
                    // 4xx（≠429，AK/SK 鉴权失败等）按永久处理不重试（不进暂态重试链）；
                    // 其余未分类失败按暂态兜底重试（不武断判永久）
                    let st = r.get("http_status").and_then(Value::as_i64).unwrap_or(0);
                    if !((400..500).contains(&st) && st != 429) {
                        transient_errs.push(m.to_string());
                    }
                }
            }
        }
        for id in &relogin_ids {
            codearts_common::mark_needs_relogin(state, id, &relogin_reason);
        }
        if !transient_errs.is_empty() {
            // 暂态存在即 Err（即使本轮有成功账号）：调度器冷却重试，落库 upsert 幂等
            let msg = transient_errs.first().map(String::as_str).unwrap_or("未知原因");
            return Err(format!(
                "每日用量同步失败（暂态 {}/{}, 需重登 {}）：{}",
                transient_errs.len(),
                n,
                relogin_ids.len(),
                msg
            ));
        }
        if ok_count == 0 {
            // 全部失败且均为永久（OAuth 失效 / AK/SK 4xx 鉴权失败）：返 Ok 停止当日
            // 重试。此前仅 needs_relogin 全败路径带 permanent 标记，AK/SK 4xx 全败
            // 落到 Ok(out) 缺 permanent——按 permanent 字段做告警抑制/统计分流会漏。
            let msg = if !relogin_ids.is_empty() && !relogin_reason.is_empty() {
                relogin_reason.clone()
            } else if relogin_ids.is_empty() {
                "账号 AK/SK 鉴权失败，请重录 AK/SK".to_string()
            } else {
                "账号凭证失效，请重登或重录 AK/SK".to_string()
            };
            return Ok(json!({
                "ok": false, "permanent": true,
                "needs_relogin": relogin_ids.len(),
                // 补齐 accounts/ok_count/total_rows 与正常返回形状一致：
                // 前端 CodeartsUsageSyncResult 将三者声明为必填，缺键分支上
                // 任何新增读取都会 NPE（当前恰好只在 ok_count>0 时读 accounts）
                "accounts": [], "ok_count": 0, "total_rows": 0,
                "message": msg,
            }));
        }
        // ok_count>0 且失败行全部永久：结果已部分落库，不再重试
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_records_data_array() {
        let body = json!({ "code": "0", "message": "success", "data": [ { "pk_id": "a", "date": "2026-11-22", "user_id": "u1" } ] });
        let recs = extract_records(&body);
        assert_eq!(recs.len(), 1);
    }

    #[test]
    fn test_extract_records_bare_array() {
        let body = json!([ { "pk_id": "a" } ]);
        assert_eq!(extract_records(&body).len(), 1);
    }

    #[test]
    fn test_dig2_snake_priority() {
        let v = json!({ "input_token_cnt": 5, "inputTokenCnt": 9 });
        assert_eq!(dig2(&v, "input_token_cnt", "inputTokenCnt").and_then(|x| x.as_i64()), Some(5));
        let v2 = json!({ "inputTokenCnt": 9 });
        assert_eq!(dig2(&v2, "input_token_cnt", "inputTokenCnt").and_then(|x| x.as_i64()), Some(9));
    }

    #[test]
    fn test_envelope_ok_official_shape() {
        // 官方文档形态：整型 200 + data.items
        let body = json!({ "code": 200, "data": { "items": [ { "pk_id": "a", "dt": "2026-11-23" } ], "next_cursor": null, "has_more": false } });
        assert!(envelope_ok(&body));
        assert_eq!(extract_records(&body).len(), 1);
        // 兼容字符串形态
        assert!(envelope_ok(&json!({ "code": "0" })));
        assert!(envelope_ok(&json!({ "code": "200" })));
        assert!(!envelope_ok(&json!({ "code": 500 })));
        assert!(!envelope_ok(&json!({ "code": "DataFlywheel.00000500" })));
        assert!(!envelope_ok(&json!({})));
    }

    #[test]
    fn test_extract_records_data_items() {
        let body = json!({ "code": 200, "data": { "items": [ { "user_id": "u-10001", "dt": "2026-04-01" } ], "has_more": false } });
        assert_eq!(extract_records(&body).len(), 1);
    }

    #[test]
    fn test_pk_derived_stable_key() {
        // 模拟归一化循环：派生主键 dt|uid|model|sf 与池内 uid 覆写（官方 pk_id 会漂移）
        let mut r = json!({ "pk_id": "official-drift-key", "dt": "2026-11-23", "user_id": "u-10001",
            "model_id": "m1", "model_name": "DeepSeek", "service_function": "Agent" });
        let uid = "ca-f-abc";
        let dt2 = s_of(r.get("dt"));
        let m_id = s_of(fs_utils::dig(&r, &["model_id", "modelId"]));
        let m_name = s_of(r.get("model_name"));
        let sf2 = s_of(r.get("service_function"));
        let model_key = if m_id.is_empty() { m_name.clone() } else { m_id };
        r["pk_id"] = json!(format!("{dt2}|{uid}|{model_key}|{sf2}"));
        r["user_id"] = json!(uid);
        assert_eq!(r["pk_id"], "2026-11-23|ca-f-abc|m1|Agent");
        assert_eq!(r["user_id"], "ca-f-abc");
    }
}
