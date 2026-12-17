//! CodeArts 官网每日用量命令域：增量同步 + 落库数据查询（看板官方源）。
//!
//! 数据链路：官方 SyncUserDailyIndicators（天×账号×模型）→ tasks::codearts_usage
//! 增量拉取 → store docs::codearts_usage_daily 落库 → 本模块查询命令。
//! 看板「会话明细 / Token 统计 / 账号积分明细」官方源读取该表（纯缓存零网络）。

use chrono::TimeZone;
use serde_json::{json, Value};
use tauri::State;

use crate::state::AppState;
use crate::tasks::codearts_usage;

/// 每日用量增量同步（user_id=Some 单账号 / None 全池；fresh=true 强制回溯 30 天）。
#[tauri::command(rename_all = "snake_case")]
pub async fn codearts_usage_sync(
    state: State<'_, AppState>,
    user_id: Option<String>,
    fresh: Option<bool>,
) -> Result<Value, String> {
    let st = state.inner().clone();
    let st2 = st.clone();
    let out = tauri::async_runtime::spawn_blocking(move || {
        codearts_usage::sync_usage(&st2, user_id.as_deref(), fresh.unwrap_or(false))
    })
    .await
    .map_err(|e| format!("每日用量同步任务失败: {e}"))??;
    // 手动同步与调度共用收尾分类（needs_relogin 即时落池徽标 + 暂态/永久分流），
    // 此前手动路径绕过分类，凭证失效只当次 message 可见、徽标需等调度补写
    codearts_usage::finalize_usage_result(&st, out)
}

/// 每日用量区间查询（落库数据；date=YYYY-MM-DD；user_id/model 可选过滤）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_usage_daily_query(
    state: State<AppState>,
    start: String,
    end: String,
    user_id: Option<String>,
    model: Option<String>,
) -> Result<Vec<Value>, String> {
    let db = crate::store::db(&state.data_dir);
    crate::store::docs::codearts_usage_daily_query(&db, &start, &end, user_id.as_deref(), model.as_deref())
}

/// 每日用量同步状态（是否已有落库数据 + 最早日期 + 上次同步点；看板空态引导用）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_usage_status(state: State<AppState>) -> Value {
    let db = crate::store::db(&state.data_dir);
    let min = crate::store::docs::codearts_usage_daily_min_date(&db);
    // 续传点按账号分键（codearts_usage_last_sync_end:{uid}），此处聚合各账号键的
    // MAX(date) 作为「上次同步点」——此前读全局键（自功能发布起即无写入点）恒空
    let mut last = String::new();
    if let Some(accounts) = crate::store::docs::codearts_pool_load(&db)
        .get("accounts")
        .and_then(Value::as_array)
    {
        for a in accounts {
            let uid = a.get("id").and_then(Value::as_str).unwrap_or("");
            if uid.is_empty() {
                continue;
            }
            let map = db.kv_get::<std::collections::HashMap<String, Value>>(&format!(
                "codearts_usage_last_sync_end:{uid}"
            ));
            let d = map
                .get("date")
                .and_then(Value::as_str)
                .unwrap_or("");
            if d > last.as_str() {
                last = d.to_string();
            }
        }
    }
    json!({
        "has_data": min.is_some(),
        "min_date": min,
        "last_sync_end": if last.is_empty() { None } else { Some(last) },
    })
}

/// 会话明细（CodeArts 官方源）：官方每日用量按「天×账号×模型」聚合行模拟会话行
/// （上游 SyncUserDailyIndicators 无会话级明细 API；列口径对齐 UsageSessionView）。
/// 纯落库查询零网络；has_data=false 时前端展示同步引导空态。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_usage_sessions_query(
    state: State<AppState>,
    start: String,
    end: String,
    user_id: Option<String>,
    model: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<Value, String> {
    let db = crate::store::db(&state.data_dir);
    let has_data = crate::store::docs::codearts_usage_daily_min_date(&db).is_some();
    let all = crate::store::docs::codearts_usage_daily_query(&db, &start, &end, user_id.as_deref(), model.as_deref())?;
    // 模型清单（过滤态返回的子集不收缩下拉——与 Trae 同口径：全表并集）
    let all_rows = if user_id.is_some() || model.is_some() {
        crate::store::docs::codearts_usage_daily_query(&db, &start, &end, None, None)?
    } else {
        all.clone()
    };
    let models: Vec<String> = {
        let mut ms: Vec<String> = all_rows
            .iter()
            .filter_map(|r| r.get("model").and_then(Value::as_str))
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .collect();
        ms.sort();
        ms.dedup();
        ms
    };
    let credits_total: f64 = all
        .iter()
        .filter_map(|r| r.get("credits").and_then(Value::as_f64))
        .sum();
    // 时间倒序（天粒度 ts 取当日 23:59:59 近似会话时间；无会话概念仅排序用）
    let mut sorted = all;
    sorted.sort_by(|a, b| {
        let ka = a.get("date").and_then(Value::as_str).unwrap_or("");
        let kb = b.get("date").and_then(Value::as_str).unwrap_or("");
        kb.cmp(ka).then_with(|| {
            let ua = a.get("user_id").and_then(Value::as_str).unwrap_or("");
            let ub = b.get("user_id").and_then(Value::as_str).unwrap_or("");
            ua.cmp(ub)
        })
    });
    let total = sorted.len() as i64;
    let ps = page_size.unwrap_or(50).clamp(1, 200);
    let pages = if total == 0 { 1 } else { (total + ps - 1) / ps };
    let p = page.unwrap_or(1).clamp(1, pages);
    let rows: Vec<Value> = sorted
        .iter()
        .skip(((p - 1) * ps) as usize)
        .take(ps as usize)
        .map(|r| {
            let date = r.get("date").and_then(Value::as_str).unwrap_or("");
            // ts 按本地时区构造（前端「时间」列直接展示该值）：此前 and_utc() 会把
            // 天粒度日期在 UTC+8 下显示成次日 07:59，日期整体漂移一天
            let ts = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(23, 59, 59))
                .and_then(|t| chrono::Local.from_local_datetime(&t).earliest())
                .map(|t| t.timestamp())
                .unwrap_or(0);
            json!({
                "user_id": r.get("user_id"),
                "account_name": r.get("user_name"),
                "session_id": r.get("pk_id"),
                "ts": ts,
                "date": date,
                "model": r.get("model"),
                "mode": r.get("service_function"),
                "credits": r.get("credits"),
                "cost_money": 0,
                "input_tokens": r.get("pt"),
                "output_tokens": r.get("ct"),
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "preview": "",
            })
        })
        .collect();
    Ok(json!({
        "fetched_at": chrono::Utc::now().timestamp(),
        "total": total,
        "credits_total": credits_total,
        "page": p,
        "page_size": ps,
        "rows": rows,
        "models": models,
        "has_data": has_data,
    }))
}
