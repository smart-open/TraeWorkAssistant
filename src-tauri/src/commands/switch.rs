//! 登录态切换/保存/设备重置命令（switcher 模块的 Tauri 命令封装）。
//! 原实现经 powershell 子进程管道消费 NDJSON；Rust 化后收敛为
//! `switcher::run_action` 进程内直调 + `TauriSink` 一步到位 emit 事件，
//! 终态 `*-done {success, raw}` 由命令层依据返回值发射（前端契约不变）。

use tauri::{AppHandle, State};

use crate::fs_utils;
use crate::state::AppState;
use crate::switcher::{Action, RunArgs, TauriSink, TargetApp};

use super::workbuddy::BuddyApp;

/// emit 失败兜底（issue #44）：委托 events::emit_logged（失败落日志，不再静默吞掉——
/// 前端收不到 *-done 终态事件时 switchingTo 永久非空，用户感知为「一直显示切换中」）。
fn emit_or_log(app: &AppHandle, event: &str, payload: serde_json::Value, data_dir: &std::path::Path) {
    crate::events::emit_logged(app, event, payload, Some(data_dir));
}

/// switch-progress 事件单行 NDJSON（与 switcher::step_line 字段序/语义一致）
fn emit_switch_step(app: &AppHandle, data_dir: &std::path::Path, stage: &str, status: &str, message: &str) {
    let line = serde_json::json!({
        "stage": stage,
        "status": status,
        "message": message,
        "time": fs_utils::now_ts(),
    })
    .to_string();
    emit_or_log(app, "switch-progress", serde_json::Value::String(line), data_dir);
}

/// 后台线程统一终态出口（issue #44）：run_action panic（如文件操作/数据库异常
/// unwrap）时后台线程直接死亡、*-done 事件永不发射——switchingTo 永久非空，
/// 前端「一直显示切换中」。catch_unwind 捕获后仍发射失败终态；emit 失败落日志。
/// `extra_fields`：附加字段（如 profile-done 的 action），为对象时逐字段并入 payload。
pub(crate) fn finish_action_thread(
    app: &AppHandle,
    event_done: &'static str,
    data_dir: &std::path::Path,
    result: std::thread::Result<Result<String, String>>,
    extra_fields: serde_json::Value,
) {
    let (success, raw) = match result {
        Ok(Ok(line)) => (true, line),
        Ok(Err(line)) => (false, line),
        Err(_) => (
            false,
            "[fatal] 切换流程内部异常终止（后台线程 panic），请重试；若持续复现请携带 logs/switcher.log 反馈".to_string(),
        ),
    };
    let mut payload = serde_json::json!({ "success": success, "raw": raw });
    if let (Some(obj), Some(extra)) = (payload.as_object_mut(), extra_fields.as_object()) {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    emit_or_log(app, event_done, payload, data_dir);
}

/// F-74：判定 Buddy（WorkBuddy/CodeBuddy）当前的登录账号 id（会话迁移的源账号）。
/// WorkBuddy 由共享 auth 文件驱动 → auth 信号优先；CodeBuddy 由自身 vscdb 驱动
/// （auth 文件可能被 WorkBuddy 覆盖）→ 桥标记优先（F2-2 标记语义）。
fn buddy_current_account_id(state: &AppState, app: BuddyApp) -> Option<String> {
    let by_auth = crate::commands::workbuddy::pool_account_id_by_auth_uid(state);
    let by_marker = crate::commands::workbuddy::current_account_marker(state, app.label());
    match app {
        BuddyApp::WorkBuddy => by_auth.or(by_marker),
        BuddyApp::CodeBuddy => by_marker.or(by_auth),
    }
}

/// F-74：目标账号快照槽存在性（与 switch_flow 预检同条件：主槽或 .bak 回退槽）。
/// 迁移前置作业会先关闭客户端（backup_chats 内 graceful_kill_app），而桥的
/// 「目标账号无快照」预检失败路径在 stop_app 之前返回、无 start_app——目标无
/// 快照时必须跳过迁移，否则客户端被杀后不再重启。
fn buddy_target_slot_exists(data_dir: &std::path::Path, app: BuddyApp, uid: &str) -> bool {
    let target = match app {
        BuddyApp::CodeBuddy => TargetApp::CodeBuddy,
        BuddyApp::WorkBuddy => TargetApp::WorkBuddy,
    };
    let profiles_dir = crate::switcher::profile::profile_for(target, data_dir).profiles_dir;
    profiles_dir.join(uid).exists() || profiles_dir.join(format!("{uid}.bak")).exists()
}

/// 构造切/存/恢复类命令的通用入参
#[allow(clippy::too_many_arguments)]
fn build_args(
    action: Action,
    target_app: Option<&str>,
    user_id: Option<String>,
    proxy_port: Option<u16>,
    include_indexeddb: bool,
    expected_current_uid: String,
    machine_id_override: Option<String>,
    device_id_override: Option<String>,
    data_dir: std::path::PathBuf,
) -> Result<RunArgs, String> {
    Ok(RunArgs {
        action,
        target_app: TargetApp::parse(target_app.unwrap_or("Trae"))?,
        user_id,
        proxy_port: proxy_port.filter(|p| *p > 0),
        include_indexeddb,
        expected_current_uid,
        machine_id_override,
        device_id_override,
        data_dir,
    })
}

/// 后台执行 run_action 并发射终态事件；成功后可选回调（dc id 回填等，携带 data_dir）。
/// `pre`：run_action 之前执行的前置作业（F-74 会话迁移；其进度自行 emit，不走 sink）
/// `post_check`：run_action 成功后、发终态事件前的登录身份复核（返回警告文案；None=通过）。
/// 用于 Qoder/QoderWork 这类切换管线本身没有内建 verify 的应用——文案必须含
/// 「未确认登录身份」字样，前端据此把 toast 降级为 warn（对齐 Trae/attrfile 口径）。
fn run_in_background(
    app: AppHandle,
    event_progress: &'static str,
    event_done: &'static str,
    args: RunArgs,
    pre: Option<Box<dyn FnOnce(&AppHandle) + Send>>,
    post_check: Option<Box<dyn FnOnce(&AppHandle, &std::path::Path) -> Option<String> + Send>>,
    on_success: Option<Box<dyn FnOnce(&AppHandle, &std::path::Path) + Send>>,
) {
    std::thread::spawn(move || {
        let data_dir = args.data_dir.clone();
        // issue #44：catch_unwind 包裹全部前置作业与主流程——任何 panic 都保证
        // *-done 终态事件仍被发射，前端不会永久停留在「切换中」
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(pre) = pre {
                pre(&app);
            }
            let sink = TauriSink::new(&app, event_progress, &data_dir);
            crate::switcher::run_action(args, &sink)
        }));
        // Qoder 系补登录身份确认（失败仅改 done 文案，不改变切换成功语义）
        let result = match result {
            Ok(Ok(msg)) => match post_check {
                Some(check) => {
                    // 审查修复（P2）：post_check panic 时先向前端发一条进度文案，再降级为
                    // None（跳过复核）——避免 panic 被静默吞掉、用户不知道复核为何被跳过
                    let warn = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        check(&app, &data_dir)
                    })) {
                        Ok(warn) => warn,
                        Err(_) => {
                            let line = "[post-check] 登录身份确认回调异常终止（panic），跳过登录身份确认".to_string();
                            emit_or_log(&app, event_progress, serde_json::Value::String(line), &data_dir);
                            None
                        }
                    };
                    match warn {
                        Some(w) => Ok(Ok(format!("{msg}（警告：{w}）"))),
                        None => Ok(Ok(msg)),
                    }
                }
                None => Ok(Ok(msg)),
            },
            other => other,
        };
        let ok = matches!(&result, Ok(Ok(_)));
        finish_action_thread(&app, event_done, &data_dir, result, serde_json::Value::Null);
        if ok {
            if let Some(cb) = on_success {
                // 回调自身 panic 不影响已发出的终态事件，仅记录
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cb(&app, &data_dir);
                }));
            }
        }
    });
}

// async：内含会话/JWT 预检子进程（网络 I/O）与守卫 uid 检测子进程，同步命令会冻结 UI
//（项目约定：阻塞型命令一律 #[tauri::command(async)]）
#[tauri::command(async)]
pub fn switch_account(
    app: AppHandle,
    state: State<AppState>,
    user_id: String,
    target_app: Option<String>,
    proxy_port: Option<u16>,
    // 续期 JWT 流程专用：目标账号 JWT 本就可能已吊销（续期正是为了重抓），
    // 跳过 TRAE 切换前 JWT 预检，否则预检 401 会把续期链路拦死
    skip_jwt_probe: Option<bool>,
) -> Result<(), String> {
    // 审查修复（入参校验/路径遍历）：user_id 会拼进豆包探测槽路径（probe_slot_session_alive）
    // 与快照槽路径，与其余 uid 入口（profile.rs/doubao.rs 等）统一过白名单
    fs_utils::ensure_uid_safe(user_id.trim())?;
    fs_utils::app_log(&state.data_dir, &format!("开始切换账号: user_id={user_id}"));

    // C4：豆包快照可选纳入 IndexedDB（设置开关控制，其他应用不受影响）
    let is_doubao = target_app.as_deref() == Some("Doubao");
    // JWT 预检仅 TRAE（含默认）：WorkBuddy/CodeBuddy 会话模型不同，
    // 且其 uid 与 TRAE 账号池撞库时会被误探活错误拦截——非 trae 一律放行（CodeBuddy 同 WorkBuddy）
    let is_trae = matches!(target_app.as_deref(), None | Some("Trae"));
    // F-80 §5.10.2：Qoder 切号需携带账号绑定 machine_id 做本地存储指纹覆写
    let is_qoder = target_app.as_deref() == Some("Qoder");
    let is_qoder_work = target_app.as_deref() == Some("QoderWork");
    let include_idb = is_doubao && state.settings().doubao_snapshot_include_idb;
    // 切换前服务端会话预检（仅豆包）：目标槽位快照里的会话若已被服务端吊销——常见于
    // 在豆包客户端内退出登录/重登该账号（passport logout 吊销旧会话，快照文件却完好）——
    // 恢复后客户端一联网即被 SESSION_EXPIRED 强制登出，表现为「切换成功但豆包未登录」。
    // 实测不对称现象根因：2026-09-09 A 槽探测 code=710012001（expired）、B 槽 code=0（ok）。
    // 提前拦截给出补救指引，避免白切一场；探测不可用 fail-open 不阻断（见函数内实现）。
    if is_doubao {
        crate::commands::doubao::probe_slot_session_alive(&state.data_dir, &user_id)?;
    } else if is_trae && !skip_jwt_probe.unwrap_or(false) {
        // TRAE：切换前 JWT 服务端预检（issue #9）——目标账号 JWT 被服务端
        // 吊销时本地快照仍完好，切换恢复后 IDE 一联网即被登出，用户感知为「切换了但没反应」。
        // 预检 Err 仅在「判死」时产生（网络故障已在函数内 fail-open 为 Ok）。
        // 此前判死会硬拒绝切换——但签到 401 SessionDead 的账号预检必判死，而「切回该账号
        // 重新登录」正是唯一恢复手段，硬拒绝形成死结（用户反馈：签到失败的账号点切换无反应）。
        // 现改为：放行切换，把失效警示 + 恢复指引写入切换进度流（fail-open，不阻断）。
        if let Err(dead_msg) = crate::commands::accounts::probe_trae_jwt_alive(&state, &user_id) {
            fs_utils::app_log(&state.data_dir, &format!("切换前 JWT 预检判死（已放行）: {dead_msg}"));
            let warn_line = serde_json::json!({
                "stage": "probe",
                "status": "warn",
                "message": dead_msg,
            })
            .to_string();
            emit_or_log(&app, "switch-progress", serde_json::Value::String(warn_line), &state.data_dir);
        }
    }

    // 防误覆盖守卫：把关闭客户端前检测到的当前登录 uid 传入 switcher，仅在它与
    // current_account.txt 一致时才把"当前态"回写进该账号槽。豆包走严格版（还要求
    // Live Cookies 里验证到登录会话——uid 检测可能被快照 localStorage 残留骗过，
    // Cookie 存在性无法伪造）；icube 布局（Trae）走本机使用证据推导（见下）
    let is_buddy = matches!(target_app.as_deref(), Some("WorkBuddy") | Some("CodeBuddy"));
    // buddy-ai 国际版（2026-10-16）：WorkBuddyAI 独立客户端档案；CodeBuddyAI 在
    // TargetApp::parse 归一为 CodeBuddy 档案（同客户端同目录），池归属由本层区分
    let is_buddy_ai = matches!(target_app.as_deref(), Some("WorkBuddyAI") | Some("CodeBuddyAI"));
    let buddy_app = match target_app.as_deref() {
        Some("CodeBuddy") => BuddyApp::CodeBuddy,
        _ => BuddyApp::WorkBuddy,
    };
    let expected_uid = if is_doubao {
        crate::commands::doubao::detect_guard_uid_strict(&state)
    } else if is_trae {
        // icube 布局（Trae）切换守卫（issue #55 审查修复）：live_cloud_uid
        // 日志探测优先（当前会话 dynamicConfig.log uid 是「现在登录的是谁」的直接
        // 证据），hybrid 仅在日志不可用时回退——回写来源槽的判定不再被桥标记/冻结
        // 证据带偏。推导失败（None）→ 维持空串 fail-open 不阻断切换
        let kind = target_app.as_deref().unwrap_or("Trae");
        crate::commands::trae_apps::live_cloud_uid(kind, &state.data_dir).unwrap_or_default()
    } else if is_buddy_ai {
        // buddy-ai 国际版切换守卫：登录信号按端——WorkBuddy AI = 国际 auth 文件
        // （workbuddy-desktop-ai.info）uid → buddy-ai 池反查；CodeBuddy AI = 国际
        // 客户端 live storage.json genie.uid（%APPDATA%\CodeBuddy）→ buddy-ai 池反查。
        // 桥标记（profiles_workbuddy_ai / profiles_codebuddy_ai current_account.txt）
        // 兜底。取不到 → 空串 fail-open
        let by_live = match target_app.as_deref() {
            Some("CodeBuddyAI") => super::workbuddy::codebuddy_ai_live_uid(),
            _ => crate::switcher::authfile::auth_file_uid(
                &crate::switcher::authfile::wb_ai_auth_file(),
            ),
        }
        // 池外账号保留原始 uid（不落回桥标记）：回写守卫会因槽位不存在而跳过，
        // 避免把「手动登录的池外账号」现场写进旧标记账号的快照
        .map(|uid| super::workbuddy::buddy_ai_pool_account_id_by_uid(&state, &uid).unwrap_or(uid));
        by_live
            .or_else(|| {
                super::workbuddy::current_account_marker(
                    &state,
                    target_app.as_deref().unwrap_or("WorkBuddyAI"),
                )
            })
            .unwrap_or_default()
    } else if is_buddy {
        // F1-3/F2-5 authfile 布局切换守卫：按端取「当前登录账号 id」——
        // WorkBuddy 由共享 auth 文件驱动 → auth 文件 uid 在池反查优先，桥标记兜底；
        // CodeBuddy 登录真源信号 = live storage.json genie.userId（共享 auth 文件属
        // WorkBuddy，会被其覆盖，不能作为 CodeBuddy 登录证据；桥标记只反映上次切换
        // 目标，客户端手动重登后失真）→ genie 实测优先，桥标记兜底。
        // 取不到 → 空串 fail-open 不阻断。池外 uid 保留原值（不落回标记）——
        // 回写守卫按槽位存在性会安全跳过，防止污染旧标记账号槽位。
        match buddy_app {
            BuddyApp::CodeBuddy => crate::commands::workbuddy::codebuddy_live_uid()
                .map(|uid| {
                    crate::commands::workbuddy::pool_account_id_by_uid(&state, &uid)
                        .unwrap_or(uid)
                })
                .or_else(|| {
                    crate::commands::workbuddy::current_account_marker(&state, "CodeBuddy")
                })
                .unwrap_or_default(),
            BuddyApp::WorkBuddy => {
                crate::switcher::authfile::auth_file_uid(
                    &crate::switcher::authfile::wb_auth_file(),
                )
                .map(|uid| {
                    crate::commands::workbuddy::pool_account_id_by_uid(&state, &uid)
                        .unwrap_or(uid)
                })
                .or_else(|| {
                    crate::commands::workbuddy::current_account_marker(&state, "WorkBuddy")
                })
                .unwrap_or_default()
            }
        }
    } else if is_qoder {
        // F-80 §5.10 切换守卫：Qoder（icube 布局）当前登录真源 = IDE state.vscdb
        // secret://userInfo（DPAPI 解密，与 ide_store 扫描同链路，仅 Windows）→
        // uid 在池反查账号 id。uid 在池外时原样返回（守卫消息如实提示「与标记
        // 账号不一致」，且 uid 与 qd- 池 id 无碰撞）；未登录/解密失败 → 空串
        // fail-open（仅跳过回写，不阻断切换）。此前 Qoder 落入空串兜底：守卫
        // 每次误报「未识别登录会话」且来源账号槽永不回写（合并审查修复）。
        // 2026-10-02 审查：逻辑收编为 commands::qoder::live_account_id，与
        // profile_backup 保存守卫预探测共用同一实现
        crate::commands::qoder::live_account_id(&state).unwrap_or_default()
    } else if is_qoder_work {
        // 2026-10-02 审查补齐：Qoder Work 切换守卫数据源 = 客户端 Cookies qoderuid
        // cookie 解密（uuid 与池 uid 同源）→ 池反查账号 id；Cookie 缺失/解密失败 →
        // 空串 fail-open（仅跳过回写，不阻断切换）。非空时 switch_flow 守卫可正常
        // 把当前登录态回写到来源账号槽（此前 Work 恒空串，来源槽永不回写）
        crate::commands::qoder::live_work_account_id(&state).unwrap_or_default()
    } else {
        String::new()
    };

    // F-74：Buddy 切换前自动迁移会话（设置项 buddy_switch_migrate_chats，默认关）。
    // 迁移必须在桥的 Stop→Restore→Start 窗口之前完成全部 db/文件动作：先备份当前账号
    // 三件套，再以新 id 复制到目标账号名下（复制后 live 同时含 A 原件 + B 副本，桥重启
    // 客户端后目标账号登录即可见，源副本残留由下游清理）。
    // （is_buddy / buddy_app 已在防误覆盖守卫处定义，此处直接复用）
    let migrate_job: Option<Box<dyn FnOnce(&AppHandle) + Send>> = if is_buddy
        && state.settings().buddy_switch_migrate_chats
        && buddy_target_slot_exists(&state.data_dir, buddy_app, user_id.trim())
    {
        match buddy_current_account_id(&state, buddy_app) {
            Some(src) if src != user_id && !src.is_empty() => {
                let data_dir = state.data_dir.clone();
                let uid = user_id.clone();
                let label = buddy_app.label();
                fs_utils::app_log(
                    &data_dir,
                    &format!("切换前会话迁移: {label} {src} → {uid}（自动备份 + 复制）"),
                );
                Some(Box::new(move |app: &AppHandle| {
                    // 审查修复（P5）：src 取自本地登录态文件（auth 文件/genie.userId/池反查），
                    // 拼接备份/复制路径前过 uid 白名单，与目标 uid 入口同标准；
                    // 非法则跳过迁移（与备份失败语义一致，不影响切换）
                    if let Err(e) = fs_utils::ensure_uid_safe(src.trim()) {
                        emit_switch_step(
                            app,
                            &data_dir,
                            "migrate",
                            "warn",
                            &format!("源账号 id 非法（已跳过会话迁移）: {e}"),
                        );
                        return;
                    }
                    emit_switch_step(
                        app,
                        &data_dir,
                        "migrate",
                        "running",
                        &format!("正在迁移 {label} 会话到目标账号（自动备份 + 新 id 复制）"),
                    );
                    match crate::commands::workbuddy::backup_chats(&data_dir, buddy_app, &src).map(|(n, _)| n) {
                        Ok(n) => emit_switch_step(app, &data_dir, "migrate", "ok", &format!("当前账号会话已备份（{n} 个文件）")),
                        Err(e) => {
                            emit_switch_step(
                                app,
                                &data_dir,
                                "migrate",
                                "warn",
                                &format!("会话备份失败（已跳过迁移，切换继续）: {e}"),
                            );
                            return;
                        }
                    }
                    match crate::commands::workbuddy::copy_chats(&data_dir, buddy_app, &src, &uid) {
                        Ok(v) => emit_switch_step(
                            app,
                            &data_dir,
                            "migrate",
                            "ok",
                            &format!(
                                "会话已迁移到目标账号（会话 {}、sessions 克隆 {}、云端映射 {}）",
                                v.get("copied").and_then(|x| x.as_i64()).unwrap_or(0),
                                v.get("sessions_cloned").and_then(|x| x.as_i64()).unwrap_or(0),
                                v.get("mappings_registered").and_then(|x| x.as_i64()).unwrap_or(0),
                            ),
                        ),
                        Err(e) => emit_switch_step(
                            app,
                            &data_dir,
                            "migrate",
                            "warn",
                            &format!("会话迁移失败（不影响登录态切换，可稍后手动「复制会话」）: {e}"),
                        ),
                    }
                }))
            }
            _ => None,
        }
    } else {
        None
    };

    // F-80 §5.10.2：Qoder 切号取账号绑定 machine_id（池内 device_profile；无档案 → None 跳过覆写）。
    // issue #270：Trae 切号取账号登录设备身份 (machine_id, device_id)（synthetic 凭证
    // 或真实凭证匹配），切号后 IDE 本地指纹与登录绑定设备同源
    let (machine_id, device_id_override) = if is_qoder {
        (crate::commands::qoder::machine_id_of(&state, user_id.trim()), None)
    } else if is_trae {
        match crate::commands::oauth::trae_account_device_identity(&state, user_id.trim()) {
            Some((m, d)) => (Some(m), Some(d)),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    let args = build_args(
        Action::Switch,
        target_app.as_deref(),
        Some(user_id.clone()),
        proxy_port,
        include_idb,
        expected_uid,
        machine_id,
        device_id_override,
        state.data_dir.clone(),
    )?;
    // 后台线程执行（流程含最长 ~45s 等待：优雅关闭 8s + auth 静默 10s + verify 30s，
    // 不阻塞命令返回；与原 stdout 读线程一致的异步语义）
    let app2 = app.clone();
    let uid_for_dc = user_id.clone();
    let is_doubao2 = is_doubao;
    let is_qoder2 = is_qoder;
    let is_qoder_work2 = is_qoder_work;
    // Qoder/QoderWork 切换管线没有内建 verify（Trae 走日志 uid、authfile 走 auth 文件/
    // vscdb 信号），这里用现成的实时登录探测补一轮身份确认：失败只降级 done 文案 +
    // 打快照异常标记，不改变「文件已恢复、客户端已启动」的成功语义。
    let qd_state = state.inner().clone();
    let qd_uid = user_id.trim().to_string();
    let qd_post_check: Option<
        Box<dyn FnOnce(&AppHandle, &std::path::Path) -> Option<String> + Send>,
    > = if is_qoder || is_qoder_work {
        Some(Box::new(move |app, dc_dir| {
            let target = if is_qoder {
                crate::switcher::TargetApp::Qoder
            } else {
                crate::switcher::TargetApp::QoderWork
            };
            let profiles_dir =
                crate::switcher::profile::profile_for(target, &qd_state.data_dir).profiles_dir;
            let mark = || {
                if is_qoder2 {
                    crate::switcher::icube::mark_snapshot_verify_failed(&profiles_dir, &qd_uid);
                } else {
                    crate::switcher::electron_root::mark_snapshot_verify_failed(
                        &profiles_dir,
                        &qd_uid,
                    );
                }
            };
            // 审查修复（P4）：复核轮询最长 20 秒，先发一条 running 进度，
            // 避免 done 终态静默延迟期间前端进度条无反馈（对齐 authfile confirm_switch）
            emit_switch_step(
                app,
                dc_dir,
                "verify",
                "running",
                "正在确认登录身份（最多等待 20 秒）…",
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let live = if is_qoder2 {
                    crate::commands::qoder::live_account_id(&qd_state)
                } else {
                    crate::commands::qoder::live_work_account_id(&qd_state)
                }
                .filter(|s| !s.is_empty());
                if let Some(live_id) = live {
                    if live_id == qd_uid {
                        if is_qoder2 {
                            crate::switcher::icube::clear_snapshot_verify_failed(
                                &profiles_dir,
                                &qd_uid,
                            );
                        } else {
                            crate::switcher::electron_root::clear_snapshot_verify_failed(
                                &profiles_dir,
                                &qd_uid,
                            );
                        }
                        return None;
                    }
                    mark();
                    let msg = format!(
                        "20 秒内未确认登录身份（客户端实际登录为 {live_id}，与目标 {qd_uid} 不一致；\
                         快照登录态可能已失效或发生回退，请在客户端核实，必要时重新登录后「保存当前登录态」）"
                    );
                    emit_switch_step(app, dc_dir, "verify", "warn", &msg);
                    return Some(msg);
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            mark();
            let msg = "20 秒内未确认登录身份（客户端可能未登录或尚未完成鉴权）；该快照的登录会话可能已失效，\
                 请打开客户端核实，若未登录请重新登录后「保存当前登录态」"
                .to_string();
            emit_switch_step(app, dc_dir, "verify", "warn", &msg);
            Some(msg)
        }))
    } else {
        None
    };
    let state_sync = state.inner().clone();
    let target_is_wb = target_app.as_deref() == Some("WorkBuddy");
    let state_pre_wb = state.inner().clone();
    // WorkBuddy 切前必须在客户端现场还在 live auth 里时先把「当前登录账号的新 token」
    // 采纳进 token store——否则切走回写只更新快照，客户端刚刷新的 RT 永远进不了 token store，
    // 后续助手侧拿旧 RT 刷新会触发轮换互踢（两边会话双双被服务端吊销）。
    let pre_job: Option<Box<dyn FnOnce(&AppHandle) + Send>> =
        if target_is_wb || migrate_job.is_some() {
            Some(Box::new(move |app: &AppHandle| {
                if target_is_wb {
                    if let Err(e) = crate::commands::workbuddy::sync_wb_live_auth_if_newer(
                        &state_pre_wb,
                        Some(app),
                        None,
                    ) {
                        fs_utils::app_log(
                            &state_pre_wb.data_dir,
                            &format!("[wb-token-sync] 切号前现场回写跳过: {e}"),
                        );
                    }
                }
                if let Some(job) = migrate_job {
                    job(app);
                }
            }))
        } else {
            None
        };
    run_in_background(app2, "switch-progress", "switch-done", args, pre_job, qd_post_check, Some(Box::new(move |app, dc_dir| {
        // 切换成功后补充该账号的账户中心（icube-dc）id 预留记录（只记录不展示）
        // 仅 icube 布局（Trae）有意义；豆包快照无 storage.json，跳过；
        // Qoder/QoderWork 无 icube-dc 通道（qoder_uid 另行回填），同样跳过
        if !is_doubao2 && !is_qoder2 && !is_qoder_work2 {
            let _ = crate::commands::trae_apps::backfill_dc_id_for(dc_dir, &uid_for_dc);
        }
        // WorkBuddy 切号成功后：即时采纳（带单调防倒退）+ 启动延迟追平监听，
        // 覆盖客户端慢启动 30~120s 后才完成令牌刷新的窗口，不阻塞 done 终态。
        if target_is_wb {
            let expected_sync_uid =
                crate::commands::workbuddy::pool_account_uid_by_id(&state_sync, &uid_for_dc);
            if let Err(e) = crate::commands::workbuddy::sync_wb_live_auth_if_newer(
                &state_sync,
                Some(app),
                expected_sync_uid.as_deref(),
            ) {
                fs_utils::app_log(
                    &state_sync.data_dir,
                    &format!("[wb-token-sync] 切号后回写跳过: {e}"),
                );
            }
            crate::commands::workbuddy::spawn_wb_post_switch_token_watch(
                &state_sync,
                app,
                expected_sync_uid,
            );
        }
    })));

    Ok(())
}

/// 保存当前登录态：关闭客户端 → 精准备份到 userId 槽位 → 重新启动。
/// 进度经 save-login-progress / save-login-done 事件流式返回，前端订阅契约不变。
// async：豆包分支含会话预检子进程（网络 I/O），同步命令会冻结 UI
#[tauri::command(async)]
pub fn save_current_login(
    app: AppHandle,
    state: State<AppState>,
    user_id: String,
    target_app: Option<String>,
) -> Result<(), String> {
    // 审查修复（入参校验）：同 switch_account，uid 白名单校验与其余入口对齐
    fs_utils::ensure_uid_safe(user_id.trim())?;

    // 保存前预检（仅豆包）：Live profile 必须持有登录会话 Cookie。没有 = 客户端当前未登录，
    // 保存只会把未登录状态存进账号槽（实测 908 槽被未登录态覆盖后"切换成功但永远没登录"），
    // 直接拒绝并告知补救方式。客户端此时仍在运行，Cookies 被锁由 Rust 复制到临时目录读取。
    if target_app.as_deref() == Some("Doubao") {
        crate::commands::doubao::ensure_live_has_login_session()?;
        // 服务端会话预检：本地 Cookie 存在≠会话有效。会话可能早已被服务端吊销
        // （客户端内退出过/被新登录顶替），存进去就是死会话，之后每次切换该账号都未登录
        //（实测 A 槽事故：20:43 保存的快照当时已是/随后被吊销的死会话）。expired 拒绝保存。
        crate::commands::doubao::probe_live_session_alive(&user_id)?;
    }

    // F2-5 保存守卫（authfile 布局，WorkBuddy/CodeBuddy）：校验客户端**实际登录**与
    // 目标账号一致，防止把 A 的登录态存进 B 的槽位——实测根源事故：CodeBuddy 槽位
    // 互相污染后（wb-45c 与 wb-98e 内容完全相同），「切换」怎么切都是同一个账号。
    // 登录信号：WorkBuddy = 共享 auth 文件 uid → 池反查；CodeBuddy = live storage.json
    // genie.userId → 池反查。检测不可用（未登录/解析失败/池中无此 uid）→ fail-open
    // 放行，交由备份流程既有兜底（auth 缺失整体跳过等）。
    // buddy-ai 国际版保存守卫（F2-5 同型）：WorkBuddy AI = 国际 auth 文件 uid →
    // buddy-ai 池反查；CodeBuddy AI = live genie.uid → buddy-ai 池反查。
    // 检测不可用 → fail-open 放行（备份流程既有兜底）
    if matches!(target_app.as_deref(), Some("WorkBuddyAI") | Some("CodeBuddyAI")) {
        let live_id = match target_app.as_deref() {
            Some("CodeBuddyAI") => crate::commands::workbuddy::codebuddy_ai_live_uid()
                .and_then(|uid| {
                    crate::commands::workbuddy::buddy_ai_pool_account_id_by_uid(&state, &uid)
                }),
            _ => crate::switcher::authfile::auth_file_uid(
                &crate::switcher::authfile::wb_ai_auth_file(),
            )
            .and_then(|uid| {
                crate::commands::workbuddy::buddy_ai_pool_account_id_by_uid(&state, &uid)
            }),
        };
        if let Some(live) = live_id {
            if !live.is_empty() && live != user_id.trim() {
                let profiles_dir = crate::switcher::profile::profile_for(
                    TargetApp::parse(target_app.as_deref().unwrap_or("WorkBuddyAI"))?,
                    &state.data_dir,
                )
                .profiles_dir;
                let msg = crate::switcher::save_reject_message(&profiles_dir, user_id.trim(), &live);
                fs_utils::app_log(&state.data_dir, &format!("保存登录态被守卫拦截: {msg}"));
                return Err(msg);
            }
        }
    }

    if matches!(target_app.as_deref(), Some("WorkBuddy") | Some("CodeBuddy")) {
        let live_id = match target_app.as_deref() {
            Some("CodeBuddy") => crate::commands::workbuddy::codebuddy_live_uid()
                .and_then(|uid| crate::commands::workbuddy::pool_account_id_by_uid(&state, &uid)),
            _ => crate::commands::workbuddy::pool_account_id_by_auth_uid(&state),
        };
        if let Some(live) = live_id {
            if !live.is_empty() && live != user_id.trim() {
                // issue #55 同型修复（issue #78 复审补齐）：拒绝文案按槽位状态分流
                // （无快照首存→指引客户端手动登录；槽位污染→指引退出重登；其余→
                // 通用文案），替换原一刀切「先切换」对首存场景不可执行的对仗文案
                let profiles_dir = crate::switcher::profile::profile_for(
                    TargetApp::parse(target_app.as_deref().unwrap_or("WorkBuddy"))?,
                    &state.data_dir,
                )
                .profiles_dir;
                let msg = crate::switcher::save_reject_message(&profiles_dir, user_id.trim(), &live);
                fs_utils::app_log(&state.data_dir, &format!("保存登录态被守卫拦截: {msg}"));
                return Err(msg);
            }
        }
    }

    // 2026-12-27 慢启动适配附带修复（保存守卫盲区）：authfile 布局的保存守卫以
    // auth 文件 uid 为真源，而 auth 文件刚被切换恢复写成目标账号 → 守卫必然放行；
    // 客户端未运行时「保存当前登录态」存的是磁盘残留（上次切换恢复的内容）而非
    // 实时现场，形成循环自证。fail-open 仅告警，不阻断（本机 09:52/09:54 两次
    // 「未运行」静默保存实测形态）。
    if matches!(target_app.as_deref(), Some("WorkBuddy"))
        && !crate::switcher::proc::any_running(&["WorkBuddy", "WorkBuddy-app"])
    {
        let warn_line = serde_json::json!({
            "stage": "save",
            "status": "warn",
            "message": "WorkBuddy 客户端当前未运行：本次保存的是磁盘上的既有登录态（上次切换恢复的内容），而非客户端实时现场；如需保存实时登录态请先启动客户端",
        })
        .to_string();
        emit_or_log(&app, "save-login-progress", serde_json::Value::String(warn_line), &state.data_dir);
    }

    // L1 保存守卫（icube 布局，Trae）：与 F2-5 同型。数据源改为
    // live_cloud_uid（issue #55 审查修复：客户端日志探测优先，hybrid 回退）——
    // hybrid 在手动重登后会被桥标记/快照冻结旧证据带偏，误拦合法保存，且拦截发生在
    // 数据源更可靠的 L2 日志校验之前，曾造成「OAuth 新账号无法建立首个快照」死锁
    // （切换要快照 → 快照要保存 → 保存被误拒）。与 L2 构成双层防护：L1 命令层
    // fail-fast（客户端尚未被关停，体验最好），L2 兜底防 L1 数据源失真后误放行。
    // 检测不可用（None，如未登录/无日志无证据无标记）→ fail-open 放行。
    if matches!(target_app.as_deref(), None | Some("Trae")) {
        let kind = target_app.as_deref().unwrap_or("Trae");
        if let Some(live) = crate::commands::trae_apps::live_cloud_uid(kind, &state.data_dir) {
            if !live.is_empty() && live != user_id.trim() {
                // issue #55 审查修复：拒绝文案按槽位状态分流（首存/污染/通用）
                let profiles_dir = crate::switcher::profile::profile_for(
                    TargetApp::parse(kind)?,
                    &state.data_dir,
                )
                .profiles_dir;
                let msg = crate::switcher::save_reject_message(&profiles_dir, user_id.trim(), &live);
                fs_utils::app_log(&state.data_dir, &format!("保存登录态被守卫拦截: {msg}"));
                return Err(msg);
            }
        }
    }

    fs_utils::app_log(&state.data_dir, &format!("开始保存当前登录态: user_id={user_id}"));

    // C4：豆包快照可选纳入 IndexedDB
    let include_idb = target_app.as_deref() == Some("Doubao")
        && state.settings().doubao_snapshot_include_idb;

    let args = build_args(
        Action::SaveCurrentLogin,
        target_app.as_deref(),
        Some(user_id.clone()),
        None,
        include_idb,
        String::new(),
        None,
        None,
        state.data_dir.clone(),
    )?;
    let is_doubao = target_app.as_deref() == Some("Doubao");
    let is_qoder = target_app.as_deref() == Some("Qoder");
    let is_qoder_work = target_app.as_deref() == Some("QoderWork");
    let app2 = app.clone();
    let uid_for_dc = user_id.clone();
    let state_sync = state.inner().clone();
    let target_is_wb = target_app.as_deref() == Some("WorkBuddy");
    run_in_background(app2, "save-login-progress", "save-login-done", args, None, None, Some(Box::new(move |app, dc_dir| {
        // 保存登录态成功后同样补充 dc id 预留记录（快照刚生成，来源最可靠）
        // 仅 icube 布局（Trae）有意义；豆包快照无 storage.json，跳过；
        // Qoder/QoderWork 无 icube-dc 通道（qoder_uid 另行回填），同样跳过
        if !is_doubao && !is_qoder && !is_qoder_work {
            let _ = crate::commands::trae_apps::backfill_dc_id_for(dc_dir, &uid_for_dc);
        }
        // WorkBuddy 保存登录态后：客户端 auth 文件就是当前生效凭证，立即采纳并热重载网关池
        //（allow_clear_red_when_unchanged=true：用户显式保存当前有效会话，清除旧红标）。
        if target_is_wb {
            let expected_sync_uid =
                crate::commands::workbuddy::pool_account_uid_by_id(&state_sync, &uid_for_dc);
            if let Err(e) = crate::commands::workbuddy::sync_token_store_from_live_auth_ex(
                &state_sync,
                Some(app),
                expected_sync_uid.as_deref(),
                true,
            ) {
                fs_utils::app_log(
                    &state_sync.data_dir,
                    &format!("[wb-token-sync] 保存登录态后回写跳过: {e}"),
                );
            }
        }
    })));

    Ok(())
}

/// 6 层设备标识重置（switcher ResetDeviceIds 动作）
/// 进度经 device-reset-progress / device-reset-done 事件流式返回，前端订阅契约不变。
/// target_app：恒为 Trae（Trae CN，2026-10-14 合并后唯一 TRAE 客户端）
#[tauri::command(async)]
pub fn reset_device_ids(
    app: AppHandle,
    state: State<AppState>,
    target_app: Option<String>,
) -> Result<(), String> {
    let _ = target_app; // 前端历史入参不再分派（原 TraeWork 分支随合并退役）
    let target = "Trae";
    fs_utils::app_log(&state.data_dir, "开始 6 层设备标识重置");
    let args = build_args(
        Action::ResetDeviceIds,
        Some(target),
        None,
        None,
        false,
        String::new(),
        None,
        None,
        state.data_dir.clone(),
    )?;
    run_in_background(app, "device-reset-progress", "device-reset-done", args, None, None, None);
    Ok(())
}
