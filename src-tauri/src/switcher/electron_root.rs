//! Electron 根级 Chromium 布局快照（Qoder Work 独立客户端，2026-10-02 实测：
//! 数据目录 %APPDATA%\com.qodercn.app.stable，默认会话位于 userData 根——
//! 无 Default/Profile N 子目录，与豆包 chromium 布局（多 Profile 子目录）不同构，
//! 单独成管线）。
//!
//! 快照白名单（相对 userData 根）：
//!   必选  Local State（cookie/密文解密密钥元数据，缺失则恢复后无法解密）、
//!         Network/Cookies*（登录会话）、auth.v1.dat（登录凭据真源，2026-10-04 实测：
//!         "v10" os_crypt 密文 = token/refreshToken/user.id，密钥同 Local State 链路；
//!         缺失时恢复后 Work 启动仍读旧凭据 → 切换后仍登录原账号）
//!   建议  auth.machine-id（auth 绑定机器标识，随凭据成对快照）、
//!         auth-profile-overlays.v1.dat（登录态覆盖层）、
//!         Local Storage/leveldb/（web 侧登录/偏好 KV）、Session Storage/、
//!         Preferences、Shared Dictionary/（Chromium 130+ 共享字典库）
//!   元数据 snapshot_meta.json（C3 对齐）：schemaVersion + 布局标记
//!
//! 注：Qoder Work 未实测出 machineid 类指纹文件，§5.10 指纹注入对本布局不生效
//!（machine_id_override 恒 None），多账号隔离完全依赖 auth.v1.dat/Cookie/Local Storage 快照。

use serde_json::json;

use super::copy::{copy_snapshot_item, resolve_slot, rotate_bak};
use super::{ProgressSink, Session, StepStatus};

/// 根级白名单条目（文件或目录，Copy-SnapshotItem 语义自适应）。
/// AUTH_FILES 三件套为登录凭据域（2026-10-04 修复新增）：备份纳入 + 恢复对称清理
/// （restore_electron_root），保证恢复后登录凭据与快照账号一致。
/// mac 平台化（2026-10-05 终审修复）：mac Electron 应用 Cookies 直挂数据根
/// （QoderWork 实测 + icube 系同布局先例），Windows 版 Network/ 目录在 mac 恒缺失
/// ——白名单按平台分派，mac 追加根级 Cookies/Cookies-journal，否则登录会话不入
/// 快照、恢复后残留上一账号 Cookies（切了等于没切的同型问题）。
#[cfg(windows)]
const ROOT_ITEMS: [&str; 9] = [
    "Local State",
    "Network",
    "Local Storage",
    "Session Storage",
    "Preferences",
    "Shared Dictionary",
    "auth.v1.dat",
    "auth.machine-id",
    "auth-profile-overlays.v1.dat",
];
#[cfg(target_os = "macos")]
const ROOT_ITEMS: [&str; 11] = [
    "Local State",
    "Network",
    "Local Storage",
    "Session Storage",
    "Preferences",
    "Shared Dictionary",
    "auth.v1.dat",
    "auth.machine-id",
    "auth-profile-overlays.v1.dat",
    "Cookies",
    "Cookies-journal",
];

/// 登录会话 Cookies 路径（平台分派：Windows 在 Network/ 内，mac 直挂数据根）。
/// pub(crate)：switch_flow 的 QoderWork 软校验（mod.rs）必须复用本分派——
/// 3.8.5 审查修复（M-C1）：硬编码 Network/Cookies 在 mac 恒缺失，导致 macOS
/// 每次切换 QoderWork 都误报「快照不含 Cookies」。
#[cfg(windows)]
pub(crate) fn cookies_path(base: &std::path::Path) -> std::path::PathBuf {
    base.join("Network").join("Cookies")
}
#[cfg(target_os = "macos")]
pub(crate) fn cookies_path(base: &std::path::Path) -> std::path::PathBuf {
    base.join("Cookies")
}
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn cookies_path(base: &std::path::Path) -> std::path::PathBuf {
    base.join("Network").join("Cookies")
}

/// mac 恢复对称清理域：根级 Cookies 与 auth 三件套同语义（快照缺失而数据目录
/// 现存 → 删除，防旧版快照/未登录快照恢复后残留上一账号会话）。Windows 侧
/// Cookies 随 Network/ 目录整体覆盖，无此残留面，维持原状。
#[cfg(target_os = "macos")]
const ROOT_COOKIES_FILES: [&str; 2] = ["Cookies", "Cookies-journal"];

/// 登录凭据域三件套（restore 侧对称清理用：快照缺失而数据目录现存 → 删除，
/// 防旧版快照恢复后残留上一账号凭据——Work 启动读 auth.v1.dat 优先于 Cookies）
const AUTH_FILES: [&str; 3] = ["auth.v1.dat", "auth.machine-id", "auth-profile-overlays.v1.dat"];

fn write_meta(slot_dir: &std::path::Path, detected_uid: Option<&str>) -> Result<(), String> {
    let meta = json!({
        "schemaVersion": 1,
        "layout": "electron-root",
        "created_at": crate::fs_utils::now_iso(),
        "savedAtMs": chrono::Utc::now().timestamp_millis(),
        // 保存时探测到的客户端身份（对齐 icube sidecar detectedUid，M-C3）：
        // restore 前据此可发现历史污染槽位（守卫上线前/fail-open 保存的快照）
        "detectedUid": detected_uid,
    });
    std::fs::write(
        slot_dir.join("snapshot_meta.json"),
        serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

/// 读取 electron-root 槽位 snapshot_meta.json 的（保存时间 ms, 最近一次切换验证失败 ms）。
/// 旧快照只有 created_at（RFC3339）→ 解析回填；缺失/损坏返回 (None, None)。
pub(crate) fn read_snapshot_meta(
    profiles_dir: &std::path::Path,
    slot: &str,
) -> (Option<i64>, Option<i64>) {
    let path = profiles_dir.join(slot).join("snapshot_meta.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (None, None);
    };
    let saved_ms = v
        .get("savedAtMs")
        .and_then(|x| x.as_i64())
        .or_else(|| {
            v.get("created_at")
                .and_then(|x| x.as_str())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp_millis())
        });
    (
        saved_ms,
        v.get("verifyFailedAtMs").and_then(|x| x.as_i64()),
    )
}

/// meta 写入目标（M-C2 修复）：主槽 snapshot_meta.json 优先，缺失时回退 .bak 槽
/// ——对齐读取侧（commands/qoder/accounts.rs 主槽双空回退 .bak）：经 .bak 恢复后
/// 标记若只写主槽会静默丢失，红色「快照异常」徽标漏报。两者皆缺 → None 静默跳过
fn meta_write_target(profiles_dir: &std::path::Path, slot: &str) -> Option<std::path::PathBuf> {
    let main = profiles_dir.join(slot).join("snapshot_meta.json");
    if main.exists() {
        return Some(main);
    }
    let bak = profiles_dir
        .join(format!("{slot}.bak"))
        .join("snapshot_meta.json");
    bak.exists().then_some(bak)
}

/// 标记 QoderWork 切换未确认登录；槽位快照存在才写，缺失静默跳过（主槽缺失回退 .bak）。
pub(crate) fn mark_snapshot_verify_failed(profiles_dir: &std::path::Path, slot: &str) {
    let Some(path) = meta_write_target(profiles_dir, slot) else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    obj.insert(
        "verifyFailedAtMs".into(),
        serde_json::json!(chrono::Utc::now().timestamp_millis()),
    );
    let _ = std::fs::write(&path, v.to_string());
}

/// 清除 QoderWork 切换验证失败标记。主槽与 .bak 回退槽都清（哪份快照被恢复过
/// 就清哪份，双槽幂等），对齐 mark 的回退链。
pub(crate) fn clear_snapshot_verify_failed(profiles_dir: &std::path::Path, slot: &str) {
    let candidates = [
        profiles_dir.join(slot).join("snapshot_meta.json"),
        profiles_dir
            .join(format!("{slot}.bak"))
            .join("snapshot_meta.json"),
    ];
    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(obj) = v.as_object_mut() else {
            continue;
        };
        if obj.remove("verifyFailedAtMs").is_some() {
            let _ = std::fs::write(&path, v.to_string());
        }
    }
}

/// 备份（根级白名单整项拷贝；Local State 与 Cookies 均缺失视为应用从未登录/启动）。
/// 身份防线说明：electron_root L2 守卫依赖 Cookies qoderuid 解密预探测（缺失时
/// fail-open），因此覆盖已有槽位前必须 rotate_bak 两代轮转，误覆盖可回退 .bak/.bak2
/// （对齐 icube/chromium/authfile 三布局）。
/// 2026-10-02 审查修复：未登录预检（Local State/Cookies 双缺）前移到 rotate_bak
/// 之前——否则失败路径已把上一代好快照轮转出主槽（resolve_slot 虽有 .bak 回退，
/// 连续两次失败会推到 .bak2，找回链路变长）；拷贝后二次校验保留为防御（文件
/// 拷贝中途消失等罕见态）。
pub fn backup_electron_root(sess: &Session, slot: &str, sink: &dyn ProgressSink) -> Result<(), String> {
    let src = sess.prof.data_dir.clone();
    if !src.exists() {
        return Err(format!(
            "{} 数据目录不存在（{}），应用可能从未启动",
            sess.prof.app_name,
            src.display()
        ));
    }
    if !src.join("Local State").exists() && !cookies_path(&src).exists() {
        return Err(format!(
            "{} 数据目录中未发现 Local State / Cookies（可能未登录），已取消备份",
            sess.prof.app_name
        ));
    }
    let dest = sess.prof.profiles_dir.join(slot);
    rotate_bak(&dest, slot, sink);
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let mut copied = 0usize;
    for item in ROOT_ITEMS {
        if copy_snapshot_item(&src.join(item), &dest.join(item)) {
            copied += 1;
        }
    }
    if !dest.join("Local State").exists() && !cookies_path(&dest).exists() {
        // 清理半成品快照，避免空槽位污染快照列表
        let _ = std::fs::remove_dir_all(&dest);
        return Err(format!(
            "{} 数据目录中未发现 Local State / Cookies（可能未登录），已取消备份",
            sess.prof.app_name
        ));
    }
    // detected_uid：save_identity_guard 一致分支记录的客户端身份（M-C3），
    // None = fail-open 保存（未登录/解密失败），meta 落 null
    write_meta(&dest, sess.detected_live_uid.as_deref())?;
    sink.step(
        "backup",
        StepStatus::Ok,
        &format!("已备份当前登录态到 {slot} ({copied} 项)"),
    );
    Ok(())
}

/// 恢复前完整性校验：leveldb CURRENT → MANIFEST 指向校验 + Cookies 存在性警告
///（对齐 chromium 布局 C3，单会话无 Profile 指针修复需求）
fn test_snapshot_integrity(src: &std::path::Path, app: &str, sink: &dyn ProgressSink) -> Result<(), String> {
    let ls_current = src.join("Local Storage").join("leveldb").join("CURRENT");
    if ls_current.exists() {
        let pointee = std::fs::read_to_string(&ls_current)
            .map_err(|e| e.to_string())?
            .trim()
            .to_string();
        let manifest = src.join("Local Storage").join("leveldb").join(&pointee);
        if !pointee.is_empty() && !manifest.exists() {
            return Err(format!(
                "快照 leveldb 损坏：CURRENT 指向的 {pointee} 不在快照内（槽位 {}）",
                src.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
    }
    if !cookies_path(src).exists() {
        sink.step(
            "restore",
            StepStatus::Warn,
            &format!("快照内未检测到 Cookies——该快照可能保存的是未登录状态，恢复后 {app} 将未登录"),
        );
    }
    // auth.v1.dat 缺失（未登录态快照 / 2026-10-04 白名单修复前的旧快照）：恢复侧
    // 对称清理会把数据目录现存的旧账号凭据一并删除，恢复后 {app} 未登录而非串号
    //（fail-open Warn 不 fatal——旧版快照合法存在，用户重登 + 重新保存即自愈）
    if !src.join("auth.v1.dat").exists() {
        sink.step(
            "restore",
            StepStatus::Warn,
            &format!(
                "快照内未检测到 auth.v1.dat（旧版快照或未登录态）——恢复后将清除当前登录凭据，{app} 可能需重新登录；重新登录后「保存当前登录态」即可补全快照"
            ),
        );
    }
    Ok(())
}

/// restore 前的快照身份自检（对齐 icube warn_if_slot_identity_mismatch，M-C3）：
/// 快照保存时探测到的客户端身份（detectedUid）与槽位账号不符 → Warn 提醒污染可能。
/// 仅主槽比对（.bak 是覆盖前的旧代，meta 代际不对应）；旧快照无 detectedUid 时
/// 静默放行；mismatch 只 Warn 不阻断——拦死会封死「切回该账号重新登录自救」的路
fn warn_if_slot_identity_mismatch(
    src: &std::path::Path,
    slot: &str,
    profiles_dir: &std::path::Path,
    sink: &dyn ProgressSink,
) {
    if src.file_name() != Some(std::ffi::OsStr::new(slot)) {
        return; // 回退自 .bak：不做代际比对
    }
    let Ok(text) = std::fs::read_to_string(profiles_dir.join(slot).join("snapshot_meta.json"))
    else {
        return; // 旧快照无 meta：静默放行
    };
    let Some(saved) = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("detectedUid").and_then(|x| x.as_str()).map(String::from))
    else {
        return;
    };
    if !saved.is_empty() && saved != slot {
        sink.step(
            "restore",
            StepStatus::Warn,
            &format!(
                "快照 {slot} 保存时检测到的客户端身份是账号 {saved}，与槽位账号不符，\
                 该快照可能已被其他账号的数据污染；建议恢复后重新登录并再次「保存当前登录态」覆盖修复"
            ),
        );
    }
}

/// 恢复（对称回写白名单项；Local State 必随 Cookies 一起回写，否则 cookie 无法解密）。
/// 恢复项计数写入 sess.last_restored_count（switch_flow 恢复后校验用，对齐 icube）
pub fn restore_electron_root(
    sess: &mut Session,
    slot: &str,
    sink: &dyn ProgressSink,
) -> Result<(), String> {
    let (src, _slot_label) = resolve_slot(sess, slot, sink)?;
    test_snapshot_integrity(&src, sess.prof.app_name, sink)?;
    warn_if_slot_identity_mismatch(&src, slot, &sess.prof.profiles_dir, sink);
    let dest = sess.prof.data_dir.clone();
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let mut restored = 0usize;
    for item in ROOT_ITEMS {
        if copy_snapshot_item(&src.join(item), &dest.join(item)) {
            restored += 1;
        }
    }
    // 登录凭据域对称清理（2026-10-04 切换无效根因修复）：快照不含而数据目录现存
    // → 删除。否则旧版快照（白名单修复前仅 6 项）恢复后，上一账号的 auth.v1.dat
    // 仍留在数据目录——Work 启动读它作登录真源，切了等于没切（switcher.log 实测：
    // 恢复 6 项成功、客户端仍登录原账号）。删除后 Work 回退 Cookies/登录页，可恢复
    for item in AUTH_FILES {
        if !src.join(item).exists() {
            let live = dest.join(item);
            if live.exists() {
                let _ = std::fs::remove_file(&live);
            }
        }
    }
    // mac：根级 Cookies 与 auth 同语义的对称清理（快照缺失而现存 → 删除）——
    // 防旧版快照/未登录快照恢复后残留上一账号会话；Windows 随 Network/ 整体
    // 覆盖无此面（见 ROOT_COOKIES_FILES 注释）
    #[cfg(target_os = "macos")]
    for item in ROOT_COOKIES_FILES {
        if !src.join(item).exists() {
            let live = dest.join(item);
            if live.exists() {
                let _ = std::fs::remove_file(&live);
            }
        }
    }
    sess.last_restored_count = restored as i64;
    sink.step(
        "restore",
        StepStatus::Ok,
        &format!("已恢复账号 {slot} 的登录态 ({restored} 项)"),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::switcher::test_io_lock;

    struct QuietSink;
    impl ProgressSink for QuietSink {
        fn step(&self, _: &str, _: StepStatus, _: &str) {}
    }

    /// 备份→恢复往返：根级白名单条目（Local State / Network/Cookies / leveldb /
    /// auth.v1.dat 三件套）完整落快照并对称回写
    #[test]
    fn backup_restore_roundtrip_root_items() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-electron-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("appdata");
        let profiles = base.join("profiles");
        std::fs::create_dir_all(data_dir.join("Network")).unwrap();
        std::fs::create_dir_all(data_dir.join("Local Storage").join("leveldb")).unwrap();
        std::fs::write(data_dir.join("Local State"), "{}").unwrap();
        std::fs::write(data_dir.join("Network").join("Cookies"), "cookie").unwrap();
        std::fs::write(data_dir.join("Local Storage").join("leveldb").join("CURRENT"), "MANIFEST-000001").unwrap();
        std::fs::write(data_dir.join("Local Storage").join("leveldb").join("MANIFEST-000001"), "m").unwrap();
        // 登录凭据三件套（2026-10-04 白名单修复：备份必须纳入登录真源 auth.v1.dat）
        std::fs::write(data_dir.join("auth.v1.dat"), "v10-cred").unwrap();
        std::fs::write(data_dir.join("auth.machine-id"), "mid").unwrap();
        std::fs::write(data_dir.join("auth-profile-overlays.v1.dat"), "ovl").unwrap();

        // 直接构造 Session 太重（依赖 profile_for），借 RunArgs → Session 走公共入口
        let args = crate::switcher::RunArgs {
            action: crate::switcher::Action::BackupCurrent,
            target_app: crate::switcher::TargetApp::QoderWork,
            user_id: Some("qd-test".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: base.clone(),
        };
        {
            let mut sess = crate::switcher::Session::new(&args);
            // 测试注入：数据目录/快照根指向临时路径
            sess.prof.data_dir = data_dir.clone();
            sess.prof.profiles_dir = profiles.clone();
            backup_electron_root(&sess, "qd-test", &QuietSink).unwrap();
            let slot = profiles.join("qd-test");
            assert!(slot.join("Local State").exists());
            assert!(slot.join("Network").join("Cookies").exists());
            assert!(slot.join("auth.v1.dat").exists(), "登录真源 auth.v1.dat 必须入快照");
            assert!(slot.join("auth.machine-id").exists());
            assert!(slot.join("auth-profile-overlays.v1.dat").exists());
            assert!(slot.join("snapshot_meta.json").exists());
            // 恢复：清空数据目录后回写
            std::fs::remove_dir_all(&data_dir).unwrap();
            sess.prof.data_dir = data_dir.clone();
            restore_electron_root(&mut sess, "qd-test", &QuietSink).unwrap();
            assert!(data_dir.join("Local State").exists());
            assert!(data_dir.join("Network").join("Cookies").exists());
            assert!(data_dir.join("Local Storage").join("leveldb").join("MANIFEST-000001").exists());
            assert_eq!(
                std::fs::read_to_string(data_dir.join("auth.v1.dat")).unwrap(),
                "v10-cred",
                "恢复后登录凭据与快照账号一致"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 2026-10-04 切换无效根因回归：旧版快照（仅 6 项、无 auth 三件套）恢复时，
    /// 数据目录现存的上一账号凭据必须被对称清理——否则 Work 启动仍读旧 auth.v1.dat
    /// （登录真源），恢复成功却「切了等于没切」（switcher.log 实测事故）
    #[test]
    fn restore_legacy_snapshot_cleans_stale_auth_files() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-electron-root-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("appdata");
        let profiles = base.join("profiles");
        // 旧版快照：仅 Local State / Cookies（无 auth 三件套）
        let slot = profiles.join("qd-old");
        std::fs::create_dir_all(slot.join("Network")).unwrap();
        std::fs::write(slot.join("Local State"), "{}").unwrap();
        std::fs::write(slot.join("Network").join("Cookies"), "cookie-old").unwrap();
        // 数据目录：登录着别的账号（凭据三件套现存）
        std::fs::create_dir_all(data_dir.join("Network")).unwrap();
        std::fs::write(data_dir.join("Local State"), "{}").unwrap();
        std::fs::write(data_dir.join("Network").join("Cookies"), "cookie-live").unwrap();
        std::fs::write(data_dir.join("auth.v1.dat"), "v10-stale").unwrap();
        std::fs::write(data_dir.join("auth.machine-id"), "mid").unwrap();
        std::fs::write(data_dir.join("auth-profile-overlays.v1.dat"), "ovl").unwrap();

        let args = crate::switcher::RunArgs {
            action: crate::switcher::Action::Switch,
            target_app: crate::switcher::TargetApp::QoderWork,
            user_id: Some("qd-old".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: base.clone(),
        };
        let mut sess = crate::switcher::Session::new(&args);
        sess.prof.data_dir = data_dir.clone();
        sess.prof.profiles_dir = profiles;
        restore_electron_root(&mut sess, "qd-old", &QuietSink).unwrap();
        assert!(
            !data_dir.join("auth.v1.dat").exists(),
            "旧快照恢复后残留的旧账号凭据必须被清理（切换无效根因）"
        );
        assert!(!data_dir.join("auth.machine-id").exists());
        assert!(!data_dir.join("auth-profile-overlays.v1.dat").exists());
        // 快照域内条目照常回写
        assert_eq!(std::fs::read_to_string(data_dir.join("Network").join("Cookies")).unwrap(), "cookie-old");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 未登录（无 Local State 且无 Cookies）→ 备份报错且不残留半成品槽位
    #[test]
    fn backup_rejects_when_never_logged_in() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-electron-root-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("appdata");
        let profiles = base.join("profiles");
        std::fs::create_dir_all(&data_dir).unwrap();
        let args = crate::switcher::RunArgs {
            action: crate::switcher::Action::BackupCurrent,
            target_app: crate::switcher::TargetApp::QoderWork,
            user_id: Some("qd-test".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: base.clone(),
        };
        let mut sess = crate::switcher::Session::new(&args);
        sess.prof.data_dir = data_dir;
        sess.prof.profiles_dir = profiles.clone();
        let err = backup_electron_root(&sess, "qd-test", &QuietSink).unwrap_err();
        assert!(err.contains("未发现 Local State / Cookies"), "实际: {err}");
        assert!(!profiles.join("qd-test").exists(), "半成品快照应被清理");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 捕获进度步的 sink（身份 mismatch Warn 断言用）
    struct CaptureSink(std::sync::Mutex<Vec<(String, StepStatus, String)>>);
    impl ProgressSink for CaptureSink {
        fn step(&self, stage: &str, status: StepStatus, msg: &str) {
            self.0.lock().unwrap().push((stage.to_string(), status, msg.to_string()));
        }
    }

    /// 3.8.5 审查修复（M-C2）：主槽 meta 缺失时 mark/clear 回退 {slot}.bak——
    /// rotate_bak 后主槽不存在、切换实际经 .bak 恢复的场景，失败徽标不再漏报
    #[test]
    fn mark_clear_verify_failed_bak_fallback() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-er-vmk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let profiles = base.join("profiles");
        // 仅 .bak 回退槽有 meta（meta 在槽目录内，rotate 时随目录迁入 .bak）
        std::fs::create_dir_all(profiles.join("qd-a.bak")).unwrap();
        std::fs::write(
            profiles.join("qd-a.bak").join("snapshot_meta.json"),
            r#"{"schemaVersion":1,"layout":"electron-root","detectedUid":"qd-a"}"#,
        )
        .unwrap();
        mark_snapshot_verify_failed(&profiles, "qd-a");
        assert!(
            read_snapshot_meta(&profiles, "qd-a.bak").1.is_some(),
            "mark 应落 .bak 回退槽"
        );
        // 双槽并存：主槽优先（不重复写 .bak）
        std::fs::create_dir_all(profiles.join("qd-a")).unwrap();
        std::fs::write(
            profiles.join("qd-a").join("snapshot_meta.json"),
            r#"{"schemaVersion":1,"layout":"electron-root"}"#,
        )
        .unwrap();
        mark_snapshot_verify_failed(&profiles, "qd-a");
        assert!(read_snapshot_meta(&profiles, "qd-a").1.is_some());
        // clear 双槽幂等清除
        clear_snapshot_verify_failed(&profiles, "qd-a");
        assert!(read_snapshot_meta(&profiles, "qd-a").1.is_none());
        assert!(read_snapshot_meta(&profiles, "qd-a.bak").1.is_none());
        // 两候选均无 meta：静默不 panic
        mark_snapshot_verify_failed(&profiles, "qd-none");
        clear_snapshot_verify_failed(&profiles, "qd-none");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 3.8.5 审查修复（M-C3）：restore 前身份校验三分支——meta detectedUid 与槽位
    /// 不符 → Warn 不阻断；回退自 .bak（src 槽名≠目标）跳过比对；旧快照无
    /// detectedUid 静默放行（对齐 icube warn_if_slot_identity_mismatch）
    #[test]
    fn snapshot_identity_mismatch_warn() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-er-mis-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let profiles = base.join("profiles");
        let data_dir = base.join("appdata");
        std::fs::create_dir_all(&data_dir).unwrap();
        let args = crate::switcher::RunArgs {
            action: crate::switcher::Action::Switch,
            target_app: crate::switcher::TargetApp::QoderWork,
            user_id: Some("qd-a".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: base.clone(),
        };
        let mut sess = crate::switcher::Session::new(&args);
        sess.prof.data_dir = data_dir;
        sess.prof.profiles_dir = profiles.clone();
        let slot_dir = profiles.join("qd-a");
        std::fs::create_dir_all(&slot_dir).unwrap();
        // 污染快照：保存时探测身份是 qd-b
        std::fs::write(
            slot_dir.join("snapshot_meta.json"),
            r#"{"schemaVersion":1,"layout":"electron-root","detectedUid":"qd-b"}"#,
        )
        .unwrap();
        let sink = CaptureSink(Default::default());
        warn_if_slot_identity_mismatch(&slot_dir, "qd-a", &sess.prof.profiles_dir, &sink);
        assert!(
            sink.0
                .lock()
                .unwrap()
                .iter()
                .any(|(_, st, m)| *st == StepStatus::Warn && m.contains("与槽位账号不符")),
            "mismatch 必须 Warn"
        );
        // 回退自 .bak（src 槽名≠目标 slot）：跳过代际比对
        let sink2 = CaptureSink(Default::default());
        warn_if_slot_identity_mismatch(&profiles.join("qd-a.bak"), "qd-a", &sess.prof.profiles_dir, &sink2);
        assert!(sink2.0.lock().unwrap().is_empty(), "回退代际不做比对");
        // 旧快照无 detectedUid：静默放行
        std::fs::write(
            slot_dir.join("snapshot_meta.json"),
            r#"{"schemaVersion":1,"layout":"electron-root"}"#,
        )
        .unwrap();
        let sink3 = CaptureSink(Default::default());
        warn_if_slot_identity_mismatch(&slot_dir, "qd-a", &sess.prof.profiles_dir, &sink3);
        assert!(sink3.0.lock().unwrap().is_empty(), "无 detectedUid 静默放行");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 二次保存触发两代轮转：<slot>.bak 保留上一代快照（Work 无 live 身份守卫，
    /// 误覆盖场景下 .bak 是唯一找回手段——对齐 icube/chromium/authfile）
    #[test]
    fn second_backup_rotates_previous_slot() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-electron-root-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("appdata");
        let profiles = base.join("profiles");
        std::fs::create_dir_all(data_dir.join("Network")).unwrap();
        std::fs::write(data_dir.join("Local State"), "v1").unwrap();
        std::fs::write(data_dir.join("Network").join("Cookies"), "cookie-v1").unwrap();
        let args = crate::switcher::RunArgs {
            action: crate::switcher::Action::BackupCurrent,
            target_app: crate::switcher::TargetApp::QoderWork,
            user_id: Some("qd-test".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: base.clone(),
        };
        let mut sess = crate::switcher::Session::new(&args);
        sess.prof.data_dir = data_dir.clone();
        sess.prof.profiles_dir = profiles.clone();
        backup_electron_root(&sess, "qd-test", &QuietSink).unwrap();
        // 模拟登录态变化后再次保存
        std::fs::write(&data_dir.join("Local State"), "v2").unwrap();
        backup_electron_root(&sess, "qd-test", &QuietSink).unwrap();
        assert_eq!(
            std::fs::read_to_string(profiles.join("qd-test").join("Local State")).unwrap(),
            "v2",
            "主槽应为最新快照"
        );
        assert_eq!(
            std::fs::read_to_string(profiles.join("qd-test.bak").join("Local State")).unwrap(),
            "v1",
            ".bak 应保留上一代快照"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 2026-10-02 审查修复回归：未登录预检（Local State/Cookies 双缺）必须发生在
    /// rotate_bak 之前——失败路径不得把主槽/.bak 的既有快照轮转出去（否则连续两次
    /// 失败会把好快照推到 .bak2，找回链路变长）
    #[test]
    fn backup_precheck_preserves_existing_slots_on_failure() {
        let _guard = test_io_lock();
        let base = std::env::temp_dir().join(format!("sw-electron-root-pre-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("appdata");
        let profiles = base.join("profiles");
        // 数据目录存在但为「未登录」态（无 Local State / 无 Network\Cookies）
        std::fs::create_dir_all(&data_dir).unwrap();
        // 预置既有好快照：主槽 + .bak
        std::fs::create_dir_all(profiles.join("qd-test").join("Network")).unwrap();
        std::fs::write(profiles.join("qd-test").join("Local State"), "good").unwrap();
        std::fs::write(profiles.join("qd-test").join("Network").join("Cookies"), "c-good").unwrap();
        std::fs::create_dir_all(profiles.join("qd-test.bak")).unwrap();
        std::fs::write(profiles.join("qd-test.bak").join("Local State"), "old").unwrap();

        let args = crate::switcher::RunArgs {
            action: crate::switcher::Action::BackupCurrent,
            target_app: crate::switcher::TargetApp::QoderWork,
            user_id: Some("qd-test".into()),
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: base.clone(),
        };
        let mut sess = crate::switcher::Session::new(&args);
        sess.prof.data_dir = data_dir;
        sess.prof.profiles_dir = profiles.clone();
        let err = backup_electron_root(&sess, "qd-test", &QuietSink).unwrap_err();
        assert!(err.contains("未发现 Local State / Cookies"), "实际: {err}");
        // 关键断言：主槽与 .bak 内容原样保留（未被轮转/清空）
        assert_eq!(
            std::fs::read_to_string(profiles.join("qd-test").join("Local State")).unwrap(),
            "good",
            "未登录预检失败时主槽快照不得被轮转"
        );
        assert_eq!(
            std::fs::read_to_string(profiles.join("qd-test.bak").join("Local State")).unwrap(),
            "old",
            ".bak 亦不得被波及"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
