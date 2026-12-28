//! authfile 布局快照（WorkBuddy/CodeBuddy，原 PS Backup/Restore-AuthFileProfile、
//! Wait-AuthFileQuiet、Get-AuthFileUid、Confirm-AuthFileSwitch 924-1243 对译）。
//!
//! 依据 workbuddy-product-design.md §3.3（M2 账号切换 authfile 布局）：
//!   L1 必选  WorkBuddy 5.13.2+：~/.workbuddy/auth/workbuddy-desktop.info；
//!           5.13.1 及更早：%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\workbuddy-desktop.info
//!           （路径解析/布局判定统一走 crate::workbuddy_paths，镜像客户端的迁移标记）
//!           （登录态 JSON；客户端启动时会重写并生成历史快照
//!             workbuddy-desktop.<ts>.<pid>.<uuid>.info，作交叉校验，不入快照槽）
//!           注意：该文件为 **WorkBuddy 专属登录驱动源**（F2-4）——恢复仅对 WorkBuddy
//!           回写；CodeBuddy 登录真源在自身 vscdb（L3），回写共享 auth 会连带切换
//!           WorkBuddy（实测端隔离缺陷），已跳过
//!   L2 体验  ~\<app_data_dir>\storage\user-<uid>* 目录（用户级数据，随账号迁移）
//!   L3（仅 CodeBuddy）state.vscdb 登录真源（含 -wal/-shm 边车/.backup/storage.json
//!     + tencent-cloud.coding-copilot 扩展存储目录）——PS 审查修复点：-wal/-shm 必须
//!     随主库快照，WAL 模式下最新登录写入可能尚未 checkpoint 进主库
//!   元数据  slot\meta.json：uid / savedAt（供 Rust 端校验与账号池回填）
//! 快照/恢复前客户端须已关闭（入口 Switch/SaveCurrentLogin 已先 stop_app）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use super::copy;
use super::{ProgressSink, Session, StepStatus};
use crate::tasks::wb_common::Creds;

// 路径统一经 crate::workbuddy_paths 解析（WorkBuddy 5.13.2 把 auth 从
// CodeBuddyExtension\Data\Public\auth 迁到 ~/.workbuddy/auth；旧布局由迁移证据兜底）。
// WB_AUTH_FILE_NAME 与命令层/任务层共用同一常量，避免多处各写一套文件名。
use crate::workbuddy_paths::WB_AUTH_FILE_NAME;

/// 旧布局 auth 目录：仅不参与 5.13.2 迁址的 WorkBuddy AI / CodeBuddy AI 使用。
pub(crate) fn wb_legacy_auth_dir() -> PathBuf {
    crate::workbuddy_paths::legacy_auth_dir()
}

/// WorkBuddy 国内版当前生效的 auth（目录, 文件）——每次运行按客户端迁址证据解析。
pub(crate) fn wb_auth_location() -> (PathBuf, PathBuf) {
    crate::workbuddy_paths::auth_location()
}

/// WorkBuddy 国内版当前生效的 auth 文件。
pub(crate) fn wb_auth_file() -> PathBuf {
    crate::workbuddy_paths::resolved_auth_file()
}

/// 国际版 WorkBuddy AI auth 文件（旧目录同目录异名：workbuddy-desktop-ai.info；
/// 国际版不在 5.13.2 迁址范围，仍用旧布局；与国内 workbuddy-desktop.info 共存互不干扰；
/// 2026-10-16 本机实测确认）。由 Session::new 按 TargetApp::WorkBuddyAI 注入 sess.auth_file。
pub(crate) fn wb_ai_auth_file() -> PathBuf {
    wb_legacy_auth_dir().join("workbuddy-desktop-ai.info")
}

/// 国际版 CodeBuddy AI auth 文件（同目录异名推定：codebuddy-desktop-ai.info，
/// 对齐 workbuddy → workbuddy-desktop-ai.info 命名惯例；国际客户端 auth 文件名
/// 暂无实测证据，若推定名不存在，backup_authfile 已按 M7 将 CodeBuddy 系 L1
/// 可选化——auth 文件缺失时跳过 L1、登录真源走 L3 vscdb，行为仍正确）。
/// 由 Session::new 按 TargetApp::CodeBuddyAI 注入 sess.auth_file。
pub(crate) fn cb_ai_auth_file() -> PathBuf {
    wb_legacy_auth_dir().join("codebuddy-desktop-ai.info")
}

/// 快照槽内 auth 文件名（随会话目标而异：国内 / 国际异名共存，
/// 备份与恢复按会话实际 auth 文件名对齐，勿再硬编码常量）
fn slot_auth_name(sess: &Session) -> String {
    sess.auth_file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(WB_AUTH_FILE_NAME)
        .to_string()
}

/// 关闭客户端后 auth 文件可能仍被延迟回写（强杀后残留子进程退出落盘，实测恢复后
/// 3 秒被旧账号回写）。备份前等待其静默：mtime 连续 2 秒不变（最长 10 秒），
/// 避免把"回写到一半"的旧登录备份进快照。
/// **调用点仅 backup_authfile 开头（PS 968）**——Restore 路径不等待（PS 1062 起
/// 无此调用，保持一致勿在恢复侧新增，否则恢复多出最长 10s）。
fn wait_auth_file_quiet(auth_file: &Path, sink: &dyn ProgressSink) {
    let Ok(meta) = std::fs::metadata(auth_file) else { return };
    let Ok(last) = meta.modified() else { return };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(2));
        let cur = std::fs::metadata(auth_file).and_then(|m| m.modified());
        match cur {
            Ok(t) if t != last => {
                // 变动了，继续等待至静默
            }
            _ => return, // 与上次相同（或读取失败）= 静默
        }
    }
    sink.step(
        "backup",
        StepStatus::Warn,
        "auth 文件持续变动（疑似仍有客户端进程在回写），继续执行但请核实切换结果",
    );
}

/// 从 auth 文件 JSON 提取 uid（兼容 account.uid / uid / auth.account.uid / auth.uid
/// 四键，PS 953-963；按 PS 精确四键保持日志可对拍）
pub fn auth_file_uid(path: &Path) -> Option<String> {
    if !path.exists() {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let j: serde_json::Value =
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    auth_file_uid_value(&j)
}

/// 纯 Value 版 uid 提取（四键兼容，供快照合成后自检复用）
fn auth_file_uid_value(j: &serde_json::Value) -> Option<String> {
    for v in [
        j.get("account").and_then(|a| a.get("uid")),
        j.get("uid"),
        j.get("auth").and_then(|a| a.get("account")).and_then(|a| a.get("uid")),
        j.get("auth").and_then(|a| a.get("uid")),
    ] {
        if let Some(v) = v {
            if let Some(s) = v.as_str() {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

/// 备份（PS Backup-AuthFileProfile 965-1060 对译）
/// 具名账号槽位（排除 last / last.bak / last.bak2 这类「当前现场」备份槽）
fn is_named_slot(slot: &str) -> bool {
    !matches!(slot, "last" | "last.bak" | "last.bak2")
}

/// 槽位 meta.json 记录的登录身份（缺失/损坏 → None）
fn read_slot_meta_uid(slot_dir: &Path) -> Option<String> {
    let raw = crate::fs_utils::read_json::<serde_json::Value>(&slot_dir.join("meta.json"));
    raw.get("uid")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 账号列表用：槽位 meta.uid（`dir/<id>/meta.json`）；缺槽/缺字段 → None。
/// 与账号 uid 不一致 = 快照里装的是别的账号的登录态（需重新保存）。
pub(crate) fn read_slot_uid(dir: &Path, id: &str) -> Option<String> {
    read_slot_meta_uid(&dir.join(id))
}

/// 客户端当前 live 登录身份：CodeBuddy 系取 `globalStorage\storage.json` 的 genie.userId；
/// WorkBuddy 系优先 skeleton 登录快照 primary.uid、缺失才回退 auth 文件 uid。
/// **2026-11-10 污染源头切断**：共享 auth 文件记录的是 **WorkBuddy** 当前账号，
/// CB 系 genie.userId 读不到时回退它，会把 WorkBuddy 的 uid 写进 CB 槽位 meta.json
///（本机确诊的「CB快照异常」全量误报根因：4/6 账号槽位 meta.uid 均为他端 uid）。
/// 故 CB 系 genie 读不到 = 客户端未运行/未登录/genie 未回写，fail-closed 返回 None
///（守卫跳过比对、meta 落 null，绝不落他端身份）。
/// WorkBuddy 系同理优先 skeleton——现版本客户端接受登录后只重写 skeleton 快照、
/// 不回写 auth 文件（2026-10-30 实测 auth mtime 停在旧日期），手动登录后立即
/// 「保存当前登录态」时 auth 文件可能仍停在上一个账号，用它会触发槽位身份对齐
/// 守卫误拦；skeleton primary.uid 随每次登录/切换重写，是更可信的 live 信号。
pub(crate) fn live_login_uid(sess: &Session) -> Option<String> {
    if matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI") {
        sess.prof
            .cb_global_storage_dir
            .as_ref()
            .and_then(|gs_dir| {
                let raw =
                    crate::fs_utils::read_json::<serde_json::Value>(&gs_dir.join("storage.json"));
                crate::fs_utils::dig(&raw, &["genie.userId"])
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
    } else {
        skeleton_snapshot_uid(sess).or_else(|| auth_file_uid(&sess.auth_file))
    }
}

/// 槽位**内容级**登录身份：槽内 `vscdb/storage.json` 的 genie.userId（恢复会把它
/// 原样拷进 live，是「槽里装的是谁」的权威答案，confirm_switch 期望链同源）。
/// 缺失/损坏 → None。`pub(crate)`：账号列表读侧容忍判定（commands/workbuddy/
/// accounts.rs）复用同一份解析，避免两处各写一套键序而漂移。
pub(crate) fn cb_slot_content_uid(slot_dir: &Path) -> Option<String> {
    let raw = crate::fs_utils::read_json::<serde_json::Value>(
        &slot_dir.join("vscdb").join("storage.json"),
    );
    crate::fs_utils::dig(&raw, &["genie.userId"])
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// WorkBuddy skeleton 登录快照（`storage\skeleton\account-snapshot.json`）的
/// primary.uid（旧平铺键兜底）；缺失/损坏 → None。
fn skeleton_snapshot_uid(sess: &Session) -> Option<String> {
    let raw = crate::fs_utils::read_json::<serde_json::Value>(
        &sess
            .prof
            .data_dir
            .join("storage")
            .join("skeleton")
            .join("account-snapshot.json"),
    );
    snapshot_uid_of(&raw)
}

pub fn backup_authfile(sess: &Session, slot: &str, sink: &dyn ProgressSink) -> Result<(), String> {
    let auth_file = &sess.auth_file;
    // 关闭客户端后先等 auth 文件静默（残留进程可能延迟回写旧登录，实测 3 秒后才落盘）
    wait_auth_file_quiet(&auth_file, sink);
    let dest = sess.prof.profiles_dir.join(slot);
    // 审查修复（M7）：CodeBuddy 系（CN/AI）登录真源在 L3 vscdb，auth 文件缺失
    // 不构成早退理由——原实现对 CodeBuddyAI 会话用国内共享 auth 文件做前置判断，
    // 纯国际用户（无国内 WorkBuddy auth 文件）整体早退连 L3 一起跳过，切换空转
    let is_codebuddy = matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI");
    if !auth_file.exists() && !is_codebuddy {
        // 前置早退：首次使用/从未登录场景（区别于复制失败）——不建槽、不写 meta、
        // 不动 .bak，整体返回
        sink.step(
            "backup",
            StepStatus::Warn,
            &format!("auth 文件不存在（可能从未登录）：{}", auth_file.display()),
        );
        return Ok(());
    }
    // live 身份（L2 用，同时做槽位身份对齐守卫）：CodeBuddy 系只读 genie.userId
    //（2026-11-10 切断 auth 文件回退——那会把 WorkBuddy 的 uid 写进 CodeBuddy 槽位
    // meta），WorkBuddy 系 skeleton 优先、缺失回退 auth 文件。
    let uid = live_login_uid(sess);

    // 槽位身份对齐守卫（2026-10-30 实测）：客户端把无效会话回退到账号 A 后，流程仍按
    // 「检测到的目标 A'」把现场写进 A' 槽位，结果 A' 槽里装的是 A 的登录态（槽 meta.uid
    // 与槽位账号不符，下次切换必然失败）。具名槽位写入前比对原有 meta.uid 与当前 live
    // 身份，不一致就跳过；last/last.bak 是"当前现场"备份，放行。
    // **内容级放行（2026-11-10 加固）**：守卫本意是防「A 的现场写进 A' 槽位」；槽内
    // vscdb genie.userId 与 live 一致说明槽里装的就是当前登录的这个账号，meta.uid
    // 不一致只是历史污染（WorkBuddy auth uid 误写入）——放行回写并顺带把 meta 修正
    // 为正确身份（下方 meta 写入用 live uid），「保存当前登录态」从此也是 meta 污染
    // 的自愈路径。
    if is_named_slot(slot) {
        let content_healed = matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI")
            && uid
                .as_deref()
                .is_some_and(|live| cb_slot_content_uid(&dest).as_deref() == Some(live));
        if !content_healed {
            if let (Some(live), Some(prev)) = (uid.as_deref(), read_slot_meta_uid(&dest)) {
                if prev != live {
                    sink.step(
                        "backup",
                        StepStatus::Warn,
                        &format!(
                            "槽位 {slot} 原有登录身份 {prev}，与客户端当前实际登录 {live} 不一致，\
                             已跳过回写（防止把别的账号登录态写进该槽位）；请确认客户端已登录目标账号后重试"
                        ),
                    );
                    return Ok(());
                }
            }
        }
    }

    // 单代回滚保护（对齐豆包：覆盖前挪 .bak）
    copy::rotate_bak(&dest, slot, sink);
    std::fs::create_dir_all(dest.join("auth")).map_err(|e| format!("创建快照目录失败: {e}"))?;
    let mut copied = 0usize;

    // L1：auth 文件（WorkBuddy 系必选；CodeBuddy 端隔离可选——F2-4：CodeBuddy
    // 不消费共享 auth 文件、恢复侧跳过回写，文件缺失仅 Skip 不阻断）
    let snap_auth = dest.join("auth").join(slot_auth_name(sess));
    match std::fs::copy(&auth_file, &snap_auth) {
        Ok(_) => {
            // 快照权限收敛（审查 #7）：fs::copy 继承源文件权限位，明文 token 快照不得外放
            #[cfg(unix)]
            harden_auth_mode(&snap_auth);
            copied += 1;
            sink.step("backup", StepStatus::Ok, "L1 auth 文件已备份");
        }
        Err(_) if is_codebuddy && !auth_file.exists() => {
            sink.step(
                "backup",
                StepStatus::Skip,
                "L1 auth 文件不存在，跳过（CodeBuddy 登录真源在 vscdb，见 L3）",
            );
        }
        Err(e) => {
            sink.step("backup", StepStatus::Error, &format!("auth 文件备份失败: {e}"));
            return Err(super::thrown(sink, "auth 文件备份失败"));
        }
    }

    // L2 体验：~\<app_data>\storage\user-<uid>* 目录（uid 见函数开头的 live_login_uid；
    // CodeBuddy 系不从共享 auth 文件取号——那是 WorkBuddy 的登录账号，2026-10-25 实测
    // 会把 WorkBuddy 的 uid 写进 CodeBuddy 槽位 meta，导致确认期误判「已回退」）
    match &uid {
        Some(uid) => {
            let storage_dir = sess.prof.data_dir.join("storage");
            if storage_dir.exists() {
                let mut user_dirs: Vec<PathBuf> = std::fs::read_dir(&storage_dir)
                    .map(|entries| {
                        entries
                            .flatten()
                            .map(|e| e.path())
                            .filter(|p| {
                                p.is_dir()
                                    && p.file_name()
                                        .and_then(|n| n.to_str())
                                        .map(|n| n.starts_with(&format!("user-{uid}")))
                                        .unwrap_or(false)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                user_dirs.sort();
                for d in &user_dirs {
                    let name = d.file_name().unwrap_or_default().to_string_lossy().to_string();
                    let target = dest.join("storage").join(&name);
                    let _ = std::fs::remove_dir_all(&target);
                    if copy::copy_snapshot_item(d, &target) {
                        copied += 1;
                    }
                }
                if !user_dirs.is_empty() {
                    sink.step(
                        "backup",
                        StepStatus::Ok,
                        &format!("L2 用户数据已备份（{} 个目录）", user_dirs.len()),
                    );
                } else {
                    sink.step(
                        "backup",
                        StepStatus::Skip,
                        "L2 用户数据目录不存在，跳过（首次登录前正常）",
                    );
                }
            }
        }
        None => {
            sink.step(
                "backup",
                StepStatus::Warn,
                if auth_file.exists() {
                    "auth 文件中未能解析 uid（JSON 结构变化？），L2 跳过"
                } else {
                    "auth 文件不存在，无法解析 uid，L2 跳过"
                },
            );
        }
    }

    // Intl 扩展（仅 WorkBuddy AI）：国际客户端登录态除 auth 文件外，还落在
    // security/<uid> 加密 vault（cipher 目录）与根级 user-<uid>* 目录（与
    // storage/user-* 并存，本机实测 2026-10-16）——随账号一并快照
    if sess.prof.app_name == "WorkBuddy AI" {
        if let Some(uid) = &uid {
            let mut root_dirs: Vec<PathBuf> = std::fs::read_dir(&sess.prof.data_dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_dir()
                                && p.file_name()
                                    .and_then(|n| n.to_str())
                                    .map(|n| n.starts_with(&format!("user-{uid}")))
                                    .unwrap_or(false)
                        })
                        .collect()
                })
                .unwrap_or_default();
            root_dirs.sort();
            for d in &root_dirs {
                let name = d.file_name().unwrap_or_default().to_string_lossy().to_string();
                let target = dest.join("root_user").join(&name);
                let _ = std::fs::remove_dir_all(&target);
                if copy::copy_snapshot_item(d, &target) {
                    copied += 1;
                }
            }
            if !root_dirs.is_empty() {
                sink.step(
                    "backup",
                    StepStatus::Ok,
                    &format!("Intl 根级用户数据已备份（{} 个目录）", root_dirs.len()),
                );
            }
            let sec_dir = sess.prof.data_dir.join("security").join(uid);
            if sec_dir.is_dir() {
                let target = dest.join("security").join(uid);
                let _ = std::fs::remove_dir_all(&target);
                if copy::copy_snapshot_item(&sec_dir, &target) {
                    copied += 1;
                    sink.step("backup", StepStatus::Ok, "Intl security vault 已备份");
                }
            }
        }
    }

    // L3（仅 CodeBuddy）：vscdb 登录真源快照。CodeBuddy CN 桌面端登录态在
    // %APPDATA%\CodeBuddy CN\User\globalStorage（state.vscdb 的 secret://…
    // planning-genie.new.accessTokencn，实测确认），仅备份共享 auth 文件对它无效
    //（root cause：切 CodeBuddy "还是最初的登录账号"）。含 backup 库与扩展存储目录
    //（防 VS Code 启动从 backup/扩展缓存恢复旧登录）。客户端已由 stop_app 关闭，
    // vscdb 无锁可整文件复制。
    if matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI") {
        if let Some(gs_dir) = &sess.prof.cb_global_storage_dir {
            if gs_dir.join("state.vscdb").exists() {
                let dest_vscdb = dest.join("vscdb");
                std::fs::create_dir_all(&dest_vscdb).map_err(|e| e.to_string())?;
                // 审查修复：-wal/-shm 边车必须随主库一起快照——SQLite WAL 模式下
                // 最新登录写入可能尚未 checkpoint 进主库，漏拷会丢失；恢复侧也依赖
                // 它们正确回放。
                for f in [
                    "state.vscdb",
                    "state.vscdb-wal",
                    "state.vscdb-shm",
                    "state.vscdb.backup",
                    "storage.json",
                ] {
                    let src_f = gs_dir.join(f);
                    if src_f.exists() {
                        let _ = std::fs::copy(&src_f, dest_vscdb.join(f));
                        copied += 1;
                    }
                }
                let cop_dir = gs_dir.join("tencent-cloud.coding-copilot");
                if cop_dir.exists() {
                    let cop_dst = dest_vscdb.join("tencent-cloud.coding-copilot");
                    let _ = std::fs::remove_dir_all(&cop_dst);
                    if copy::copy_snapshot_item(&cop_dir, &cop_dst) {
                        copied += 1;
                    }
                }
                sink.step(
                    "backup",
                    StepStatus::Ok,
                    "L3 vscdb 登录态已备份（CodeBuddy CN globalStorage）",
                );
            }
        }
    }

    // 元数据（app 记录实际目标应用：WorkBuddy 与 CodeBuddy 共用 authfile 管线，
    // 以档案名区分）。统一无 BOM 写入——修复 PS 两布局 BOM 不一致（authfile 版
    // 曾带 BOM、chromium 版无 BOM，8.2 #5）
    let meta = json!({
        "schemaVersion": 1,
        "layout": "authfile",
        "app": sess.prof.app_name,
        "uid": uid,
        "savedAt": crate::fs_utils::now_ts(),
        "savedAtMs": chrono::Utc::now().timestamp_millis(),
    });
    if let Err(e) =
        std::fs::write(dest.join("meta.json"), serde_json::to_string(&meta).unwrap_or_default())
    {
        sink.step(
            "backup",
            StepStatus::Warn,
            &format!("meta.json 写入失败（不影响快照）: {e}"),
        );
    }
    sink.step(
        "backup",
        StepStatus::Ok,
        &format!("已备份当前登录态到 {slot} ({copied} 项)"),
    );
    Ok(())
}

/// 恢复（PS Restore-AuthFileProfile 1062-1145 对译）
pub fn restore_authfile(
    sess: &Session,
    slot: &str,
    sink: &dyn ProgressSink,
) -> Result<(), String> {
    let auth_dir = &sess.auth_dir;
    let auth_file = &sess.auth_file;
    let (src, _slot_label) = copy::resolve_slot(sess, slot, sink)?;
    let auth_src = src.join("auth").join(slot_auth_name(sess));
    // 审查修复（M7）：CodeBuddy 系备份侧已允许 L1 auth 文件缺席（登录真源在
    // vscdb，见 L3），恢复侧若仍强制要求，会把纯国际用户的合法快照（仅 vscdb、
    // 无 auth 文件）误判「不完整」而中止恢复
    let is_codebuddy = matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI");
    if !auth_src.exists() && !is_codebuddy {
        sink.step(
            "restore",
            StepStatus::Error,
            "快照缺少 auth 文件，疑似不完整快照，已中止恢复",
        );
        return Err(super::thrown(sink, &format!("快照缺少 auth 文件（槽位 {slot}）")));
    }
    let mut restored = 0usize;

    // F2-4 端隔离（实测 2026-09-15）：共享 auth 文件是 **WorkBuddy** 的登录驱动源，
    // CodeBuddy 不消费它（登录真源在自身 vscdb，见 L3）——切/存 CodeBuddy 时回写
    // 共享 auth 会把 WorkBuddy 的登录一并切走（实测「切 CodeBuddy 时 WorkBuddy
    // 伴随切换」根因）。CodeBuddy 恢复跳过 L1 回写，仅走 L3 vscdb；
    //   WorkBuddy 恢复保持原语义。
    if is_codebuddy {
        sink.step(
            "restore",
            StepStatus::Skip,
            "L1 共享 auth 文件跳过回写（CodeBuddy 登录真源在自身 vscdb；该文件为 WorkBuddy 登录驱动源，回写会连带切换 WorkBuddy）",
        );
    } else {
        // L1 必选：回写 auth 文件
        if let Err(e) = {
            let _ = std::fs::create_dir_all(&auth_dir);
            std::fs::copy(&auth_src, &auth_file)
        } {
            sink.step("restore", StepStatus::Error, &format!("auth 文件恢复失败: {e}"));
            return Err(super::thrown(sink, "auth 文件恢复失败"));
        }
        // 回写权限收敛（审查 #7）：备份源文件权限不受本工具控制，恢复后的 live auth 同样不得外放
        #[cfg(unix)]
        harden_auth_mode(&auth_file);
        restored += 1;
        sink.step("restore", StepStatus::Ok, "L1 auth 文件已恢复");

        // 清除客户端的「登出标记」（2026-10-30 实测）：客户端登出时会写
        // `{auth}.logged-out`，启动时读到它就 `Auth logout marker found, ignoring
        // stored session` —— 恢复进去的登录态被**静默忽略**，表现为「切换成功但客户端
        // 一直未登录」。一次切到失效快照就会留下该标记，此后本端所有切换全部失效，
        // 故必须在恢复后无条件清掉。
        if clear_logout_marker(&auth_file) {
            sink.step(
                "restore",
                StepStatus::Ok,
                "已清除客户端登出标记（.logged-out）：否则客户端会忽略恢复的登录态",
            );
        }

        // 回写校验：确认落盘内容确为目标账号（防复制中途失败或复制后立即被其他进程回写）
        let want_uid = auth_file_uid(&auth_src);
        let got_uid = auth_file_uid(&auth_file);
        if let (Some(want), Some(got)) = (&want_uid, &got_uid) {
            if got != want {
                sink.step(
                    "restore",
                    StepStatus::Error,
                    "auth 文件恢复后 uid 不一致（疑似被其他进程回写），已中止启动",
                );
                return Err(super::thrown(sink, "auth 文件恢复后校验失败（uid 不一致）"));
            }
        }
    }

    // L2 体验：storage\user-* 目录对称回写
    let slot_storage = src.join("storage");
    if slot_storage.exists() {
        let dest_storage = sess.prof.data_dir.join("storage");
        let _ = std::fs::create_dir_all(&dest_storage);
        if let Ok(entries) = std::fs::read_dir(&slot_storage) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let target = dest_storage.join(&name);
                let _ = std::fs::remove_dir_all(&target);
                if copy::copy_snapshot_item(&p, &target) {
                    restored += 1;
                }
            }
        }
        sink.step("restore", StepStatus::Ok, "L2 用户数据已恢复");
    }

    // Intl 扩展（仅 WorkBuddy AI）：security/<uid> vault 与根级 user-<uid>* 对称回写
    //（备份侧同构；槽内没有 = 旧版快照或目标账号从未在本机登录，跳过不报错）
    if sess.prof.app_name == "WorkBuddy AI" {
        let slot_root = src.join("root_user");
        if slot_root.exists() {
            if let Ok(entries) = std::fs::read_dir(&slot_root) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if !p.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let target = sess.prof.data_dir.join(&name);
                    let _ = std::fs::remove_dir_all(&target);
                    if copy::copy_snapshot_item(&p, &target) {
                        restored += 1;
                    }
                }
                sink.step("restore", StepStatus::Ok, "Intl 根级用户数据已恢复");
            }
        }
        let slot_sec = src.join("security");
        if slot_sec.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&slot_sec) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if !p.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let target = sess.prof.data_dir.join("security").join(&name);
                    let _ = std::fs::remove_dir_all(&target);
                    if copy::copy_snapshot_item(&p, &target) {
                        restored += 1;
                    }
                }
                sink.step("restore", StepStatus::Ok, "Intl security vault 已恢复");
            }
        }
    }

    // L3（仅 CodeBuddy）：回写 vscdb 登录真源。旧版快照（L3 落地前）无 vscdb →
    // 仅告警不硬失败（auth 文件仍恢复，但客户端登录态大概率不变——如实提示重新保存）。
    if matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI") {
        if let Some(gs_dir) = &sess.prof.cb_global_storage_dir {
            let slot_vscdb = src.join("vscdb");
            if slot_vscdb.join("state.vscdb").exists() {
                let _ = std::fs::create_dir_all(gs_dir);
                // 审查修复：恢复前先清掉现场残留的 -wal/-shm——旧 WAL 重放到刚恢复的
                // 主库会把目标账号的登录写回旧数据（SQLITE 回放语义），必须先删再拷。
                for stale in ["state.vscdb-wal", "state.vscdb-shm"] {
                    let _ = std::fs::remove_file(gs_dir.join(stale));
                }
                for f in [
                    "state.vscdb",
                    "state.vscdb-wal",
                    "state.vscdb-shm",
                    "state.vscdb.backup",
                    "storage.json",
                ] {
                    let src_f = slot_vscdb.join(f);
                    if src_f.exists() {
                        let _ = std::fs::copy(&src_f, gs_dir.join(f));
                        restored += 1;
                    }
                }
                let cop_src = slot_vscdb.join("tencent-cloud.coding-copilot");
                if cop_src.exists() {
                    let cop_dst = gs_dir.join("tencent-cloud.coding-copilot");
                    let _ = std::fs::remove_dir_all(&cop_dst);
                    if copy::copy_snapshot_item(&cop_src, &cop_dst) {
                        restored += 1;
                    }
                }
                sink.step(
                    "restore",
                    StepStatus::Ok,
                    "L3 vscdb 登录态已恢复（CodeBuddy CN globalStorage）",
                );
            } else {
                sink.step(
                    "restore",
                    StepStatus::Warn,
                    &format!(
                        "槽位 {slot} 为旧版快照（无 vscdb 登录态），CodeBuddy 无登录数据可恢复（共享 auth 文件属 WorkBuddy，F2-4 起不回写）——请在客户端登录目标账号后重新「保存当前登录态」升级快照"
                    ),
                );
            }
        }
    }
    sink.step(
        "restore",
        StepStatus::Ok,
        &format!("已恢复账号 {slot} 的登录态 ({restored} 项)"),
    );
    Ok(())
}

// ── 快照合成（issue #78 方案 A：冷启动死锁解除）────────────────────────────
//
// 「切换要快照 → 快照要保存 → 保存被 F2-5 守卫拒绝（客户端当前登录是别的账号）→
//  旧账号不会被自动登出」闭环成死锁（issue #78）。方案 A：无快照账号改由工具侧
// 凭证副本（token store，账号登录/OAuth 时自动留存）合成一份**最小可用**的
// authfile 快照（仅 L1 auth 文件 + meta），让「切换」能先恢复出该账号登录态；
// 客户端接受后 confirm_switch 确认，再由 switch_flow 调 backup_current 升级为
// 完整快照（rotate_bak 顺带把合成槽轮转为 .bak 留作回退）。

/// 递归键替换命中报告：各组是否至少改写一处（决定合成后是否需要补写默认键位）
#[derive(Default)]
struct RewriteHits {
    uid: bool,
    access: bool,
    refresh: bool,
    expires: bool,
    refresh_expires: bool,
}

/// 过期时间值形态保持：壳中原值是字符串（RFC3339 形态）则仍写字符串，
/// 否则写毫秒数；毫秒转 RFC3339 失败回退毫秒数
fn expires_value(orig: Option<&serde_json::Value>, ms: i64) -> serde_json::Value {
    if orig.is_some_and(serde_json::Value::is_string) {
        if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
            return json!(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        }
    }
    json!(ms)
}

/// 尝试把单个键按身份组替换（键名大小写不敏感；仅标量形态替换、仅非空值替换），
/// 返回是否替换。嵌套形态（键值仍是对象）返回 false 交由递归下钻。
fn replace_identity_key(
    k: &str,
    v: &mut serde_json::Value,
    creds: &Creds,
    hits: &mut RewriteHits,
) -> bool {
    let lk = k.to_ascii_lowercase();
    let scalar = v.is_string() || v.is_null() || v.is_number();
    let set_str = |v: &mut serde_json::Value, s: &str| *v = json!(s);
    if scalar && !creds.uid.is_empty() && matches!(lk.as_str(), "uid" | "userid" | "user_id") {
        set_str(v, &creds.uid);
        hits.uid = true;
        return true;
    }
    if scalar
        && !creds.access_token.is_empty()
        && matches!(lk.as_str(), "accesstoken" | "access_token")
    {
        set_str(v, &creds.access_token);
        hits.access = true;
        return true;
    }
    if scalar
        && !creds.refresh_token.is_empty()
        && matches!(lk.as_str(), "refreshtoken" | "refresh_token")
    {
        set_str(v, &creds.refresh_token);
        hits.refresh = true;
        return true;
    }
    // 过期键保留原值形态（字符串 RFC3339 / 数字毫秒），仅换值；
    // expiresat/expires_at 为 RFC3339 形态键名（与 refreshexpiresat 对称覆盖）
    if scalar
        && creds.expires_at_ms.is_some()
        && matches!(
            lk.as_str(),
            "expiresatms" | "expires_at_ms" | "accesstokenexpiresatms" | "expires_in_ms"
                | "expiresat" | "expires_at"
        )
    {
        *v = expires_value(Some(v), creds.expires_at_ms.unwrap_or_default());
        hits.expires = true;
        return true;
    }
    if scalar
        && creds.refresh_expires_at_ms.is_some()
        && matches!(
            lk.as_str(),
            "refreshexpiresatms" | "refresh_expires_at_ms" | "refreshexpiresat"
        )
    {
        *v = expires_value(Some(v), creds.refresh_expires_at_ms.unwrap_or_default());
        hits.refresh_expires = true;
        return true;
    }
    if scalar && !creds.nickname.is_empty() && matches!(lk.as_str(), "nickname" | "nick_name") {
        set_str(v, &creds.nickname);
        return true;
    }
    if scalar
        && !creds.edition.is_empty()
        && matches!(lk.as_str(), "editiontype" | "edition_type" | "edition")
    {
        set_str(v, &creds.edition);
        return true;
    }
    if scalar && !creds.domain.is_empty() && lk == "domain" {
        set_str(v, &creds.domain);
        return true;
    }
    false
}

/// 递归替换壳内身份键：保持壳文件原有形态（嵌套位置/值类型/客户端私有字段一律
/// 不动，只改值），改写不了的形态原样保留（客户端私有校验字段不碰）
fn rewrite_identity_keys(j: &mut serde_json::Value, creds: &Creds) -> RewriteHits {
    let mut hits = RewriteHits::default();
    fn walk(j: &mut serde_json::Value, creds: &Creds, hits: &mut RewriteHits) {
        match j {
            serde_json::Value::Object(map) => {
                for (k, v) in map.iter_mut() {
                    if !replace_identity_key(k, v, creds, hits) {
                        walk(v, creds, hits);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for v in items.iter_mut() {
                    walk(v, creds, hits);
                }
            }
            _ => {}
        }
    }
    walk(j, creds, &mut hits);
    // 裸键 token 兜底：live auth 文件实测存在裸键 `token` 形态的 access token
    //（issue #58 诊断，extract_access_token / wb_common::creds_of 的候选键均含
    // "token"）。主 walk 的 access 匹配集不含裸键（防壳内语义无关的私有 token
    // 字段被误改写），但壳模板只有裸键时若无此兜底：主 walk 不命中 → 补写块插入
    // 新 accessToken → 旧裸键 token 残留且过期时间指向新 token，三者共存，最坏
    // 导致客户端读到旧 token、切换无效。仅当整树未命中任何 access 键且凭证非空时
    // 二次遍历改写第一个标量 token 键（大小写不敏感）并置 hits.access = true，
    // 阻止补写块重复插 accessToken；壳内同时存在 accessToken 与私有 token 字段时
    // 不触发（主 walk 已命中），私有字段零接触——兼顾「私有字段不碰」与「裸键
    // 身份位必须改写」两个目标
    if !hits.access && !creds.access_token.is_empty() {
        fn walk_bare_token(j: &mut serde_json::Value, creds: &Creds, hit: &mut bool) {
            if *hit {
                return;
            }
            match j {
                serde_json::Value::Object(map) => {
                    for (k, v) in map.iter_mut() {
                        let scalar = v.is_string() || v.is_null() || v.is_number();
                        if k.eq_ignore_ascii_case("token") && scalar {
                            *v = json!(creds.access_token);
                            *hit = true;
                            return;
                        }
                        walk_bare_token(v, creds, hit);
                        if *hit {
                            return;
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    for v in items.iter_mut() {
                        walk_bare_token(v, creds, hit);
                        if *hit {
                            return;
                        }
                    }
                }
                _ => {}
            }
        }
        let mut bare_hit = false;
        walk_bare_token(j, creds, &mut bare_hit);
        hits.access = bare_hit;
    }
    hits
}

/// 用凭证副本合成最小 authfile 快照（issue #78 方案 A 核心步骤）。
/// 壳模板优先取 live auth 文件（保留客户端私有字段与真实结构），无 live 文件
/// （首次使用/从未登录）时用默认最小壳。返回 Some(真实 uid) = 合成成功；
/// None = 无法合成（凭证缺失 / 槽位已存在——后者绝不覆盖，防污染）。
pub fn synthesize_auth_snapshot(
    sess: &Session,
    slot: &str,
    creds: &Creds,
    sink: &dyn ProgressSink,
) -> Option<String> {
    if creds.uid.is_empty() || creds.access_token.is_empty() {
        sink.step("bootstrap", StepStatus::Warn, "凭证缺失（uid 或 access_token 为空），无法合成");
        return None;
    }
    let dest = sess.prof.profiles_dir.join(slot);
    if dest.exists() {
        // 合成只发生在「该账号从无快照」场景；槽位已在 = 历史快照存在（可能污染），
        // 绝不覆盖，交由正常切换/守卫链路处理
        sink.step("bootstrap", StepStatus::Warn, &format!("槽位 {slot} 已存在快照，跳过合成"));
        return None;
    }
    // 壳模板：live auth 文件优先（解析失败/非对象回退默认壳）
    let mut shell: serde_json::Value = std::fs::read_to_string(&sess.auth_file)
        .ok()
        .and_then(|raw| serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| json!({"account": {}, "auth": {}}));
    let hits = rewrite_identity_keys(&mut shell, &creds);

    // 壳缺失键位补写（默认壳/结构未知壳）：uid 按 auth_file_uid 四键兼容保证可读，
    // 凭证字段按 camelCase 惯例（与 token store / 实测 auth 文件形态一致）补齐
    if let Some(obj) = shell.as_object_mut() {
        if !hits.uid {
            obj.insert("uid".into(), json!(creds.uid));
            let acc = obj.entry("account").or_insert(json!({}));
            if let Some(a) = acc.as_object_mut() {
                a.insert("uid".into(), json!(creds.uid));
                if !creds.nickname.is_empty() {
                    a.insert("nickname".into(), json!(creds.nickname));
                }
                if !creds.edition.is_empty() {
                    a.insert("editionType".into(), json!(creds.edition));
                }
            }
        }
        if !hits.access || !hits.refresh || !hits.expires || !hits.refresh_expires {
            let auth = obj.entry("auth").or_insert(json!({}));
            if let Some(a) = auth.as_object_mut() {
                if !hits.access && !creds.access_token.is_empty() {
                    a.insert("accessToken".into(), json!(creds.access_token));
                }
                if !hits.refresh && !creds.refresh_token.is_empty() {
                    a.insert("refreshToken".into(), json!(creds.refresh_token));
                }
                if !hits.expires {
                    if let Some(ms) = creds.expires_at_ms {
                        a.insert("expiresAtMs".into(), json!(ms));
                    }
                }
                if !hits.refresh_expires {
                    if let Some(ms) = creds.refresh_expires_at_ms {
                        a.insert("refreshExpiresAtMs".into(), json!(ms));
                    }
                }
            }
        }
        if !creds.domain.is_empty() {
            // 壳内已有 domain 时 replace 已改写为新值，此处同值重插无副作用
            obj.insert("domain".into(), json!(creds.domain));
        }
    }
    // 自检：合成结果必须能被 auth_file_uid 读出身份（四键兼容），否则客户端与
    // 工具侧校验都无据可依，宁可不合成
    let uid_written = auth_file_uid_value(&shell);
    if uid_written.as_deref() != Some(creds.uid.as_str()) {
        sink.step(
            "bootstrap",
            StepStatus::Warn,
            "合成结果无法解析出目标 uid（壳结构不识别），已放弃合成",
        );
        return None;
    }

    // 落槽：仅 L1 auth 文件 + meta（L2/L3 属体验增强，由 confirm 后的完整备份补齐）；
    // 序列化失败绝不落空文件（空 auth 文件会被客户端视为损坏，宁可不合成）
    let body = match serde_json::to_string(&shell) {
        Ok(s) => s,
        Err(e) => {
            sink.step("bootstrap", StepStatus::Warn, &format!("合成快照序列化失败: {e}"));
            return None;
        }
    };
    // 合成 auth 快照含明文 token：原子落盘且 unix 创建即 0600——普通 fs::write 以
    // umask 默认 0644 落盘，macOS 多用户机上其他用户在落盘窗口内可读明文凭证
    if let Err(e) = std::fs::create_dir_all(dest.join("auth"))
        .map_err(|e| e.to_string())
        .and_then(|()| {
            write_private_file_atomic(
                &dest.join("auth").join(slot_auth_name(sess)),
                body.as_bytes(),
            )
            .map_err(|e| e.to_string())
        })
    {
        // 写入失败清理（审查补充）：create_dir_all 已把空 dest 留在槽位，不清理会被
        // 下次合成的 dest.exists() 永久拒绝。remove_dir 仅在目录为空时成功，不会误删
        // 含历史快照的槽位；auth 子目录一并尝试（先删空 auth 再删空 dest）
        let _ = std::fs::remove_dir(dest.join("auth"));
        let _ = std::fs::remove_dir(&dest);
        sink.step("bootstrap", StepStatus::Warn, &format!("合成快照写入失败: {e}"));
        return None;
    }
    let meta = json!({
        "schemaVersion": 1,
        "layout": "authfile",
        "app": sess.prof.app_name,
        "uid": creds.uid,
        "savedAt": crate::fs_utils::now_ts(),
        "savedAtMs": chrono::Utc::now().timestamp_millis(),
        "bootstrap": true,
    });
    if let Err(e) =
        std::fs::write(dest.join("meta.json"), serde_json::to_string(&meta).unwrap_or_default())
    {
        // meta 缺失不阻塞合成结果：confirm 期望 uid 回退会话暂存 bootstrap_uid
        //（与 meta 的 uid 同源），后续完整备份会重写 meta
        sink.step("bootstrap", StepStatus::Warn, &format!("meta.json 写入失败: {e}"));
    }
    sink.step(
        "bootstrap",
        StepStatus::Ok,
        &format!("已用凭证副本合成账号 {slot} 的最小登录态快照（仅 auth 文件）"),
    );
    Some(creds.uid.clone())
}

/// 敏感文件原子落盘（unix 创建即 0600）：同目录唯一 tmp（pid+序号后缀，防同槽位
/// 并发合成互踩）以 mode(0o600) 创建——消除「先以 umask 0644 落盘再 set_permissions
/// 收紧」的明文竞窗；sync_all + rename 原子替换，失败路径 best-effort 清理 tmp
///（进程被硬杀仍可能残留 0600 明文 tmp，属可接受兜底）。用于合成 auth 快照等
/// 含明文 token 的落盘。
fn write_private_file_atomic(path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(&format!(
        ".tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let tmp = std::path::PathBuf::from(tmp_name);
    let result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        // 失败路径 best-effort 清理：避免明文 token 残留磁盘（unix 下 tmp 本身 0600）
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// auth 文件权限收敛 0o600（unix；Windows 走 ACL 继承体系无需处理）：fs::copy 会
/// 继承源文件权限位，客户端创建的明文 token auth 文件权限不受本工具控制——备份
/// 快照与恢复回写后的 live 文件可能外放，故备份落盘后、恢复回写后各收口一次，
/// 与 write_private_file_atomic 同口径。失败不阻断主流程（切换/恢复语义已完成）
#[cfg(unix)]
fn harden_auth_mode(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

/// 槽位是否带合成标记（meta.json `"bootstrap": true`，合成落槽时写入）。
/// 完整快照升级门控 `sess.bootstrap_done` 仅当次 run_action 会话有效；合成后切换
/// 未走完（进程退出 / 切换失败重试）时，下次会话切到同槽（槽位已存在，不再合成）
/// 成功确认也要能触发升级——以槽位持久化标记补判。backup_authfile 重写 meta 时
/// 不带该键，升级后标记自然清除。
pub fn slot_marked_bootstrap(sess: &Session, slot: &str) -> bool {
    std::fs::read_to_string(sess.prof.profiles_dir.join(slot).join("meta.json"))
        .ok()
        .and_then(|raw| {
            serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')).ok()
        })
        .and_then(|m| m.get("bootstrap").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// 读取 authfile 槽位 meta.json 的（快照保存时间 ms, 最近一次身份不符/回退 ms,
/// 最近一次确认超时 ms）。旧快照只有 `savedAt`（本地时间字符串）→ 宽松解析回填；
/// 损坏/缺失返回 (None, None, None)。
pub(crate) fn read_slot_snapshot_meta(
    profiles_dir: &std::path::Path,
    slot: &str,
) -> (Option<i64>, Option<i64>, Option<i64>) {
    let path = profiles_dir.join(slot).join("meta.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (None, None, None);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) else {
        return (None, None, None);
    };
    let saved_ms = v
        .get("savedAtMs")
        .and_then(|x| x.as_i64())
        .or_else(|| {
            v.get("savedAt")
                .and_then(|x| x.as_str())
                .and_then(crate::fs_utils::parse_ts_loose)
                .map(|s| s * 1000)
        });
    (
        saved_ms,
        v.get("verifyFailedAtMs").and_then(|x| x.as_i64()),
        v.get("verifyTimeoutAtMs").and_then(|x| x.as_i64()),
    )
}

/// 标记「切换到该账号时客户端未确认登录（身份不符/回退）」。只读改写槽位 meta.json；
/// 槽位不存在时静默跳过。
pub(crate) fn mark_snapshot_verify_failed(profiles_dir: &std::path::Path, slot: &str) {
    mark_slot_key(profiles_dir, slot, "verifyFailedAtMs");
}

/// 标记「切换后确认登录超时」（确定性不如身份不符：慢启动/NEED_REFRESH 也可能超时）。
/// 与 verifyFailedAtMs 分开落盘，前端据此用黄标而非红标，减少慢启动误报。
pub(crate) fn mark_snapshot_timeout(profiles_dir: &std::path::Path, slot: &str) {
    mark_slot_key(profiles_dir, slot, "verifyTimeoutAtMs");
}

fn mark_slot_key(profiles_dir: &std::path::Path, slot: &str, key: &str) {
    let path = profiles_dir.join(slot).join("meta.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) else {
        return;
    };
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    // 最新一次复核结果覆盖旧标记：超时可把历史红标降级为黄标，反之亦然，
    // 避免上一轮的标记在下一轮已重新切换后永久残留
    let other = if key == "verifyFailedAtMs" {
        "verifyTimeoutAtMs"
    } else {
        "verifyFailedAtMs"
    };
    obj.remove(other);
    obj.insert(
        key.into(),
        serde_json::json!(chrono::Utc::now().timestamp_millis()),
    );
    let _ = crate::fs_utils::write_text_atomic(&path, &v.to_string());
}

/// 确认成功后的 meta 自愈（2026-11-10 加固）：槽位 meta.json 的 uid 与确认身份
/// 不一致（历史污染：WorkBuddy auth uid 误写入 CB 槽位）时改写为确认身份，其余
/// 字段原样保留；uid 已一致则不动，meta 缺失/损坏跳过（合成升级路径会全量重写）。
/// 失败静默——meta 修正不改变确认语义。
fn heal_slot_meta_uid(profiles_dir: &std::path::Path, slot: &str, uid: &str) {
    let path = profiles_dir.join(slot).join("meta.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut v) =
        serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
    else {
        return;
    };
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    if obj.get("uid").and_then(|x| x.as_str()) == Some(uid) {
        return;
    }
    obj.insert("uid".into(), serde_json::json!(uid));
    let _ = crate::fs_utils::write_text_atomic(&path, &v.to_string());
}

/// 清除切换验证标记（身份不符 / 超时均清；确认登录成功或重新保存快照时）。
pub(crate) fn clear_snapshot_verify_failed(profiles_dir: &std::path::Path, slot: &str) {
    let path = profiles_dir.join(slot).join("meta.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) else {
        return;
    };
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    let removed = obj.remove("verifyFailedAtMs").is_some()
        | obj.remove("verifyTimeoutAtMs").is_some();
    if removed {
        let _ = crate::fs_utils::write_text_atomic(&path, &v.to_string());
    }
}

/// 客户端「登出标记」路径：`{auth_file}.logged-out`（客户端登出时写入，启动时据此
/// 忽略已存登录态）。用 OsString 拼接，避免 display() 对非 UTF-8 路径 lossy。
fn logout_marker_path(auth_file: &Path) -> PathBuf {
    let mut p = auth_file.as_os_str().to_os_string();
    p.push(".logged-out");
    PathBuf::from(p)
}

/// 删除登出标记；返回 true = 确实删除了（供日志用）
fn clear_logout_marker(auth_file: &Path) -> bool {
    let marker = logout_marker_path(auth_file);
    if marker.exists() && std::fs::remove_file(&marker).is_ok() {
        return true;
    }
    false
}

/// 切换确认结果（PS 返回 'ok'/'timeout'）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerifyResult {
    Ok,
    Timeout,
    /// 信号④（仅 CodeBuddy）：客户端启动后 live 身份（storage.json genie.userId）
    /// 重写为非目标账号——vscdb mtime 只是「动过登录库」的因果信号，防不了
    /// 「会话回退到旧账号」的假阳性（switcher.log 实测：恢复 A 后 verify 报 OK，
    /// 45 秒后 live 身份仍是旧账号 B，守卫正确跳过槽位回写但用户拿到假「切换成功」）
    Reverted,
}

/// WorkBuddy 系慢启动适配（2026-12-27 实测）：5.13.x 为 stub 启动器布局
///（WorkBuddyCN\WorkBuddy.exe → versions\<版本>\WorkBuddy-app.exe），从 spawn 到
/// 联网接受恢复的登录态并重写 skeleton 实测 60~120 秒——固定 30 秒确认窗口结构性
/// 超时（switcher.log 三次切换全超时，客户端最终均自行登入目标账号，无需人工重登）。
/// 对策：确认窗口对 WorkBuddy 系延长至 120 秒（覆盖慢启动 + 30 秒人工登录窗口），
/// 并加进程门控——90 秒仍无客户端进程则提前退出并归因「未启动」，避免启动失败空等。
const WB_SLOW_BOOT_CONFIRM_SECS: u64 = 120;
const WB_PROCESS_GATE_SECS: u64 = 90;

/// WorkBuddy 系（含国际 AI 端，同为 stub 启动器布局）慢启动判定：
/// 确认窗口延长 + 进程门控仅对这两端启用，CodeBuddy 系维持 30 秒不变
fn wb_slow_boot(app_name: &str) -> bool {
    matches!(app_name, "WorkBuddy" | "WorkBuddy AI")
}

/// authfile 切换后轮询确认（F-02 验收项，超时 30s / 2s 间隔，PS 1156-1243 对译）。
/// 三信号，命中任一即确认：
///   ①数据目录 skeleton 登录快照 uid（仅 WorkBuddy 有，CodeBuddy 无）；
///   ②共享 auth 文件 uid —— 客户端启动后若接受恢复的登录会保持/重写目标 uid；
///     若被残留进程回写会退回旧 uid（实测切换"不生效"的形态），同样能被观测到；
///   ③vscdb mtime 因果信号（F2-3，仅 CodeBuddy）——CodeBuddy 登录真源在自身
///     vscdb、实测从不回写 auth 文件，信号②恒不触发导致 verify 恒超时告警。
///     改以客户端启动后实际重写自身登录库（state.vscdb mtime 偏离恢复锚点）计为
///     已接受恢复的登录态。
/// ②需连续两次轮询（间隔 2 秒）均命中才算确认，排除恢复刚落盘时的瞬时匹配；
/// 无 skeleton 的应用额外要求 mtime 偏离恢复落盘锚点——防恢复内容原样躺着的假阳性
///（实测 4 秒即"确认成功"而客户端根本未接受登录）。
/// fail-open：超时仅警告不判失败（快照已恢复、客户端已启动）。
/// 30 秒窗口是**故意保留**的：切换失败需要人工登录时，用户有 30 秒在客户端里登录，
/// 一旦登录成功信号①（快照 uid）立刻命中即确认。做得快的前提是「成功能立刻看见」，
/// 不是把窗口缩短——缩短会让「需要人工登录」的场景来不及确认。
/// **2026-12-27 慢启动适配**：WorkBuddy 系 stub 布局实测 60~120 秒才重写 skeleton，
/// 固定 30 秒结构性超时——确认窗口延长至 [`WB_SLOW_BOOT_CONFIRM_SECS`] 并加
/// [`WB_PROCESS_GATE_SECS`] 进程门控（见常量注释）；CodeBuddy 系维持 30 秒不变。
/// skeleton 登录快照 → 当前登录 uid。
/// 现版本客户端结构：`{"primary":{"uid":"…","nickname":"…","savedAt":…}}`；
/// 旧结构把 uid 放顶层 / `account.uid` / `accountId`。
/// **2026-10-30 修复**：旧实现只读后三者，现版本一个都读不到 → 信号①恒不命中；
/// 而信号②要求客户端重写 auth 文件，实测客户端从不回写（auth mtime 停在旧日期），
/// 于是 WorkBuddy 切换「实际成功」也必然走到 30 秒超时。`primary` 优先、旧键兜底。
/// **2026-12-13（issue #267）**：verify 侧另见 [`verify_snapshot_uid`]（深度兜底，唯一
/// 命中才采纳）兼容客户端再次漂移快照结构；本函数保持严格键序——备份链路不得采用
/// 猜测值，防非登录语义深键污染槽位身份。
fn snapshot_uid_of(j: &serde_json::Value) -> Option<String> {
    snapshot_field(j, "uid", &["uid", "accountId"])
}

/// verify 专用（issue #267）：严格键序取不到时再走**深度兜底猜测**。仅用于
/// confirm_switch_inner 信号①与超时证据行——备份链路（live_login_uid→backup_authfile）
/// 保持 [`snapshot_uid_of`] 严格语义：唯一深键未必是登录身份（租户 id/设备 id 等），
/// 猜测值污染槽位守卫/L2 前缀匹配/meta.uid 的代价，比 verify 多等一个 30 秒窗口更高。
fn verify_snapshot_uid(j: &serde_json::Value) -> Option<String> {
    snapshot_uid_of(j).or_else(|| deep_uid_of(j))
}

/// 深度优先收集键名为 uid/userId/accountId 的字符串值及其键路径（按值去重，保留
/// 首个路径）：[`deep_uid_of`] 消费唯一性判定；verify 超时证据行消费键路径供人工
/// 核对——嵌套漂移是多值歧义的主形态，只报顶层键不够定位（issue #267）。
fn deep_uid_hits(j: &serde_json::Value) -> Vec<(String, String)> {
    const UID_KEYS: [&str; 3] = ["uid", "userId", "accountId"];
    fn walk(v: &serde_json::Value, path: &str, hits: &mut Vec<(String, String)>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, val) in map {
                    let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                    if UID_KEYS.iter().any(|key| key.eq_ignore_ascii_case(k)) {
                        if let Some(s) = val.as_str() {
                            let s = s.trim();
                            if !s.is_empty() && !hits.iter().any(|(_, h)| h == s) {
                                hits.push((p.clone(), s.to_string()));
                            }
                        }
                    }
                    walk(val, &p, hits);
                }
            }
            // 数组元素路径拼 [i] 索引：多值歧义时键路径才能唯一定位到具体元素
            serde_json::Value::Array(items) => items.iter().enumerate().for_each(|(i, it)| {
                let ip = format!("{path}[{i}]");
                walk(it, &ip, hits);
            }),
            _ => {}
        }
    }
    let mut hits = Vec::new();
    walk(j, "", &mut hits);
    hits
}

/// 结构漂移兜底（issue #267）：仅当命中值**唯一**时采纳——出现多个不同值
/// 说明存在非登录语义的同名键，宁可不猜，由 verify 超时证据行输出键路径供人工核对。
fn deep_uid_of(j: &serde_json::Value) -> Option<String> {
    let mut hits = deep_uid_hits(j);
    if hits.len() == 1 {
        Some(hits.pop().unwrap_or_default().1)
    } else {
        None
    }
}

/// 登录快照字段取值（`primary` 优先，旧平铺键兜底）。
/// `pub(crate)`：账号列表/环境检测（commands/workbuddy/accounts.rs）复用同一份解析，
/// 避免两处各写一套键序而漂移。
pub(crate) fn snapshot_field(
    j: &serde_json::Value,
    key: &str,
    legacy: &[&str],
) -> Option<String> {
    j.get("primary")
        .and_then(|p| p.get(key))
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            crate::fs_utils::dig(j, legacy)
                .and_then(serde_json::Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

pub fn confirm_switch(
    sess: &Session,
    slot: &str,
    sink: &dyn ProgressSink,
    launched_at: std::time::SystemTime,
) -> VerifyResult {
    let result = confirm_switch_inner(sess, slot, sink, launched_at);
    // 账号列表快照徽标数据源：身份不符/回退 → 红（verifyFailedAtMs）；超时 →
    // 黄（verifyTimeoutAtMs，fail-open 语义下慢启动也会超时，不与身份不符同判）；
    // 确认成功 → 两类标记都清除
    match result {
        VerifyResult::Ok => clear_snapshot_verify_failed(&sess.prof.profiles_dir, slot),
        VerifyResult::Reverted => mark_snapshot_verify_failed(&sess.prof.profiles_dir, slot),
        VerifyResult::Timeout => mark_snapshot_timeout(&sess.prof.profiles_dir, slot),
    }
    result
}

/// 切换后轮询确认（真正的实现，见上方注释）。
fn confirm_switch_inner(
    sess: &Session,
    slot: &str,
    sink: &dyn ProgressSink,
    launched_at: std::time::SystemTime,
) -> VerifyResult {
    let auth_file = &sess.auth_file;
    let snap_file = sess.prof.data_dir.join("storage").join("skeleton").join("account-snapshot.json");
    let meta_file = sess.prof.profiles_dir.join(slot).join("meta.json");
    // 期望 uid 回退链：CodeBuddy 系优先取**槽内** vscdb/storage.json 的 genie.userId
    //（恢复会把它原样拷进 live，是「恢复后应当登录谁」的权威答案；历史槽位 meta.uid
    // 曾被 WorkBuddy 共享 auth 文件的 uid 污染，用 meta 会误判「回退到其他账号」）
    // → meta.json → 槽内 auth 快照 uid（仅 WorkBuddy 系，issue #267 补强：meta.json
    // 缺失/uid 为 null 时旧链直接跌落 slot 名 wb-<hash>（池 id ≠ uuid 真实 uid），
    // 三信号确认恒不命中、切换必然 30s 超时——槽内 auth 快照就是恢复时回写 live 的
    // 内容，其 uid 即目标账号真实 uuid）→ 会话暂存 bootstrap_uid（合成快照真实 uid，
    // 与 meta 同源；meta.json 写失败不阻塞合成时的回退依据）→ slot 名（仅作最后
    // 兜底——回退到它仍会让三信号确认恒不命中）。expect_src 记录实际命中层级，
    // verify 超时证据行（issue #267）据此直接归因。
    // 初始值不可达：回退链各层命中即覆写，末位 slot 兜底保证恒有值（防御占位）
    let mut expect_src = "";
    let mut expect_uid: Option<String> =
        if matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI") {
            let raw = crate::fs_utils::read_json::<serde_json::Value>(
                &sess.prof.profiles_dir.join(slot).join("vscdb").join("storage.json"),
            );
            crate::fs_utils::dig(&raw, &["genie.userId"])
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        } else {
            None
        };
    if expect_uid.is_some() {
        expect_src = "槽内 vscdb genie.userId";
    }
    if expect_uid.is_none() {
        expect_uid = std::fs::read_to_string(&meta_file)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')).ok())
            .and_then(|m| {
                m.get("uid")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        if expect_uid.is_some() {
            expect_src = "槽位 meta.json";
        }
    }
    if expect_uid.is_none() && !matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI") {
        // CodeBuddy 系不消费共享 auth 文件（槽内 auth 快照属 WorkBuddy 登录），
        // 用它会误指他端账号——沿用 genie.userId fail-closed 语义，不参与兜底
        expect_uid = auth_file_uid(
            &sess
                .prof
                .profiles_dir
                .join(slot)
                .join("auth")
                .join(slot_auth_name(sess)),
        );
        if expect_uid.is_some() {
            expect_src = "槽内 auth 快照";
        }
    }
    if expect_uid.is_none() {
        expect_uid = sess.bootstrap_uid.clone();
        if expect_uid.is_some() {
            expect_src = "会话 bootstrap_uid";
        }
    }
    if expect_uid.is_none() {
        expect_uid = Some(slot.to_string());
        expect_src = "slot 名（池 id，非真实 uid——三信号确认恒不命中）";
    }
    let expect_uid = expect_uid.unwrap_or_default();
    let has_snap_dir = snap_file.parent().map(|p| p.exists()).unwrap_or(false);
    // F2-4 端隔离：CodeBuddy 恢复不再回写共享 auth 文件（该文件属 WorkBuddy 登录
    // 驱动源），信号②对其恒无意义且会误报「疑似被其他进程回写」——仅 WorkBuddy 检查
    let check_auth = !matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI");

    // F1-2 因果信号锚点：记录"恢复落盘后"的 auth 文件 mtime
    let restore_mtime = std::fs::metadata(&auth_file).and_then(|m| m.modified()).ok();
    // 信号③锚点（仅 CodeBuddy）：恢复落盘后的 vscdb mtime。仅在快照确实包含 vscdb
    // 登录真源（本次恢复覆盖了它）时启用——旧版快照（无 vscdb 槽）只恢复了 auth 文件，
    // 登录真源未变，客户端启动正常写 vscdb 也会翻动 mtime，贸然启用会假阳性确认。
    let slot_has_vscdb = matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI")
        && sess
            .prof
            .profiles_dir
            .join(slot)
            .join("vscdb")
            .join("state.vscdb")
            .exists();
    let vscdb_file = match (slot_has_vscdb, &sess.prof.cb_global_storage_dir) {
        (true, Some(gs)) => Some(gs.join("state.vscdb")),
        _ => None,
    };
    let vscdb_mtime = vscdb_file
        .as_deref()
        .and_then(|f| std::fs::metadata(f).ok())
        .and_then(|m| m.modified().ok());

    // 慢启动适配（2026-12-27）：WorkBuddy 系 stub 启动链实测 60~120 秒才重写
    // skeleton，确认窗口延长至 WB_SLOW_BOOT_CONFIRM_SECS；CodeBuddy 系维持 30 秒
    let slow_boot = wb_slow_boot(sess.prof.app_name);
    let window_secs = if slow_boot {
        WB_SLOW_BOOT_CONFIRM_SECS
    } else {
        30
    };

    if !has_snap_dir {
        sink.step(
            "verify",
            StepStatus::Info,
            &format!(
                "{} 数据目录无登录快照（storage\\skeleton 不存在），改以客户端实际重写信号确认（auth 重写或 vscdb 更新，静默不动不算确认）",
                sess.prof.app_name
            ),
        );
    } else {
        sink.step(
            "verify",
            StepStatus::Running,
            &format!("等待客户端刷新登录快照（最长 {window_secs} 秒）…"),
        );
    }

    let started = Instant::now();
    let deadline = started + Duration::from_secs(window_secs);
    let mut auth_hits = 0usize;
    let mut revert_warned = false;
    // 进程门控（慢启动适配）：stub 启动链失败（主进程始终未出现）时提前退出归因，
    // 避免空等满窗口；主进程一旦出现过即视为启动链走通，后续只认登录信号
    let mut proc_ever_seen = !slow_boot;
    let mut proc_gate_failed = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(2));
        if slow_boot && !proc_ever_seen {
            if !super::proc::list_procs(&sess.prof).is_empty() {
                proc_ever_seen = true;
            } else if started.elapsed() >= Duration::from_secs(WB_PROCESS_GATE_SECS) {
                proc_gate_failed = true;
                break;
            }
        }
        // 会话已死优先于一切「已重写」信号（2026-10-30 实测）：客户端启动后若因 401
        // 自行登出，同样会写 vscdb / auth 文件——不先判死，登出就会被当成切换成功
        //（橡皮3 槽位因此被回写成未登录态）。
        // 仅 CodeBuddy 提前判：它的日志按启动分目录、无跨会话污染；WorkBuddy 主线程
        // 日志跨启动累积（同一文件），启动初期尾部可能仍是上一次运行的内容，提前判
        // 有误报风险——WorkBuddy 仍由 `.logged-out` 标记（早判）+ 超时归因（晚判）覆盖。
        let check_dead_early = matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI");
        if check_dead_early && client_log_says_session_dead(&sess.prof.data_dir, Some(launched_at)) {
            sink.step(
                "verify",
                StepStatus::Warn,
                &format!(
                    "客户端本次启动已自行登出（登录会话被服务端注销）：恢复的登录态不可用，\
                     请重新登录 {} 后「保存当前登录态」（刷新凭证无效）",
                    sess.prof.app_name
                ),
            );
            return VerifyResult::Reverted;
        }
        // 信号②：共享 auth 文件 uid（仅 WorkBuddy；连续两次命中才确认）
        let auth_uid = if check_auth { auth_file_uid(&auth_file) } else { None };
        let mut auth_rewritten = true;
        if !has_snap_dir || check_auth {
            // 2026-10-30 实测修正：auth 文件就是我们刚复制进去的副本，uid 必然等于目标，
            // 「连续两次命中」会立刻成立（4 秒假成功 → 客户端其实没登录）。故 WorkBuddy
            // 系一律要求客户端确实重写过该文件（mtime 偏离恢复锚点），不再只在无 skeleton
            // 时要求。
            auth_rewritten = std::fs::metadata(&auth_file)
                .and_then(|m| m.modified())
                .ok()
                .map(|t| Some(t) != restore_mtime)
                .unwrap_or(false);
        }
        // 登出标记重新出现 = 客户端拒绝恢复的登录态并主动登出（多半是服务端会话已注销）。
        // 恢复阶段已无条件清除该标记，此处再出现即客户端自己写的，直接判失败不再空等 30 秒。
        if check_auth && logout_marker_path(&auth_file).exists() {
            sink.step(
                "verify",
                StepStatus::Warn,
                "客户端已登出（检测到 .logged-out 标记）：恢复的登录态被拒绝，通常意味着服务端会话已被注销，需要重新登录该账号",
            );
            return VerifyResult::Reverted;
        }
        // 信号③（仅 CodeBuddy）：客户端启动后重写自身登录库（vscdb mtime 偏离恢复锚点）
        let vscdb_rewritten = match (vscdb_file.as_deref(), vscdb_mtime) {
            (Some(f), Some(anchor)) => std::fs::metadata(f)
                .and_then(|m| m.modified())
                .map(|t| t != anchor)
                .unwrap_or(false),
            _ => false,
        };

        if vscdb_rewritten
            || (auth_uid
                .as_deref()
                .map(|u| u == expect_uid)
                .unwrap_or(false)
                && auth_rewritten)
        {
            auth_hits += 1;
            if auth_hits >= 2 {
                return confirm_ok(sess, slot, &expect_uid, sink);
            }
        } else {
            auth_hits = 0;
            // 只在「uid 确实与目标不同」时告警：uid 相同但客户端尚未重写文件属于
            // 等待期（信号①会先确认），此前无条件告警会打出「与目标不一致」的假消息
            if check_auth
                && auth_uid.as_deref().is_some_and(|u| u != expect_uid)
                && !revert_warned
            {
                revert_warned = true;
                let short: String = auth_uid
                    .as_deref()
                    .unwrap_or_default()
                    .split('-')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                sink.step(
                    "verify",
                    StepStatus::Warn,
                    &format!(
                        "检测到 auth 文件 uid={short}… 与目标不一致（疑似被其他进程回写），持续观察中"
                    ),
                );
            }
        }
        // 信号①：skeleton 登录快照（数据目录存在才检查）
        if has_snap_dir && snap_file.exists() {
            if let Ok(raw) = std::fs::read_to_string(&snap_file) {
                if let Ok(j) = serde_json::from_str::<serde_json::Value>(
                    raw.trim_start_matches('\u{feff}'),
                ) {
                    if verify_snapshot_uid(&j).as_deref() == Some(expect_uid.as_str()) {
                        // 2026-12-28 真机实测：恢复失效登录态时，客户端会先写一份目标 uid 的
                        // skeleton（07:17:17.381），约 0.3 秒后收到 401 自行登出，删除该快照
                        // 并写 .logged-out。若轮询恰好落在这段窗口内，直接返回成功就是
                        // 「假成功」。此处留一个轮询周期的稳定期再复核一次。
                        std::thread::sleep(Duration::from_secs(2));
                        if check_auth && logout_marker_path(&auth_file).exists() {
                            sink.step(
                                "verify",
                                StepStatus::Warn,
                                "客户端已登出（检测到 .logged-out 标记）：恢复的登录态被拒绝，通常意味着服务端会话已被注销，需要重新登录该账号",
                            );
                            return VerifyResult::Reverted;
                        }
                        let still_target = std::fs::read_to_string(&snap_file)
                            .ok()
                            .and_then(|raw| {
                                serde_json::from_str::<serde_json::Value>(
                                    raw.trim_start_matches('\u{feff}'),
                                )
                                .ok()
                            })
                            .and_then(|j| verify_snapshot_uid(&j))
                            .as_deref()
                            == Some(expect_uid.as_str());
                        if still_target {
                            return confirm_ok(sess, slot, &expect_uid, sink);
                        }
                    }
                }
            }
        }
    }
    // 进程门控失败归因（慢启动适配）：90 秒内 stub→主进程链始终未出现，多为客户端
    // 未安装/启动失败——如实归因，不再按「未确认登录身份」误导用户重登
    if proc_gate_failed {
        sink.step(
            "verify",
            StepStatus::Warn,
            &format!(
                "{} 秒内未检测到 {} 客户端进程（stub 启动链可能未走通）：请确认客户端能否手动启动；\
                 本次恢复的登录态已落盘，客户端启动并联网后会自动登入",
                WB_PROCESS_GATE_SECS,
                sess.prof.app_name
            ),
        );
    } else if !has_snap_dir {
        // 快照含 vscdb（登录真源已恢复）时以"客户端是否重写登录数据"为判据；
        // 旧快照（无 vscdb）登录真源未变，超时则大概率未生效。
        if slot_has_vscdb {
            sink.step(
                "verify",
                StepStatus::Warn,
                &format!(
                    "{window_secs} 秒内未观察到 {} 客户端重写登录数据（auth 文件与 vscdb 均无更新——客户端可能未启动或未接受恢复的登录态），请打开客户端核实登录身份",
                    sess.prof.app_name
                ),
            );
        } else {
            sink.step(
                "verify",
                StepStatus::Warn,
                &format!(
                    "{window_secs} 秒内未观察到 {} 客户端重写 auth 文件为目标账号——切换很可能未生效（该客户端登录态不由 auth 文件驱动），请打开客户端核实；若未登录，请手动登录后「保存当前登录态」升级快照",
                    sess.prof.app_name
                ),
            );
        }
    } else if slow_boot {
        sink.step(
            "verify",
            StepStatus::Warn,
            &format!(
                "{window_secs} 秒内未确认到目标 uid（客户端已启动，但新版客户端启动链较慢，登录可能在确认结束后才完成）：\
                 请先核实客户端当前账号——若客户端已登入目标账号即切换成功，通常无需重新登录"
            ),
        );
    } else {
        sink.step(
            "verify",
            StepStatus::Warn,
            &format!("{window_secs} 秒内未确认到目标 uid（客户端可能未启动/未联网），请打开客户端核实"),
        );
    }
    // 超时归因证据（issue #267）：如实落盘本轮轮询观测到的信号状态——一次运行即可
    // 区分「客户端结构漂移（skeleton 解析不到 uid，顶层键已变）」「客户端未接受恢复的
    // 登录态（auth/skeleton 全无更新，停在登录页）」「期望 uid 链兜底失真（落到 slot 名）」
    // 三类根因；放负责人性提示之后，不打断既有指引文案
    {
        let mut ev = format!("verify 超时观测：期望 uid={expect_uid}（来源：{expect_src}）");
        match std::fs::read_to_string(&snap_file) {
            Ok(raw) => match serde_json::from_str::<serde_json::Value>(
                raw.trim_start_matches('\u{feff}'),
            ) {
                Ok(j) => {
                    // 区分「严格键序命中」与「深度兜底猜测」：猜测值未必是登录身份，
                    // 不得以同等置信度指控「客户端已回退」（审查修复 2026-12-14）
                    let strict_uid = snapshot_uid_of(&j);
                    let from_deep = strict_uid.is_none();
                    match strict_uid.or_else(|| deep_uid_of(&j)) {
                        Some(u) => {
                            let src = if from_deep {
                                "（深度兜底猜测，未必是登录身份）"
                            } else {
                                ""
                            };
                            ev.push_str(&format!(
                                "；skeleton 快照解析 uid={u}{src}（与期望{}）",
                                if u == expect_uid {
                                    "一致"
                                } else {
                                    "不一致——客户端可能已回退到其他账号"
                                }
                            ));
                        }
                        None => {
                            let hits = deep_uid_hits(&j);
                            if hits.is_empty() && !j.is_object() {
                                // 合法 JSON 但顶层非对象（结构漂移极端形态）：如实报类型，
                                // 不能按对象语义误报「顶层键：<空对象>」
                                let ty = match j {
                                    serde_json::Value::Array(_) => "array",
                                    serde_json::Value::String(_) => "string",
                                    serde_json::Value::Number(_) => "number",
                                    serde_json::Value::Bool(_) => "bool",
                                    _ => "null",
                                };
                                ev.push_str(&format!(
                                    "；skeleton 快照不是 JSON 对象（类型：{ty}），无法按结构解析 uid"
                                ));
                            } else if hits.is_empty() {
                                let mut keys: Vec<String> = j
                                    .as_object()
                                    .map(|m| m.keys().cloned().collect())
                                    .unwrap_or_default();
                                if let Some(p) = j.get("primary").and_then(|p| p.as_object()) {
                                    keys.push(format!(
                                        "primary{{{}}}",
                                        p.keys().cloned().collect::<Vec<_>>().join(",")
                                    ));
                                }
                                ev.push_str(&format!(
                                    "；skeleton 快照存在但解析不到 uid（顶层键：{}）",
                                    if keys.is_empty() {
                                        "<空对象>".to_string()
                                    } else {
                                        keys.join(", ")
                                    }
                                ));
                            } else {
                                // 多值歧义：报出全部命中键路径（而非仅顶层键），人工可直接定位
                                let list = hits
                                    .iter()
                                    .map(|(p, u)| format!("{p}={u}"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                ev.push_str(&format!(
                                    "；skeleton 快照存在但 uid 键不在已知位置，深度命中 {} 处且值不唯一（未采纳）：{list}",
                                    hits.len()
                                ));
                            }
                        }
                    }
                }
                Err(_) => ev.push_str("；skeleton 快照存在但不是合法 JSON"),
            },
            Err(e) if has_snap_dir => {
                // 按 ErrorKind 区分：只有 NotFound 才能定性「客户端未写/已清理」；
                // 占用/权限等错误如实报读取失败，否则归因误导人工排查方向
                if e.kind() == std::io::ErrorKind::NotFound {
                    ev.push_str("；skeleton 快照文件不存在（客户端未写/已清理）");
                } else {
                    ev.push_str(&format!(
                        "；skeleton 快照读取失败（文件可能被客户端占用或权限不足）: {e}"
                    ));
                }
            }
            Err(_) => ev.push_str("；数据目录无 skeleton 快照目录"),
        }
        if check_auth {
            // 「未知」不得定性为「未重写/已重写」：metadata 或恢复锚点任一读取失败
            // 都只能如实报未知（审查修复 2026-12-14，双向失真一并消除）
            let auth_mtime_now = std::fs::metadata(auth_file).and_then(|m| m.modified()).ok();
            let rewritten = match (auth_mtime_now, restore_mtime) {
                (Some(t), Some(anchor)) => {
                    if t != anchor {
                        "已重写过"
                    } else {
                        "未重写过"
                    }
                }
                _ => "重写状态未知（auth mtime 当前值或恢复锚点读取失败）",
            };
            ev.push_str(&format!(
                "；auth 文件 uid={}、客户端{rewritten}",
                auth_file_uid(auth_file).as_deref().unwrap_or("<缺失/解析失败>")
            ));
        } else {
            ev.push_str("；auth 文件不参与 CodeBuddy 确认（登录真源在槽内 vscdb），未检查");
        }
        sink.step("verify", StepStatus::Warn, &ev);
    }
    // 归因（2026-10-30）：客户端日志里出现 invalid_grant / Offline user session /
    // Auth logout marker found → 服务端会话已被注销，本地怎么修都没用，只能重新登录。
    // 判红（而非黄）以免用户反复重试无效切换。
    if client_log_says_session_dead(&sess.prof.data_dir, Some(launched_at)) {
        sink.step(
            "verify",
            StepStatus::Warn,
            &format!(
                "客户端日志显示登录会话已被服务端注销（invalid_grant / 登出标记），恢复的登录态无法使用：\
                 请重新登录 {} 后「保存当前登录态」（刷新凭证无效）",
                sess.prof.app_name
            ),
        );
        return VerifyResult::Reverted;
    }
    VerifyResult::Timeout
}

/// 会话已死的判定标记：任一命中即认为本次启动的登录态已被服务端注销。
/// - WorkBuddy 主线程日志：刷新令牌被拒（invalid_grant）/ 离线会话 / 登出标记；
/// - CodeBuddy 插件日志：会话过期主动登出 / 刷新令牌 401（主进程只写 "Logout started"，
///   真正的判据在插件日志，2026-10-30 实测 橡皮3 即此形态）。
const SESSION_DEAD_MARKERS: [&str; 6] = [
    "invalid_grant",
    "Offline user session",
    "Auth logout marker found",
    "session expired logout triggered",
    "401 code logout",
    "/v2/plugin/auth/token/refresh | Status: 401",
];

/// 读日志尾部（最多 `tail_bytes`，非法 UTF-8 宽松解码）
fn read_log_tail(path: &Path, tail_bytes: usize) -> Option<String> {
    // 只读尾部：confirm 每 2s 轮询一次，全量 read 会在大日志（可上百 MB）上
    // 把 30s 确认窗口的 IO 放大几十倍。seek 到 len-tail 处读即可。
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(tail_bytes as u64);
    use std::io::{Read, Seek, SeekFrom};
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).to_string())
}

/// 递归收集 dir 下最新的 `limit` 个 .log（按 mtime 降序；限深 4）
fn newest_log_files(dir: &Path, limit: usize) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<(std::time::SystemTime, PathBuf)>, depth: usize) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out, depth + 1);
            } else if p.extension().map(|x| x.eq_ignore_ascii_case("log")).unwrap_or(false) {
                if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                    out.push((m, p));
                }
            }
        }
    }
    let mut all = Vec::new();
    walk(dir, &mut all, 0);
    all.sort_by(|a, b| b.0.cmp(&a.0));
    all.into_iter().take(limit).map(|(_, p)| p).collect()
}

/// 本次启动对应的日志文件（只认启动时间之后写过的，避免读到上一次运行的登出记录）：
/// - WorkBuddy：`logs/<日期>/workbuddyMainThread__*.log`（目录按天，文件按启动，不能按目录取最新）；
/// - CodeBuddy：`logs/<YYYYMMDDTHHMMSS>/main.log` + 该会话目录下最新若干插件日志。
fn launch_log_files(logs_root: &Path, not_before: Option<std::time::SystemTime>) -> Vec<PathBuf> {
    let fresh = |m: std::time::SystemTime| not_before.map(|b| m >= b).unwrap_or(true);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut wb_best: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut cb_best: Option<(std::time::SystemTime, PathBuf)> = None;
    let Ok(entries) = std::fs::read_dir(logs_root) else { return out };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        // CodeBuddy 会话目录名：20261030T042344（日期+T+时间）
        let name = e.file_name().to_string_lossy().to_string();
        let is_cb_session = name.len() >= 9
            && name.contains('T')
            && name.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if is_cb_session {
            if let Ok(m) = std::fs::metadata(&p).and_then(|m| m.modified()) {
                if fresh(m) && cb_best.as_ref().map(|(t, _)| m > *t).unwrap_or(true) {
                    cb_best = Some((m, p.clone()));
                }
            }
        }
        let Ok(files) = std::fs::read_dir(&p) else { continue };
        for f in files.flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            if !fname.starts_with("workbuddyMainThread") {
                continue;
            }
            let Ok(m) = f.metadata().and_then(|m| m.modified()) else { continue };
            if fresh(m) && wb_best.as_ref().map(|(t, _)| m > *t).unwrap_or(true) {
                wb_best = Some((m, f.path()));
            }
        }
    }
    if let Some((_, p)) = wb_best {
        out.push(p);
    }
    if let Some((_, dir)) = cb_best {
        let main = dir.join("main.log");
        if main.is_file() {
            out.push(main);
        }
        for p in newest_log_files(&dir, 8) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// 扫客户端本次启动的日志，判断是否出现「登录会话已被服务端注销」证据。
/// `not_before`：启动锚点（取 start_app 之前的时间），用于排除上一次运行的残留日志。
pub(crate) fn client_log_says_session_dead(
    data_dir: &Path,
    not_before: Option<std::time::SystemTime>,
) -> bool {
    let logs_root = data_dir.join("logs");
    launch_log_files(&logs_root, not_before).iter().any(|p| {
        read_log_tail(p, 128 * 1024)
            .map(|tail| SESSION_DEAD_MARKERS.iter().any(|m| tail.contains(m)))
            .unwrap_or(false)
    })
}

/// 确认收尾 + 信号④ live 身份复核（仅 CodeBuddy）。
/// vscdb mtime 只证明「客户端动过登录库」，防不了「客户端启动后会话回退到旧账号」
/// 的假阳性（switcher.log 实测：恢复 A 后 verify 报 OK，45 秒后 live 身份仍是旧
/// 账号 B）。恢复落盘时 live 身份（globalStorage\storage.json genie.userId）即目标
/// uid——客户端若回退必然重写它 → 轮询 3 次（2s 间隔），读到非目标非空 uid 即判
/// Reverted；读到目标 uid 或 3 次无定论（客户端暂未回写）则 fail-open 维持确认。
/// 前提守卫：仅当槽位快照含 storage.json（恢复确实覆盖了 live 身份）才启用复核——
/// 槽位缺该文件时 live storage.json 是切换前旧账号残留，读到非目标 uid 只是
/// 「客户端尚未回写」，判 Reverted 即假阳性。
/// WorkBuddy 信号②本就是内容级校验，直接确认（零额外延迟）。
fn confirm_ok(sess: &Session, slot: &str, expect_uid: &str, sink: &dyn ProgressSink) -> VerifyResult {
    let result = confirm_ok_inner(sess, slot, expect_uid, sink);
    if result == VerifyResult::Ok {
        // **meta 自愈（2026-11-10 加固）**：确认成功 = live 身份已权威确认等于
        // expect_uid。历史槽位 meta.uid 可能被 WorkBuddy auth uid 污染（本机确诊的
        // 「CB快照异常」根因），顺手把 meta 修正为确认身份——切换成功即自愈，无需
        // 人工删快照重存。expect_uid 来自槽名兜底（wb-<池id> ≠ uuid uid）时不是
        // 真实登录身份，不写。
        if expect_uid != slot {
            heal_slot_meta_uid(&sess.prof.profiles_dir, slot, expect_uid);
        }
    }
    result
}

/// 确认收尾 + 信号④ live 身份复核（真正的实现，见 confirm_ok 注释）。
fn confirm_ok_inner(
    sess: &Session,
    slot: &str,
    expect_uid: &str,
    sink: &dyn ProgressSink,
) -> VerifyResult {
    if !matches!(sess.prof.app_name, "CodeBuddy" | "CodeBuddy AI") {
        sink.step("verify", StepStatus::Ok, "登录身份已确认为目标账号");
        return VerifyResult::Ok;
    }
    let Some(gs) = sess.prof.cb_global_storage_dir.as_ref() else {
        sink.step("verify", StepStatus::Ok, "登录身份已确认为目标账号");
        return VerifyResult::Ok;
    };
    if !sess.prof.profiles_dir.join(slot).join("vscdb").join("storage.json").exists() {
        sink.step("verify", StepStatus::Ok, "登录身份已确认为目标账号");
        return VerifyResult::Ok;
    }
    let live_file = gs.join("storage.json");
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(2));
        let raw = crate::fs_utils::read_json::<serde_json::Value>(&live_file);
        let uid = crate::fs_utils::dig(&raw, &["genie.userId"])
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if !uid.is_empty() {
            if uid == expect_uid {
                sink.step("verify", StepStatus::Ok, "登录身份已确认为目标账号");
                return VerifyResult::Ok;
            }
            sink.step(
                "verify",
                StepStatus::Warn,
                &format!(
                    "客户端实际登录身份为 {uid}，与目标 {expect_uid} 不一致（疑似会话回退到旧账号），请打开客户端核实"
                ),
            );
            return VerifyResult::Reverted;
        }
    }
    sink.step("verify", StepStatus::Ok, "登录身份已确认为目标账号");
    VerifyResult::Ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::switcher::{test_io_lock, Action, RunArgs, TargetApp};

    struct QuietSink;
    impl ProgressSink for QuietSink {
        fn step(&self, _: &str, _: StepStatus, _: &str) {}
    }

    /// 登出标记路径与清理（2026-10-30 实测事故的回归锁）：
    /// 标记存在时客户端会忽略恢复的登录态，恢复流程必须能把它清掉。
    #[test]
    fn 登出标记路径与清理() {
        let dir = std::env::temp_dir().join(format!(
            "sw-auth-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = dir.join(WB_AUTH_FILE_NAME);
        std::fs::write(&auth, "{}").unwrap();
        let marker = logout_marker_path(&auth);
        assert_eq!(
            marker.file_name().unwrap().to_string_lossy(),
            "workbuddy-desktop.info.logged-out"
        );
        // 无标记 → 不报删除
        assert!(!clear_logout_marker(&auth));
        std::fs::write(&marker, "uuid").unwrap();
        assert!(clear_logout_marker(&auth), "标记存在时必须删除成功");
        assert!(!marker.exists(), "标记应已被删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Session 构造：auth 路径注入临时目录（不触碰真实 auth 文件），
    /// 目录含纳秒级后缀（Windows pid 可复用，防上次运行残留互踩），先清再建
    fn session(app: TargetApp, tag: &str) -> Session {
        let data = std::env::temp_dir().join(format!(
            "sw-auth-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&data);
        let mut args = RunArgs {
            action: Action::Switch,
            target_app: app,
            user_id: Some("100".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: data.clone(),
        };
        args.include_indexeddb = false;
        let mut sess = Session::new(&args);
        // 关键隔离：应用数据目录（~\.workbuddy）与 auth 文件路径均来自环境变量
        //（真实路径），测试统一覆盖到临时目录
        sess.prof.data_dir = data.join("appdata");
        let fake_auth_dir = data.join("fake-auth");
        sess.auth_dir = fake_auth_dir.clone();
        sess.auth_file = fake_auth_dir.join(WB_AUTH_FILE_NAME);
        sess
    }

    #[test]
    fn auth_file_uid_四键兼容() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!(
            "sw-authuid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let p = base.join("auth.info");
        for (content, want) in [
            (r#"{"account":{"uid":"u1"}}"#, Some("u1")),
            (r#"{"uid":"u2"}"#, Some("u2")),
            (r#"{"auth":{"account":{"uid":"u3"}}}"#, Some("u3")),
            (r#"{"auth":{"uid":"u4"}}"#, Some("u4")),
            (r#"{"other":1}"#, None),
            ("非 JSON", None),
        ] {
            std::fs::write(&p, content).unwrap();
            assert_eq!(auth_file_uid(&p).as_deref(), want, "case {content}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 备份auth缺失整体跳过_恢复缺auth中止() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "skip");
        let sink = QuietSink;
        // auth 文件不存在 → warn 整体跳过（不建槽/不写 meta/不动 .bak）
        backup_authfile(&sess, "100", &sink).unwrap();
        assert!(!sess.prof.profiles_dir.join("100").exists());
        // 无快照恢复 → Err
        assert!(restore_authfile(&sess, "100", &sink).is_err());
        // 建快照但缺 auth 文件 → 中止
        std::fs::create_dir_all(sess.prof.profiles_dir.join("100")).unwrap();
        assert!(restore_authfile(&sess, "100", &sink).is_err());
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-10-30 实测形态：客户端把无效会话回退到账号 A（live uid 变成 A），流程仍按
    /// 「检测到的目标 A'」把现场写进 A' 槽位 → 槽里装的是 A 的登录态（meta.uid 与槽位
    /// 账号不符，切回来必失败）。守卫必须在写入前拒绝，且不动原槽位。
    #[test]
    fn 备份拒绝对身份不一致的具名槽位写入() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "identity-guard");
        let sink = QuietSink;
        let slot = "100";
        let slot_dir = sess.prof.profiles_dir.join(slot);
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("meta.json"), r#"{"uid":"uid-x"}"#).unwrap();
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(&sess.auth_file, r#"{"account":{"uid":"uid-y"}}"#).unwrap();

        backup_authfile(&sess, slot, &sink).expect("身份不符应跳过并返回 Ok");
        let meta = std::fs::read_to_string(slot_dir.join("meta.json")).unwrap();
        assert!(meta.contains("uid-x"), "槽位 meta 不得被改写：{meta}");
        assert!(
            !slot_dir.join("auth").join(WB_AUTH_FILE_NAME).exists(),
            "身份不符时不得写入 auth 文件"
        );

        // last 是「当前现场」备份槽，不参与身份对齐守卫
        backup_authfile(&sess, "last", &sink).unwrap();
        assert!(sess
            .prof
            .profiles_dir
            .join("last")
            .join("auth")
            .join(WB_AUTH_FILE_NAME)
            .exists());
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-11-10 加固回归：CB live 身份 fail-closed——genie.userId 读不到时
    /// 不得回退共享 auth 文件（那是 WorkBuddy 的登录账号，回退会把它写进 CB
    /// 槽位 meta，即本机确诊的「CB快照异常」全量误报污染源头）。
    #[test]
    fn live登录身份_codebuddy系不再回退共享auth文件() {
        let _guard = test_io_lock();
        let mut sess = session(TargetApp::CodeBuddy, "cb-live-failclosed");
        // auth 文件带 WorkBuddy 侧 uid，但 CB 系不得采用
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(&sess.auth_file, r#"{"account":{"uid":"uid-wb"}}"#).unwrap();
        // genie 缺失（storage.json 不存在）→ None
        let gs_empty = sess.data_dir.join("gs-empty");
        std::fs::create_dir_all(&gs_empty).unwrap();
        sess.prof.cb_global_storage_dir = Some(gs_empty);
        assert_eq!(
            live_login_uid(&sess),
            None,
            "genie 读不到必须 fail-closed，不得回退 auth 文件 uid"
        );
        // genie 存在 → 采用 genie 身份
        let gs = sess.data_dir.join("gs");
        std::fs::create_dir_all(&gs).unwrap();
        std::fs::write(gs.join("storage.json"), r#"{"genie.userId":"uid-cb"}"#).unwrap();
        sess.prof.cb_global_storage_dir = Some(gs);
        assert_eq!(live_login_uid(&sess), Some("uid-cb".into()));
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-11-10 加固回归：保存守卫内容级放行——槽内 vscdb genie.userId 与 live
    /// 一致时，meta.uid 历史污染不再拦截回写，且回写把 meta 修正为正确身份；
    /// 内容身份不一致时维持原守卫（拒绝回写、不动 meta）。
    #[test]
    fn 备份守卫对内容身份一致的污染槽位放行并修正meta() {
        let _guard = test_io_lock();
        let mut sess = session(TargetApp::CodeBuddy, "cb-guard-heal");
        let sink = QuietSink;
        let gs = sess.data_dir.join("gs");
        std::fs::create_dir_all(&gs).unwrap();
        std::fs::write(gs.join("storage.json"), r#"{"genie.userId":"uid-live"}"#).unwrap();
        sess.prof.cb_global_storage_dir = Some(gs);

        // 槽位：meta.uid 被污染为 WorkBuddy 侧 uid，但槽内登录态本体身份正确
        let slot_dir = sess.prof.profiles_dir.join("100");
        std::fs::create_dir_all(slot_dir.join("vscdb")).unwrap();
        std::fs::write(slot_dir.join("meta.json"), r#"{"uid":"uid-polluted","savedAt":"2026-11-10 10:00:00"}"#).unwrap();
        std::fs::write(
            slot_dir.join("vscdb").join("storage.json"),
            r#"{"genie.userId":"uid-live"}"#,
        )
        .unwrap();

        backup_authfile(&sess, "100", &sink).expect("内容身份一致应放行回写");
        let meta = std::fs::read_to_string(slot_dir.join("meta.json")).unwrap();
        assert!(
            meta.contains("\"uid\":\"uid-live\""),
            "回写应把 meta.uid 修正为正确身份：{meta}"
        );

        // 对照：槽内内容身份与 live 不一致（真污染现场）→ 维持守卫拒绝
        let slot2_dir = sess.prof.profiles_dir.join("200");
        std::fs::create_dir_all(slot2_dir.join("vscdb")).unwrap();
        std::fs::write(slot2_dir.join("meta.json"), r#"{"uid":"uid-x"}"#).unwrap();
        std::fs::write(
            slot2_dir.join("vscdb").join("storage.json"),
            r#"{"genie.userId":"uid-other"}"#,
        )
        .unwrap();
        backup_authfile(&sess, "200", &sink).expect("身份不符应跳过并返回 Ok");
        let meta2 = std::fs::read_to_string(slot2_dir.join("meta.json")).unwrap();
        assert!(meta2.contains("uid-x"), "内容身份不一致时 meta 不得被改写：{meta2}");
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-11-10 加固回归：heal_slot_meta_uid 三态——污染重写（保留其他字段）、
    /// 已一致不动、meta 缺失不凭空创建。
    #[test]
    fn meta身份自愈_重写保留字段_缺失跳过() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "heal-meta");
        let slot_dir = sess.prof.profiles_dir.join("100");
        std::fs::create_dir_all(&slot_dir).unwrap();

        // meta 缺失 → 不创建
        heal_slot_meta_uid(&sess.prof.profiles_dir, "100", "uid-t");
        assert!(!slot_dir.join("meta.json").exists(), "meta 缺失时不得凭空创建");

        // 污染 → 重写 uid 且保留其他字段
        std::fs::write(
            slot_dir.join("meta.json"),
            r#"{"uid":"uid-old","savedAt":"2026-11-10 10:00:00","savedAtMs":1}"#,
        )
        .unwrap();
        heal_slot_meta_uid(&sess.prof.profiles_dir, "100", "uid-t");
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(slot_dir.join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(v["uid"], "uid-t");
        assert_eq!(v["savedAt"], "2026-11-10 10:00:00", "其余字段必须保留");
        assert_eq!(v["savedAtMs"], 1);

        // 已一致 → 内容不变（重写无意义）
        heal_slot_meta_uid(&sess.prof.profiles_dir, "100", "uid-t");
        let v2: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(slot_dir.join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(v2, v, "uid 已一致时不得改写");
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-11-10 加固回归：确认成功（Ok）即自愈槽位 meta.uid——切换成功后无需
    /// 人工删快照重存；expect_uid 来自槽名兜底（wb-<池id>）时不写（那不是真实
    /// 登录身份）。WorkBuddy 会话走 confirm_ok 零延迟 Ok 分支。
    #[test]
    fn 确认成功自愈槽位meta身份() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "confirm-heal");
        let sink = QuietSink;
        let slot_dir = sess.prof.profiles_dir.join("100");
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(
            slot_dir.join("meta.json"),
            r#"{"uid":"uid-polluted","savedAt":"2026-11-10 10:00:00"}"#,
        )
        .unwrap();

        let result = confirm_ok(&sess, "100", "uid-target", &sink);
        assert!(matches!(result, VerifyResult::Ok));
        let meta = std::fs::read_to_string(slot_dir.join("meta.json")).unwrap();
        assert!(meta.contains("\"uid\":\"uid-target\""), "确认成功应修正 meta.uid：{meta}");
        assert!(meta.contains("2026-11-10 10:00:00"), "其余字段必须保留：{meta}");

        // expect_uid == 槽名（兜底链走到底）→ 不是真实身份，不得写 meta
        let r2 = confirm_ok(&sess, "100", "100", &sink);
        assert!(matches!(r2, VerifyResult::Ok));
        let meta2 = std::fs::read_to_string(slot_dir.join("meta.json")).unwrap();
        assert!(
            meta2.contains("\"uid\":\"uid-target\""),
            "槽名兜底不得改写 meta：{meta2}"
        );
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-11-01 审查修复回归：live_login_uid WorkBuddy 系 skeleton 优先——客户端
    /// 登录后只重写 skeleton 快照、不回写 auth 文件（auth 停在上个账号），槽位身份
    /// 守卫必须采用 skeleton primary.uid；skeleton 缺失/损坏才回退 auth 文件 uid。
    #[test]
    fn 备份守卫采用skeleton身份而非陈旧auth文件() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "skeleton-live");
        let sink = QuietSink;
        // live 现场两层信号刻意错开：skeleton primary.uid = uid-skel（客户端刚登录），
        // auth 文件停留上个账号 uid-auth（客户端从不回写）
        let skeleton = sess.prof.data_dir.join("storage").join("skeleton");
        std::fs::create_dir_all(&skeleton).unwrap();
        std::fs::write(
            skeleton.join("account-snapshot.json"),
            r#"{"primary":{"uid":"uid-skel","nickname":"K","savedAt":123}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(&sess.auth_file, r#"{"account":{"uid":"uid-auth"}}"#).unwrap();

        // 槽位 meta.uid = uid-skel：守卫按 skeleton 判一致 → 放行
        //（若误用 auth 文件的 uid-auth 会误拦）
        let slot = "100";
        let slot_dir = sess.prof.profiles_dir.join(slot);
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("meta.json"), r#"{"uid":"uid-skel"}"#).unwrap();
        backup_authfile(&sess, slot, &sink).unwrap();
        assert!(
            slot_dir.join("auth").join(WB_AUTH_FILE_NAME).exists(),
            "skeleton 身份与槽位一致时应放行备份"
        );

        // 对照：槽位 meta.uid = uid-auth（auth 文件视角一致、skeleton 视角不符）
        // → 守卫按 skeleton 身份拒绝，且不动原槽位
        let _ = std::fs::remove_dir_all(&slot_dir);
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("meta.json"), r#"{"uid":"uid-auth"}"#).unwrap();
        backup_authfile(&sess, slot, &sink).unwrap();
        let meta = std::fs::read_to_string(slot_dir.join("meta.json")).unwrap();
        assert!(
            meta.contains("uid-auth"),
            "守卫按 skeleton 身份拒绝时槽位 meta 不得被改写：{meta}"
        );
        assert!(
            !slot_dir.join("auth").join(WB_AUTH_FILE_NAME).exists(),
            "skeleton 身份不符时不得写入 auth 文件"
        );
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    #[test]
    fn 备份恢复round_trip_含meta与_l2() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "roundtrip");
        let sink = QuietSink;
        // Live：auth 文件 + L2 用户数据目录（注入的临时 auth 路径）
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(&sess.auth_file, r#"{"uid":"100"}"#).unwrap();
        std::fs::create_dir_all(sess.prof.data_dir.join("storage").join("user-100")).unwrap();
        std::fs::write(sess.prof.data_dir.join("storage").join("user-100").join("kv"), "v")
            .unwrap();

        backup_authfile(&sess, "100", &sink).unwrap();
        let slot = sess.prof.profiles_dir.join("100");
        assert_eq!(
            auth_file_uid(&slot.join("auth").join(WB_AUTH_FILE_NAME)).as_deref(),
            Some("100")
        );
        assert!(slot.join("storage").join("user-100").join("kv").exists());
        // meta.json 无 BOM 且字段齐全
        let meta_raw = std::fs::read_to_string(slot.join("meta.json")).unwrap();
        assert!(!meta_raw.starts_with('\u{feff}'));
        let meta: serde_json::Value = serde_json::from_str(&meta_raw).unwrap();
        assert_eq!(meta["schemaVersion"], 1);
        assert_eq!(meta["layout"], "authfile");
        assert_eq!(meta["uid"], "100");

        // 破坏 Live 后恢复
        std::fs::remove_dir_all(sess.prof.data_dir.join("storage")).unwrap();
        std::fs::remove_file(&sess.auth_file).unwrap();
        restore_authfile(&sess, "100", &sink).unwrap();
        assert_eq!(auth_file_uid(&sess.auth_file).as_deref(), Some("100"));
        assert!(sess
            .prof
            .data_dir
            .join("storage")
            .join("user-100")
            .join("kv")
            .exists());
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// WorkBuddy 5.13.2 迁址回归（issue #310）：客户端把 auth 搬到 ~/.workbuddy/auth 后，
    /// 切换链路必须按新布局写/读/清登出标记；旧路径原地残留的陈旧文件不得参与。
    #[test]
    fn workbuddy_5_13_2新布局_恢复与备份走新路径() {
        let _guard = test_io_lock();
        let mut sess = session(TargetApp::WorkBuddy, "wb5132-layout");
        let sink = QuietSink;
        let base = sess.data_dir.clone();
        let legacy_dir = base.join("legacy-auth");
        let shared_dir = base.join(".workbuddy").join("auth");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::create_dir_all(&shared_dir).unwrap();
        // 旧路径残留旧账号；新布局只有迁移标记（客户端已迁址，当前处于登出态）
        std::fs::write(
            legacy_dir.join(WB_AUTH_FILE_NAME),
            r#"{"account":{"uid":"uid-old"}}"#,
        )
        .unwrap();
        std::fs::write(
            shared_dir.join(format!("{WB_AUTH_FILE_NAME}.migrated")),
            r#"{"version":1,"result":"none"}"#,
        )
        .unwrap();
        let (dir, file) =
            crate::workbuddy_paths::resolve_auth_location(&legacy_dir, &shared_dir);
        assert_eq!(dir, shared_dir, "5.13.2 迁移标记应选中新布局");
        assert_eq!(file, shared_dir.join(WB_AUTH_FILE_NAME));
        sess.auth_dir = dir;
        sess.auth_file = file;

        // 目标账号快照槽
        let slot_dir = sess.prof.profiles_dir.join("200");
        std::fs::create_dir_all(slot_dir.join("auth")).unwrap();
        let target = r#"{"account":{"uid":"uid-new"},"auth":{"accessToken":"t"}}"#;
        std::fs::write(slot_dir.join("auth").join(WB_AUTH_FILE_NAME), target).unwrap();
        std::fs::write(slot_dir.join("meta.json"), r#"{"uid":"uid-new"}"#).unwrap();

        // 新旧布局各有一个登出标记：恢复只应清掉新布局的，旧布局残留不参与
        let marker = format!("{WB_AUTH_FILE_NAME}.logged-out");
        std::fs::write(shared_dir.join(&marker), "now").unwrap();
        std::fs::write(legacy_dir.join(&marker), "old").unwrap();

        restore_authfile(&sess, "200", &sink).unwrap();
        assert_eq!(auth_file_uid(&sess.auth_file).as_deref(), Some("uid-new"));
        assert!(
            !shared_dir.join(&marker).exists(),
            "恢复后必须清除新布局的 .logged-out 登出标记"
        );
        assert_eq!(
            std::fs::read_to_string(legacy_dir.join(WB_AUTH_FILE_NAME)).unwrap(),
            r#"{"account":{"uid":"uid-old"}}"#,
            "旧布局残留文件不应被回写"
        );

        // 再把新路径现场保存到另一个槽：备份源必须是新文件（uid-new），不是旧残留
        backup_authfile(&sess, "300", &sink).unwrap();
        let backed = sess
            .prof
            .profiles_dir
            .join("300")
            .join("auth")
            .join(WB_AUTH_FILE_NAME);
        assert_eq!(auth_file_uid(&backed).as_deref(), Some("uid-new"));
        assert_eq!(std::fs::read_to_string(&backed).unwrap(), target);
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(sess.prof.profiles_dir.join("300").join("meta.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(meta["uid"], "uid-new");
        let _ = std::fs::remove_dir_all(&base);
    }

    // ── synthesize_auth_snapshot（issue #78 方案 A）────────────────────────────

    fn test_creds() -> Creds {
        Creds {
            uid: "new-uid".into(),
            access_token: "new-a".into(),
            refresh_token: "new-r".into(),
            expires_at_ms: Some(1_760_000_000_000),
            refresh_expires_at_ms: Some(1_790_000_000_000),
            nickname: "测试昵称".into(),
            edition: "pro".into(),
            domain: "example.com".into(),
        }
    }

    /// live auth 文件存在 → 作壳模板，身份键全替换（递归、大小写不敏感、值形态保持），
    /// 客户端私有字段不碰，meta 带 bootstrap 标记
    #[test]
    fn 合成快照_壳模板身份键全替换() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "synth");
        let sink = QuietSink;
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(
            &sess.auth_file,
            r#"{"account":{"uid":"old","nickname":"old-n","editionType":"free"},"auth":{"accessToken":"old-a","refreshToken":"old-r","expiresAtMs":111,"refreshExpiresAtMs":222},"domain":"old","vendor":{"marker":{"color":"keep"}}}"#,
        )
        .unwrap();
        let slot = "wb-abc123";
        assert_eq!(
            synthesize_auth_snapshot(&sess, slot, &test_creds(), &sink).as_deref(),
            Some("new-uid")
        );
        let f = sess.prof.profiles_dir.join(slot).join("auth").join(WB_AUTH_FILE_NAME);
        let j: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(j["account"]["uid"], "new-uid");
        assert_eq!(j["account"]["nickname"], "测试昵称");
        assert_eq!(j["account"]["editionType"], "pro");
        assert_eq!(j["auth"]["accessToken"], "new-a");
        assert_eq!(j["auth"]["refreshToken"], "new-r");
        // 数字形态保持（原值是数字 → 仍写毫秒数）
        assert_eq!(j["auth"]["expiresAtMs"], 1_760_000_000_000_i64);
        assert_eq!(j["auth"]["refreshExpiresAtMs"], 1_790_000_000_000_i64);
        assert_eq!(j["domain"], "example.com");
        // 客户端私有字段不碰（递归替换只命中身份键，非身份键原样保留）
        assert_eq!(j["vendor"]["marker"]["color"], "keep");
        // meta 带 bootstrap 标记与目标 uid
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(sess.prof.profiles_dir.join(slot).join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["bootstrap"], true);
        assert_eq!(meta["uid"], "new-uid");
        assert_eq!(meta["layout"], "authfile");
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 无 live auth 文件（首次使用/从未登录）→ 默认最小壳，合成结果必须能被
    /// auth_file_uid 四键兼容读出身份，凭证字段按 camelCase 惯例补齐
    #[test]
    fn 合成快照_无live文件回退默认壳() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "synthdef");
        let sink = QuietSink;
        let slot = "wb-def456";
        assert_eq!(
            synthesize_auth_snapshot(&sess, slot, &test_creds(), &sink).as_deref(),
            Some("new-uid")
        );
        let f = sess.prof.profiles_dir.join(slot).join("auth").join(WB_AUTH_FILE_NAME);
        assert_eq!(auth_file_uid(&f).as_deref(), Some("new-uid"));
        let j: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(j["uid"], "new-uid");
        assert_eq!(j["account"]["uid"], "new-uid");
        assert_eq!(j["auth"]["accessToken"], "new-a");
        assert_eq!(j["auth"]["refreshToken"], "new-r");
        assert_eq!(j["auth"]["expiresAtMs"], 1_760_000_000_000_i64);
        assert_eq!(j["auth"]["refreshExpiresAtMs"], 1_790_000_000_000_i64);
        assert_eq!(j["domain"], "example.com");
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 槽位已存在 → None 且原内容绝不动（防污染）；凭证缺失（uid/access_token 空）→
    /// None 且不建槽
    #[test]
    fn 合成快照_槽位已存在或凭证缺失拒绝() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "synthdeny");
        let sink = QuietSink;
        let slot_dir = sess.prof.profiles_dir.join("wb-xyz");
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("keep.txt"), "origin").unwrap();
        assert!(synthesize_auth_snapshot(&sess, "wb-xyz", &test_creds(), &sink).is_none());
        assert_eq!(std::fs::read_to_string(slot_dir.join("keep.txt")).unwrap(), "origin");
        let no_uid = Creds { uid: String::new(), ..test_creds() };
        assert!(synthesize_auth_snapshot(&sess, "wb-new", &no_uid, &sink).is_none());
        let no_tok = Creds { access_token: String::new(), ..test_creds() };
        assert!(synthesize_auth_snapshot(&sess, "wb-new", &no_tok, &sink).is_none());
        assert!(!sess.prof.profiles_dir.join("wb-new").exists());
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-10-30：现版本客户端快照把身份嵌在 `primary` 下。旧实现只读顶层
    /// `uid`/`account.uid`/`accountId` → 返回 None → 信号①恒不命中，WorkBuddy
    /// 实际切成功也只会在 30 秒后报「未确认」。
    #[test]
    fn snapshot_uid_reads_primary_and_legacy_shapes() {
        // 本机 2026-10-30 实测结构
        let cur = serde_json::json!({
            "primary": {
                "version": 1,
                "uid": "a5e7e8f5-d1ff-4d54-a106-a54c5b3cb2e4",
                "nickname": "橡皮",
                "savedAt": 1_793_303_935_381_i64
            }
        });
        assert_eq!(
            snapshot_uid_of(&cur).as_deref(),
            Some("a5e7e8f5-d1ff-4d54-a106-a54c5b3cb2e4"),
            "primary.uid 必须能读到（本次修复的核心）"
        );
        // 旧平铺结构保持兼容
        assert_eq!(snapshot_uid_of(&serde_json::json!({"uid": "u1"})).as_deref(), Some("u1"));
        assert_eq!(
            snapshot_uid_of(&serde_json::json!({"account": {"uid": "u2"}})).as_deref(),
            Some("u2")
        );
        assert_eq!(
            snapshot_uid_of(&serde_json::json!({"accountId": "u3"})).as_deref(),
            Some("u3")
        );
        // 空串 / 缺失不得产生假命中
        assert_eq!(snapshot_uid_of(&serde_json::json!({"primary": {"uid": ""}})), None);
        assert_eq!(snapshot_uid_of(&serde_json::json!({})), None);
    }

    /// 临时日志根目录（测试隔离）
    fn tmp_log_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sw-wblogs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 2026-10-30 实测形态：CodeBuddy 会话被服务端注销后，客户端启动 4 秒即自行登出。
    /// 主进程日志只有 "Logout started"（不足以判定），插件日志才有 401 刷新失败 → 必须判死，
    /// 否则「登出写 vscdb」会被当成切换成功。
    #[test]
    fn session_dead_detects_codebuddy_logout() {
        let _guard = test_io_lock();
        let dir = tmp_log_dir("cb-dead");
        let sess = dir.join("logs").join("20261030T042344");
        let ext = sess.join("window1").join("exthost").join("Tencent-Cloud.coding-copilot");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(
            sess.join("main.log"),
            "2026-10-30 04:23:48.991 [AuthMainService][IDE-NATIVE-AUTH] Logout started in IDE main process\n",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(
            !client_log_says_session_dead(&dir, None),
            "只有 Logout started、没有 401 归因时不得判死（防误判）"
        );
        std::fs::write(
            ext.join("腾讯云代码助手.log"),
            "2026-10-30 04:23:48.925 401 code logout, url: /v2/plugin/auth/token/refresh\n\
             2026-10-30 04:23:48.925 [AuthenticationManager] session expired logout triggered\n",
        )
        .unwrap();
        assert!(client_log_says_session_dead(&dir, None), "401 刷新失败 + 主动登出 = 会话已死");
        // 启动锚点晚于日志写入 → 属于上一次运行的残留，不判死
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        assert!(!client_log_says_session_dead(&dir, Some(later)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// WorkBuddy 侧：主线程日志出现 invalid_grant / 登出标记即判死
    #[test]
    fn session_dead_detects_workbuddy_invalid_grant() {
        let _guard = test_io_lock();
        let dir = tmp_log_dir("wb-dead");
        let day = dir.join("logs").join("2026-10-30");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("workbuddyMainThread__abc.log"),
            "token refresh failed: invalid_grant\n",
        )
        .unwrap();
        assert!(client_log_says_session_dead(&dir, None));
        // 2026-11-10 偶发修复：最新日志按 mtime 选取（严格 >，并列保留先遍历者）。
        // 满载并发下两次写入可能落进同一 mtime 粒度 → 旧会话（invalid_grant）被
        // 选为最新 → 断言偶发失败；与 CB 版测试同款，写入间保证 mtime 间隔。
        std::thread::sleep(std::time::Duration::from_millis(30));
        // 换一天的新目录（无标记）→ 不判死
        let day2 = dir.join("logs").join("2026-10-31");
        std::fs::create_dir_all(&day2).unwrap();
        std::fs::write(day2.join("workbuddyMainThread__def.log"), "all good\n").unwrap();
        assert!(
            !client_log_says_session_dead(&dir, None),
            "只认最新一次启动的日志，旧会话的登出记录不得跨会话误判"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-12-27 慢启动适配回归：wb_slow_boot 仅命中 WorkBuddy 系两端（同为 stub
    /// 启动器布局），CodeBuddy 系维持 30 秒窗口口径不变。
    #[test]
    fn wb_slow_boot_仅命中workbuddy系() {
        assert!(wb_slow_boot("WorkBuddy"));
        assert!(wb_slow_boot("WorkBuddy AI"));
        assert!(!wb_slow_boot("CodeBuddy"));
        assert!(!wb_slow_boot("CodeBuddy AI"));
        assert!(!wb_slow_boot("Trae"));
    }

    /// 2026-10-30 回归：现版本客户端只重写 skeleton 快照（primary.uid），不回写 auth 文件。
    /// 确认必须在第一个轮询周期就成功，而不是空等 30 秒后报「未确认」。
    #[test]
    fn 确认信号一_primary快照首轮即确认() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "confirm-primary");
        let sink = QuietSink;
        let target = "a5e7e8f5-0000-4000-8000-000000000001";
        let slot = "wb-target";
        let slot_dir = sess.prof.profiles_dir.join(slot);
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("meta.json"), format!(r#"{{"uid":"{target}"}}"#)).unwrap();
        // 恢复落盘的 auth 文件（uid 已是目标；客户端不会再写它 → mtime 不变）
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(
            &sess.auth_file,
            format!(r#"{{"account":{{"uid":"{target}"}}}}"#),
        )
        .unwrap();
        // 客户端接受恢复的登录态后重写 skeleton 快照（现版本 primary 包裹）
        let snap = sess
            .prof
            .data_dir
            .join("storage")
            .join("skeleton")
            .join("account-snapshot.json");
        std::fs::create_dir_all(snap.parent().unwrap()).unwrap();
        std::fs::write(
            &snap,
            format!(r#"{{"primary":{{"uid":"{target}","savedAt":1793303935381}}}}"#),
        )
        .unwrap();
        let t0 = std::time::Instant::now();
        let r = confirm_switch(&sess, slot, &sink, std::time::SystemTime::now());
        assert!(
            matches!(r, VerifyResult::Ok),
            "primary 快照命中应确认成功（修复前信号①恒不命中，只能 30s 超时）"
        );
        assert!(
            t0.elapsed().as_secs() < 10,
            "应在第一个轮询周期内确认，实际 {:?}",
            t0.elapsed()
        );
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// 2026-12-28 真机回归：恢复失效登录态时客户端会先写出目标 uid 的 skeleton，约 0.3 秒后
    /// 收到 401 才删快照并写 .logged-out。确认逻辑不得在这段窗口内报告成功。
    #[test]
    fn 确认信号一_skeleton随后被登出不得假成功() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "confirm-race");
        let sink = QuietSink;
        let target = "a5e7e8f5-0000-4000-8000-000000000003";
        let slot = "wb-target";
        let slot_dir = sess.prof.profiles_dir.join(slot);
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("meta.json"), format!(r#"{{"uid":"{target}"}}"#)).unwrap();
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(
            &sess.auth_file,
            format!(r#"{{"account":{{"uid":"{target}"}}}}"#),
        )
        .unwrap();
        let snap = sess
            .prof
            .data_dir
            .join("storage")
            .join("skeleton")
            .join("account-snapshot.json");
        std::fs::create_dir_all(snap.parent().unwrap()).unwrap();
        std::fs::write(
            &snap,
            format!(r#"{{"primary":{{"uid":"{target}","savedAt":1793303935381}}}}"#),
        )
        .unwrap();
        // 轮询在 2 秒处先看到 skeleton；客户端 3 秒（=401 之后）才删快照并落登出标记
        let marker = logout_marker_path(&sess.auth_file);
        let snap_for_thread = snap.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(3000));
            let _ = std::fs::write(&marker, "{}");
            let _ = std::fs::remove_file(&snap_for_thread);
        });
        let r = confirm_switch(&sess, slot, &sink, std::time::SystemTime::now());
        worker.join().unwrap();
        assert!(
            matches!(r, VerifyResult::Reverted),
            "skeleton 短暂出现后被客户端登出删除，必须判 Reverted 而不是 Ok：{r:?}"
        );
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// issue #267 回归：槽位 meta.json 缺失/uid 为 null 时，期望 uid 旧链跌落 slot 名
    /// （wb-<池id> ≠ uuid），三信号恒不命中、切换必然 30s 超时。补强后应取槽内 auth
    /// 快照的 uid 作为期望，客户端写 skeleton 快照即首轮确认。
    #[test]
    fn 确认期望uid_槽内auth快照兜底() {
        let _guard = test_io_lock();
        let sess = session(TargetApp::WorkBuddy, "confirm-slotauth");
        let sink = QuietSink;
        let target = "a5e7e8f5-0000-4000-8000-000000000002";
        let slot = "wb-target";
        let slot_dir = sess.prof.profiles_dir.join(slot);
        // 槽位只有 auth 快照（meta.json 缺失——旧链会跌落 slot 名 wb-target）
        std::fs::create_dir_all(slot_dir.join("auth")).unwrap();
        std::fs::write(
            slot_dir.join("auth").join(WB_AUTH_FILE_NAME),
            format!(r#"{{"account":{{"uid":"{target}"}}}}"#),
        )
        .unwrap();
        // 恢复落盘的 auth 文件（uid 已是目标；客户端不会再写它 → mtime 不变）
        std::fs::create_dir_all(&sess.auth_dir).unwrap();
        std::fs::write(
            &sess.auth_file,
            format!(r#"{{"account":{{"uid":"{target}"}}}}"#),
        )
        .unwrap();
        // 客户端接受恢复的登录态后重写 skeleton 快照
        let snap = sess
            .prof
            .data_dir
            .join("storage")
            .join("skeleton")
            .join("account-snapshot.json");
        std::fs::create_dir_all(snap.parent().unwrap()).unwrap();
        std::fs::write(
            &snap,
            format!(r#"{{"primary":{{"uid":"{target}","savedAt":1793303935381}}}}"#),
        )
        .unwrap();
        let t0 = std::time::Instant::now();
        let r = confirm_switch(&sess, slot, &sink, std::time::SystemTime::now());
        assert!(
            matches!(r, VerifyResult::Ok),
            "槽内 auth 快照 uid 兜底后应首轮确认（修复前期望 uid=slot 名，恒 30s 超时）"
        );
        assert!(
            t0.elapsed().as_secs() < 10,
            "应在第一个轮询周期内确认，实际 {:?}",
            t0.elapsed()
        );
        let _ = std::fs::remove_dir_all(&sess.data_dir);
    }

    /// issue #267 回归：skeleton 结构漂移（uid 不在 primary/顶层旧键）时 verify 侧深度
    /// 兜底——唯一命中才采纳，多值歧义拒绝；primary/旧键（含 envelope）命中时不走
    /// 深度兜底；备份链路的 `snapshot_uid_of` 保持严格语义不采用猜测值。
    #[test]
    fn 快照uid_深度兜底唯一命中() {
        let one: serde_json::Value =
            serde_json::from_str(r#"{"profile":{"user":{"userId":"u-111"}},"extra":1}"#).unwrap();
        assert_eq!(
            snapshot_uid_of(&one),
            None,
            "严格键序不认非信封嵌套键（备份链路不采用猜测值）"
        );
        assert_eq!(verify_snapshot_uid(&one).as_deref(), Some("u-111"));
        let many: serde_json::Value =
            serde_json::from_str(r#"{"a":{"uid":"u-1"},"b":{"userId":"u-2"}}"#).unwrap();
        assert_eq!(verify_snapshot_uid(&many), None, "多值歧义宁可不猜");
        let primary: serde_json::Value = serde_json::from_str(
            r#"{"primary":{"uid":"u-main"},"other":{"uid":"u-x"}}"#,
        )
        .unwrap();
        assert_eq!(
            verify_snapshot_uid(&primary).as_deref(),
            Some("u-main"),
            "primary/旧键命中时不得受深度兜底干扰"
        );
        // 大小写变体键同属 uid 语义（仅 verify 侧深度兜底）
        let case: serde_json::Value =
            serde_json::from_str(r#"{"a":{"UID":"u-case"}}"#).unwrap();
        assert_eq!(verify_snapshot_uid(&case).as_deref(), Some("u-case"));
        // 同值多键按值去重后仍视为唯一命中
        let dup: serde_json::Value =
            serde_json::from_str(r#"{"a":{"uid":"u-same"},"b":{"userId":"u-same"}}"#).unwrap();
        assert_eq!(verify_snapshot_uid(&dup).as_deref(), Some("u-same"));
        // 旧键（auth 信封）优先于深度兜底
        let legacy: serde_json::Value =
            serde_json::from_str(r#"{"auth":{"uid":"u-old"},"deep":{"uid":"u-deep"}}"#).unwrap();
        assert_eq!(verify_snapshot_uid(&legacy).as_deref(), Some("u-old"));
    }
}
