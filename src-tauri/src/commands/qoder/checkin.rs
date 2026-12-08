//! Qoder 签到域（F-80 M1，对照 commands/workbuddy/checkin.rs 模式）：
//! 签到（NDJSON 管线）/ 签到结果 / 启动自动补签。
//!
//! 每日定时统一由应用内 Rust 调度器（tasks/scheduler.rs，60s tick + 当日幂等 +
//! 启动补跑）驱动，全平台一致；前端已无 schtasks 注册 UI（单轨设计，时刻修改统一
//! 走 settings.qoder_checkin_hhmm）。注意：qoder_checkin_task_register/status/
//! unregister 三命令 2026-10-18 复核**仍保留实现并注册**（main.rs），mac 上由
//! schtasks_gate() 在 spawn 前拦截、Windows 侧仅作 CLI/兼容口——前端零调用；
//! 如确认无外部依赖可整体移除（决策项，勿在无依据时删改）。

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::fs_utils;
use crate::state::AppState;
use crate::tasks::qoder_checkin::{self, QoderCheckinOpts};

use super::common::load_settings;

#[derive(serde::Deserialize)]
pub struct QoderCheckinOptsDto {
    #[serde(default)]
    pub user_ids: Option<Vec<String>>,
    #[serde(default)]
    pub skip_checked_in: bool,
    #[serde(default)]
    pub lazy_hours: Option<i64>,
}

/// NDJSON 事件转发（与 wb 管线同款：emit 序列化 JSON 字符串，前端逐行 JSON.parse）
fn emit_qoder_event(app: &AppHandle, ev: &Value) {
    if let Ok(line) = serde_json::to_string(ev) {
        let _ = app.emit("qoder-checkin-progress", &line);
    }
}

/// 发起 Qoder 签到（轮次锁互斥 + 工作线程执行 + exit 收尾事件）
#[tauri::command(async)]
pub fn qoder_checkin_start(
    app: AppHandle,
    state: State<AppState>,
    opts: QoderCheckinOptsDto,
) -> Result<(), String> {
    let round = qoder_checkin::try_acquire_qoder_round()?;
    let o = QoderCheckinOpts {
        uids: opts.user_ids.unwrap_or_default(),
        skip_checked: opts.skip_checked_in,
        lazy_hours: opts.lazy_hours.unwrap_or(24),
    };
    let app2 = app.clone();
    let state2 = state.inner().clone();
    // I17（对齐 oauth）：命名线程便于诊断；spawn 失败时闭包（已 move 持有轮次锁
    // guard）随之 drop 自动释放，不会阻塞后续签到
    let spawned = std::thread::Builder::new()
        .name("qoder-checkin".into())
        .spawn(move || {
            let _guard = round;
            // panic 不外泄线程：捕获后记录，exit 终态照常下发（否则前端运行态永挂）
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // 网关运行态句柄（镜像 api_server.rs 先例）：CREDITS 奖励增量回写
                // qoder_pool，防签到充值后被零积分过滤排除到下次快照
                let rt = app2.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
                qoder_checkin::run_checkin_round(&state2, &o, Some(rt.inner()), &mut |ev| emit_qoder_event(&app2, ev));
            }));
            // P3 审查修复：panic 轮次的 exit 终态 ok=false——此前恒 true 会把「签到线程
            // 崩溃」上报为成功轮次（结果失真）；前端仅按 type=="exit" 复位运行态，
            // 不消费 ok 字段，语义收紧无破坏
            let ok = result.is_ok();
            if !ok {
                fs_utils::app_log(&state2.data_dir, "Qoder 签到轮次线程 panic（已捕获，exit 终态 ok=false 下发）");
            }
            // 终态事件（前端据 "type":"exit" 复位运行态）：emit 失败落日志（issue #44 约定对齐）。
            // 契约同 wb：NDJSON **字符串** payload（listen<string> 后 JSON.parse），传对象会
            // 破坏 parseLine 导致 exit 事件被静默丢弃
            let line = serde_json::json!({ "type": "exit", "ok": ok }).to_string();
            crate::events::emit_logged(
                &app2,
                "qoder-checkin-progress",
                serde_json::Value::String(line),
                Some(state2.data_dir.as_path()),
            );
        });
    if let Err(e) = spawned {
        return Err(format!("签到后台线程启动失败: {e}"));
    }
    Ok(())
}

#[derive(Serialize, Clone)]
pub struct QoderCheckinRecord {
    pub date: String,
    pub time: String,
    pub user_id: String,
    pub name: String,
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward: Option<f64>,
    /// 逐活动明细（F-80-余 v3 档期日历）：[{id, name, kind, reward?}]；
    /// 历史数据（升级前）无此字段 → None，前端按整体状态渲染
    #[serde(skip_serializing_if = "Option::is_none")]
    pub campaigns: Option<Value>,
    /// 失败归因（issue #190）：blocked_need_trust=风控信任未建立（自动重试无效，
    /// 需用户建信任后手动重试）；permanent_auth=凭证终态。历史数据无此字段 → None，
    /// 前端「待建信任」徽标按该字段判定（不耦合 message 文案）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail_kind: Option<String>,
}

/// 签到日志（90 天存储，UI 默认展示 30 天）
#[tauri::command]
pub fn qoder_checkin_results(
    state: State<AppState>,
    days: Option<i64>,
) -> Result<Vec<QoderCheckinRecord>, String> {
    let days = days.unwrap_or(30).clamp(1, 90);
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string();
    let raw: Value = crate::store::docs::qoder_checkin_results_load(&crate::store::db(&state.data_dir));
    let mut out = Vec::new();
    if let Some(arr) = raw.get("results").and_then(|v| v.as_array()) {
        for r in arr {
            let date = r.get("date").and_then(|v| v.as_str()).unwrap_or("");
            if date < cutoff.as_str() {
                continue;
            }
            out.push(QoderCheckinRecord {
                date: date.into(),
                time: r.get("time").and_then(|v| v.as_str()).unwrap_or("").into(),
                user_id: r.get("user_id").and_then(|v| v.as_str()).unwrap_or("").into(),
                name: r.get("name").and_then(|v| v.as_str()).unwrap_or("").into(),
                status: r.get("status").and_then(|v| v.as_str()).unwrap_or("").into(),
                message: r.get("message").and_then(|v| v.as_str()).unwrap_or("").into(),
                reward: r.get("reward").and_then(|v| v.as_f64()),
                campaigns: r.get("campaigns").filter(|v| v.is_array()).cloned(),
                fail_kind: r.get("fail_kind").and_then(|v| v.as_str()).map(String::from),
            });
        }
    }
    out.reverse(); // 新→旧
    Ok(out)
}

// ── 每日签到定时任务（schtasks 双轨；对照 wb_checkin_task_register）─────────
// 【跨平台审查 2026-10-03】macOS 适配预留：本节为 Windows 专属调度兜底
// （schtasks /Create /Query /Delete）。macOS 等价物 = launchd
// LaunchAgent（~/Library/LaunchAgents/<label>.plist + launchctl load/unload），
// 建议按「注册/查询/卸载」三命令同签名收敛：commands 层按 cfg 分平台调度到
// schtasks 或 launchd 实现，任务名前缀常量跨平台共用（LaunchAgent label 用同值）；
// build_qoder_task_tr 直调主 exe 为 Windows 特有，macOS plist 里直接
// ProgramArguments 数组调用主 exe + --task-run 参数即可（数据目录固定
// %APPDATA%\AIWorkAssistant，无需环境变量注入）。应用内 in-app 调度器
// （tasks/scheduler.rs）本身跨平台，关掉 schtasks 双轨不丢签到能力。
// 检索标记：`macOS 适配预留`

pub(crate) const QODER_CHECKIN_TASK_PREFIX: &str = "AIWorkAssistant_QoderCheckin";

/// 构造 Qoder 计划任务 /TR：主 exe 直调 CLI 任务模式（--task-run，见 tasks::run_cli_task）。
/// issue #112：release 主 exe 为 GUI 子系统，直调不分配控制台 → 触发不弹黑框；
/// 旧 `cmd /c set AIWORKDATA_DIR=…` 包裹已删（该变量全仓只写不读，且 cmd.exe
/// 正是黑框根源）。与 misc::build_task_tr 同款形态。
fn build_qoder_task_tr(task: &str) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取主程序路径失败: {e}"))?;
    Ok(format!("\"{}\" --task-run {task}", exe.to_string_lossy()))
}

fn run_schtasks(args: &[&str]) -> Result<(bool, String, String), String> {
    crate::commands::misc::run_schtasks(args)
}

fn qoder_checkin_task_names() -> Vec<String> {
    let prefix = format!("{QODER_CHECKIN_TASK_PREFIX}_");
    crate::commands::misc::list_task_names()
        .into_iter()
        .filter(|n| n.starts_with(&prefix))
        .collect()
}

/// 删除单个计划任务：run_schtasks 三态归一为 Result（Ok(true)=成功；
/// Ok(false) 取 stderr，Err 透传）——替代原 `let _ = run_schtasks(...)` 静默吞错
fn delete_task_checked(name: &str) -> Result<(), String> {
    match run_schtasks(&["/Delete", "/TN", name, "/F"]) {
        Ok((true, _, _)) => Ok(()),
        Ok((false, _, stderr)) => {
            let msg = stderr.trim().to_string();
            Err(if msg.is_empty() { "schtasks 返回失败".into() } else { msg })
        }
        Err(e) => Err(e),
    }
}

#[tauri::command(async)]
pub fn qoder_checkin_task_register(state: State<AppState>, times: Vec<String>) -> Result<(), String> {
    crate::commands::misc::schtasks_gate()?;
    if times.is_empty() {
        return Err("至少需要一个触发时间（如 10:15）".into());
    }
    for t in &times {
        crate::commands::misc::validate_hhmm(t)?;
    }
    let tr = build_qoder_task_tr("qoder-checkin")?;
    // 先建后删：/Create /F 直接覆盖同名旧任务，全部创建成功后再清理不在新集合内的
    // 旧任务——原实现先删后建，创建中途失败会导致旧调度已被删除（定时签到整体丢失）
    let mut new_names: Vec<String> = Vec::with_capacity(times.len());
    for t in &times {
        let hhmm = t.replace(':', "");
        let name = format!("{QODER_CHECKIN_TASK_PREFIX}_{hhmm}");
        let (ok, _, stderr) =
            run_schtasks(&["/Create", "/TN", &name, "/TR", &tr, "/SC", "DAILY", "/ST", t, "/F"])?;
        if !ok {
            // 先建后删流：此处失败时旧任务尚未清理，仍按原时间正常触发
            return Err(format!(
                "注册任务 {t} 失败: {}（原任务未被改动，仍按原时间正常触发；可重试本操作）",
                stderr.trim()
            ));
        }
        crate::commands::misc::enable_task_wakeup_settings(&name);
        new_names.push(name);
    }
    for name in qoder_checkin_task_names() {
        if !new_names.contains(&name) {
            if let Err(e) = delete_task_checked(&name) {
                fs_utils::app_log(&state.data_dir, &format!("清理旧签到任务 {name} 失败: {e}"));
                return Err(format!(
                    "新任务已注册成功，但清理旧任务 {name} 失败（残留任务会重复触发签到）: {e}"
                ));
            }
        }
    }
    fs_utils::app_log(
        &state.data_dir,
        &format!("Qoder 每日签到定时任务已注册: {}", times.join(" / ")),
    );
    Ok(())
}

#[tauri::command(async)]
pub fn qoder_checkin_task_status() -> Result<Vec<String>, String> {
    crate::commands::misc::schtasks_gate()?;
    let prefix = format!("{QODER_CHECKIN_TASK_PREFIX}_");
    // I15：register 侧存的是 replace(':',"") 后的 4 位数字任务名（如 1015），
    // 需还原为 HH:MM；通用 '_'→':' 替换对其恒 no-op，前端会显示成 1015
    Ok(qoder_checkin_task_names()
        .iter()
        .map(|name| match name.strip_prefix(&prefix) {
            Some(d) if d.len() == 4 && d.chars().all(|c| c.is_ascii_digit()) => {
                format!("{}:{}", &d[..2], &d[2..])
            }
            _ => name.trim_start_matches(&prefix).to_string(),
        })
        .collect())
}

#[tauri::command(async)]
pub fn qoder_checkin_task_unregister(state: State<AppState>) -> Result<(), String> {
    crate::commands::misc::schtasks_gate()?;
    // 删除失败如实反馈（残留任务会继续触发签到），全部成功才记「已注销」；
    // 原实现 `let _ =` 静默吞错，用户以为已注销实际任务仍在跑
    let mut failed: Vec<String> = Vec::new();
    for name in qoder_checkin_task_names() {
        if let Err(e) = delete_task_checked(&name) {
            fs_utils::app_log(&state.data_dir, &format!("注销签到任务 {name} 失败: {e}"));
            failed.push(format!("{name}: {e}"));
        }
    }
    if !failed.is_empty() {
        return Err(format!("部分签到任务注销失败: {}", failed.join("；")));
    }
    fs_utils::app_log(&state.data_dir, "Qoder 每日签到定时任务已注销");
    Ok(())
}

// ── 启动自动补签（F-55 模式；main.rs setup 调用）───────────────────────────

/// 启动自动补签核心：延迟 60s + 轮次锁互斥；未签自动补签，静默执行零打扰。
pub fn startup_auto_checkin(app: &AppHandle, state: &AppState) {
    let s = load_settings(state);
    if !s.auto_checkin {
        return;
    }
    let app2 = app.clone();
    let state2 = state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(60));
        let Ok(_round) = qoder_checkin::try_acquire_qoder_round() else {
            fs_utils::app_log(&state2.data_dir, "Qoder 启动补签跳过：已有签到任务在执行中");
            return;
        };
        // 需求 2（启动补签按今日状态过滤，tasks/random_checkin.rs）：今日已签
        // 与风控类失败（fail_kind=blocked_need_trust 等）账号跳过不发网络请求
        let all_uids: Vec<String> = crate::store::docs::qoder_pool_load(&crate::store::db(&state2.data_dir))
            .get("accounts")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| x.get("id").and_then(serde_json::Value::as_str).unwrap_or("").to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let plan = crate::tasks::random_checkin::filter_due(
            &state2,
            crate::tasks::random_checkin::PLAT_QODER,
            &all_uids,
            false,
        );
        let mut opts = QoderCheckinOpts::daily();
        if plan.due.is_empty() && !all_uids.is_empty() {
            fs_utils::app_log(
                &state2.data_dir,
                &format!(
                    "Qoder 启动补签：今日无待补账号（已签/终态 {}，风控忽略 {}），跳过",
                    plan.settled, plan.risk_skipped
                ),
            );
            return;
        }
        // all_uids 空（空池/读取失败）不过滤全量 fail-open（同 wb 启动补签口径）
        if !all_uids.is_empty() {
            opts.uids = plan.due;
        }
        fs_utils::app_log(&state2.data_dir, "Qoder 启动补签：开始核验签到状态");
        // 网关运行态句柄（镜像 api_server.rs 先例）：CREDITS 奖励增量回写 qoder_pool
        let rt = app2.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
        let done = qoder_checkin::run_checkin_round(&state2, &opts, Some(rt.inner()), &mut |_| {});
        // skipped_busy：轮次锁已获取但跨进程锁被占（如 schtasks 同刻触发），幂等跳过；
        // failed=0 本就不会触发失败推送，此处仅修正日志可读性（不再误记「成功 0 失败 0」）
        let msg = if done["skipped_busy"].as_bool().unwrap_or(false) {
            "Qoder 启动补签跳过：另一进程正在执行签到（跨进程锁占用）".to_string()
        } else {
            format!(
                "Qoder 启动补签完成: 成功 {}，已签 {}，失败 {}，跳过 {}",
                done["ok"].as_i64().unwrap_or(0),
                done["already"].as_i64().unwrap_or(0),
                done["failed"].as_i64().unwrap_or(0),
                done["skipped_ineligible"].as_i64().unwrap_or(0)
                    + done["skipped_empty_campaigns"].as_i64().unwrap_or(0),
            )
        };
        fs_utils::app_log(&state2.data_dir, &msg);
        let failed = done["failed"].as_i64().unwrap_or(0);
        // 无签到任务（empty_campaigns）与未满足资格（issue #223）均归类 skip、
        // 不计入 failed（2026-11-21 口径升级）：静默补签直接跳过，不推送打扰。
        // failed_blocked（issue #190 风控信任未建立）仍计入推送——它是用户可操作失败
        // （切换账号 + 客户端建信任后可恢复），不推送会静默滞留（审查 Q2 修复）
        let failed_blocked = done["failed_blocked"].as_i64().unwrap_or(0);
        let failed_actionable = failed;
        if failed_actionable > 0 {
            let mut text = format!("启动补签有 {failed_actionable} 个账号失败，请在 Qoder 签到页查看");
            if failed_blocked > 0 {
                text.push_str(&format!(
                    "（其中 {failed_blocked} 项被风控拦截：请在工具内切换到该账号后打开 Qoder 客户端使用一次建立信任，再手动重试）"
                ));
            }
            crate::commands::workbuddy::push_notify(
                Some(&app2),
                &state2.data_dir,
                "Qoder 签到提醒",
                &text,
                crate::notify::NotifyEvent::TaskFail,
            );
        }
    });
}
