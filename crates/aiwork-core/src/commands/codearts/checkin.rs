//! CodeArts 签到命令域（自 main 平移）：NDJSON 进度 / 结果查询。
//! 桌面专属（schtasks 定时任务注册/startup_auto_checkin）不移植——
//! 服务端统一走应用内 scheduler（codearts-checkin 任务），调度入口直接调
//! tasks::codearts_checkin::run_checkin_round。
//!
//! 事件名 `codearts-checkin-progress`，payload 为序列化后的 JSON **字符串**
//!（前端逐行 JSON.parse），与 Qoder 同款。

use serde_json::json;

use crate::state::AppState;
use crate::tasks::codearts_checkin::{self, CodeartsCheckinOpts};

/// 统一事件发射（payload 必须是 JSON 字符串，否则前端 parseLine 丢弃）。
/// docker 侧经 state.emit_event 广播到 SSE hub（无订阅者时静默丢弃，事件不参与
/// 业务正确性）；emit 不返回错误，无法像桌面 emit_logged 那样判败落日志，
/// 广播失败由 server 桥内部兜底。
fn emit_event(state: &AppState, ev: &serde_json::Value) {
    let line = serde_json::to_string(ev).unwrap_or_default();
    state.emit_event("codearts-checkin-progress", json!(line));
}

pub fn codearts_checkin_start(
    state: &AppState,
    user_ids: Option<Vec<String>>,
    skip_checked_in: Option<bool>,
) -> Result<(), String> {
    let st = state.clone();
    let opts = CodeartsCheckinOpts {
        user_ids,
        skip_checked: skip_checked_in.unwrap_or(true),
    };
    // I17（对齐 qoder/oauth）：命名线程；spawn 失败直接返回错误
    let spawned = std::thread::Builder::new()
        .name("codearts-checkin".into())
        .spawn(move || {
            let mut sink = |ev: &serde_json::Value| emit_event(&st, ev);
            let done = codearts_checkin::run_checkin_round(&st, &opts, &mut sink);
            // exit 终态（前端据此收尾）
            let ok = done.get("ok").and_then(serde_json::Value::as_i64).unwrap_or(0);
            emit_event(&st, &json!({"type":"exit","ok":ok,"done":done}));
        });
    spawned.map_err(|e| format!("签到后台线程启动失败: {e}"))?;
    Ok(())
}

/// 签到结果（近 N 天，默认 30）。
pub fn codearts_checkin_results(state: &AppState, days: Option<i64>) -> Vec<serde_json::Value> {
    let days = days.unwrap_or(30).clamp(1, 365);
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string();
    let mut rows: Vec<serde_json::Value> = crate::store::docs::codearts_checkin_results_load(
        &crate::store::db(&state.data_dir),
    )
    .into_iter()
    .filter(|r| r.get("date").and_then(serde_json::Value::as_str).unwrap_or("") >= cutoff.as_str())
    .collect();
    // 新→旧
    rows.sort_by(|a, b| {
        let ka = format!(
            "{}|{}",
            a.get("date").and_then(serde_json::Value::as_str).unwrap_or(""),
            a.get("time").and_then(serde_json::Value::as_str).unwrap_or("")
        );
        let kb = format!(
            "{}|{}",
            b.get("date").and_then(serde_json::Value::as_str).unwrap_or(""),
            b.get("time").and_then(serde_json::Value::as_str).unwrap_or("")
        );
        kb.cmp(&ka)
    });
    rows
}
