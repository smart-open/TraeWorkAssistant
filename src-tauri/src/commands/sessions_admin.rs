//! 各平台看板「会话明细」清理：按日期前删除或清空全部（只动本地明细缓存/流水，
//! 不影响官网数据与各平台积分/Token 日聚合口径——CodeArts 除外，其会话明细
//! 数据本身即官网每日用量落库表，清理会同步减少其官网源统计，前端已提示）。

use serde_json::Value;
use tauri::State;

use crate::state::AppState;

/// 「清空全部明细」逻辑删除水位线（按板块存 KV，Unix 秒）：
/// 清空后刷新/重拉会从官网重新写回旧会话，查询侧按该水位过滤掉清空前产生的明细，
/// 只保留清空之后仍有新活动的会话；清空前的数据仍写入缓存供统计口径使用。
fn cleared_cutoff_key(scope: &str) -> String {
    format!("sessions_detail_cleared_at_{scope}")
}

pub fn sessions_clear_cutoff(state: &AppState, scope: &str) -> i64 {
    let db = crate::store::db(&state.data_dir);
    let v: Value = db.kv_get(&cleared_cutoff_key(scope));
    v.as_i64().unwrap_or(0)
}

fn local_date_of(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// 清理 KV 会话缓存（Buddy / BuddyAI 同构：{accounts:{id:{name, rows:[{ts,...}]}}}）。
/// before_date=Some(d) 删除本地日期 < d 的行；None 清空全部行。返回删除行数。
fn clear_kv_session_cache(
    state: &AppState,
    key: &str,
    before_date: Option<&str>,
) -> Result<u64, String> {
    let db = crate::store::db(&state.data_dir);
    let mut cache: Value = db.kv_get(key);
    let Some(accounts) = cache.get_mut("accounts").and_then(Value::as_object_mut) else {
        return Ok(0);
    };
    let mut removed = 0u64;
    for bucket in accounts.values_mut() {
        if let Some(rows) = bucket.get_mut("rows").and_then(Value::as_array_mut) {
            let before = rows.len();
            rows.retain(|r| {
                let ts = r.get("ts").and_then(Value::as_i64).unwrap_or(0);
                let date = local_date_of(ts);
                match before_date {
                    Some(d) => date.as_str() >= d,
                    None => false,
                }
            });
            removed += (before - rows.len()) as u64;
        }
    }
    if removed > 0 {
        db.kv_set(key, &cache)?;
    }
    Ok(removed)
}

/// 清理指定平台会话明细：`before_date=None` 清空全部，`Some("YYYY-MM-DD")` 删除该日期前记录。
/// 返回删除的明细条数（Trae 统计会话/流水行数，Buddy/BuddyAI 为请求行数，
/// Qoder 为请求流水行数，CodeArts 为天×账号×模型行数）。
#[tauri::command(async)]
pub fn sessions_detail_clear(
    state: State<'_, AppState>,
    scope: String,
    before_date: Option<String>,
) -> Result<u64, String> {
    let before = before_date
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    if let Some(d) = before {
        chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
            .map_err(|_| format!("非法日期: {d}（需 YYYY-MM-DD）"))?;
    }
    let st = state.inner();
    let removed = match scope.as_str() {
        "trae" => crate::commands::usage_history::clear_trae_sessions_detail(st, before)?,
        "buddy" => clear_kv_session_cache(st, "workbuddy_usage_sessions_cache", before)?,
        "buddy-ai" => clear_kv_session_cache(st, "buddy_ai_usage_sessions_cache", before)?,
        "qoder" => {
            let db = crate::store::db(&st.data_dir);
            db.with_conn(|c| match before {
                Some(d) => c.execute("DELETE FROM qoder_sessions WHERE date < ?1", [d]),
                None => c.execute("DELETE FROM qoder_sessions", []),
            })
            .map(|n| n as u64)?
        }
        "codearts" => {
            let db = crate::store::db(&st.data_dir);
            db.with_conn(|c| match before {
                Some(d) => c.execute("DELETE FROM codearts_usage_daily WHERE dt < ?1", [d]),
                None => c.execute("DELETE FROM codearts_usage_daily", []),
            })
            .map(|n| n as u64)?
        }
        other => return Err(format!("暂不支持清理该板块的会话明细: {other}")),
    };
    // 清空全部：记录水位线，避免后续刷新/增量重拉把清空前旧会话又显示回来；
    // 清空后新产生的请求/会话（时间 >= 水位线）仍会正常展示
    if before.is_none() {
        let db = crate::store::db(&st.data_dir);
        if let Err(e) = db.kv_set(
            &cleared_cutoff_key(&scope),
            &chrono::Local::now().timestamp(),
        ) {
            crate::fs_utils::app_log(
                &st.data_dir,
                &format!("[sessions_admin] 清空明细水位线写入失败（{scope}）: {e}"),
            );
        }
    }
    Ok(removed)
}
