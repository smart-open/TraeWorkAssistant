//! WorkBuddy 桌面端 auth 文件路径解析（5.13.2 迁址适配）。
//!
//! WorkBuddy 5.13.2 起把桌面登录凭据从旧布局
//! `%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\workbuddy-desktop.info`
//! 迁到共享数据目录下的 `auth` 子目录：`~/.workbuddy/auth/workbuddy-desktop.info`。
//! 客户端迁址后旧文件原地保留且不再更新，仍按旧路径读写的工具会把陈旧文件当成现场。
//!
//! 布局判定镜像客户端 `app.asar`（`main/auth-storage-paths.js::resolveAuthFileForSyncRead`）：
//! 新位置存在 auth 文件、`.logged-out` 登出标记或 `.migrated` 迁移标记之一即视为新布局，
//! 否则维持旧布局（兼容 5.13.1 及更早客户端）。WorkBuddy AI / CodeBuddy AI 不参与迁址，
//! 仍使用旧目录（其 auth 文件名独立）。
//!
//! 范围与已知边界：
//! - 只有国内版 WorkBuddy 参与迁址。国内 CodeBuddy（WorkBuddy Code）的登录真源是自身
//!   `state.vscdb`，不写也不以该共享 auth 文件为登录驱动：切换/保存的身份与确认均走
//!   vscdb（恢复跳过 L1、确认不检查 auth）；其环境检测的 uid/昵称展示复用 WorkBuddy
//!   的共享账号身份，快照里可选的 L1 共享 auth 备份也随 WorkBuddy 布局解析。
//! - 降级边界：已迁址的机器若回退到 ≤5.13.1，新布局的 auth/`.migrated`/`.logged-out`
//!   证据仍在，本模块仍选新布局，但旧客户端只读旧路径，切换会再次失效；此时需升级回
//!   5.13.2+，或清理新布局证据后才能回到旧布局。从未迁址的机器保持旧布局行为。
//! - 解析按一次运行粒度：`switcher::Session` 在构造时缓存 `(auth_dir, auth_file)`；
//!   若运行中途客户端才完成迁址，本次运行仍写旧路径，需重新发起切换才会重新解析。
//!
//! 唯一事实来源：switcher（快照/恢复/校验）、commands（环境检测/扫描/续期/重置）、
//! tasks（凭证读取）统一经本模块解析，避免多处各写一套路径判断。

use std::path::{Path, PathBuf};

/// WorkBuddy 国内版 desktop auth 文件名（新旧布局同名）。
pub(crate) const WB_AUTH_FILE_NAME: &str = "workbuddy-desktop.info";

/// 客户端迁址成功后写在新 auth 文件旁的迁移标记后缀（内容含 result/version/appVersion）。
const MIGRATED_SUFFIX: &str = ".migrated";
/// 客户端登出标记后缀（新布局下写在 `~/.workbuddy/auth/<file>.logged-out`）。
const LOGGED_OUT_SUFFIX: &str = ".logged-out";

/// 在路径末尾追加后缀（OsString 拼接，避免 display()/lossy 破坏非 UTF-8 路径）。
fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(suffix);
    PathBuf::from(p)
}

/// 用户主目录：Windows 优先 USERPROFILE，其它平台 / 环境变量缺失时用 HOME 兜底。
fn home_dir() -> Option<PathBuf> {
    for key in ["USERPROFILE", "HOME"] {
        if let Some(v) = std::env::var_os(key) {
            if !v.is_empty() {
                return Some(PathBuf::from(v));
            }
        }
    }
    None
}

/// 旧布局 auth 目录（≤5.13.1 的 WorkBuddy，以及不参与本次迁址的 WorkBuddy AI / CodeBuddy AI）。
///
/// Windows：`%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth`（LOCALAPPDATA 缺失时
/// 按原实现由 `%USERPROFILE%\AppData\Local` 推导，两者皆缺才保留相对路径兜底）；
/// macOS/Linux 对齐客户端 `resolveLegacyAuthStorageDirectory` 的同名布局。
pub(crate) fn legacy_auth_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local)
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth");
            }
        }
        if let Some(home) = home_dir() {
            return home
                .join("AppData")
                .join("Local")
                .join("CodeBuddyExtension")
                .join("Data")
                .join("Public")
                .join("auth");
        }
        PathBuf::from("CodeBuddyExtension")
            .join("Data")
            .join("Public")
            .join("auth")
    }
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .map(|h| {
                h.join("Library")
                    .join("Application Support")
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth")
            })
            .unwrap_or_else(|| {
                PathBuf::from("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth")
            })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        home_dir()
            .map(|h| {
                h.join(".local")
                    .join("share")
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth")
            })
            .unwrap_or_else(|| {
                PathBuf::from("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth")
            })
    }
}

/// 5.13.2+ 新布局 auth 目录：`%USERPROFILE%\.workbuddy\auth`（各平台 `~/.workbuddy/auth`）。
///
/// 与 `commands::workbuddy::common::wb_data_dir()` / `switcher::profile` 的 WorkBuddy
/// 共享数据目录 `~/.workbuddy` 同源（既有代码统一用 USERPROFILE 推导）。
/// 客户端 daemon 另支持 `WORKBUDDY_CONFIG_DIR` 重定位共享数据目录；本工具其它 WorkBuddy
/// 路径（storage/skeleton、日志、会话）均固定 `~/.workbuddy`，故此处保持同一口径，
/// 不单独为 auth 引入半套重定位。
pub(crate) fn shared_auth_dir() -> PathBuf {
    home_dir().unwrap_or_default().join(".workbuddy").join("auth")
}

/// 旧布局 auth 文件（完整路径）。
pub(crate) fn legacy_auth_file() -> PathBuf {
    legacy_auth_dir().join(WB_AUTH_FILE_NAME)
}

/// 5.13.2+ 新布局 auth 文件（完整路径）。
pub(crate) fn shared_auth_file() -> PathBuf {
    shared_auth_dir().join(WB_AUTH_FILE_NAME)
}

/// 新布局是否已经生效（镜像客户端同步读取的判定，零 IO 之外只做三次存在性检查）：
/// 新 auth 文件存在（已登录 / 已有会话）、新 `.logged-out` 存在（已在新布局登出）或
/// 新 `.migrated` 迁移标记存在（客户端已尝试迁移，即使 result=none/logged-out）。
///
/// 只有新目录本身存在不算数：5.13.2 建目录后迁移可能尚未发生，或目录只是残留空壳。
fn shared_layout_active(shared_file: &Path) -> bool {
    shared_file.exists()
        || suffixed(shared_file, LOGGED_OUT_SUFFIX).exists()
        || suffixed(shared_file, MIGRATED_SUFFIX).exists()
}

/// 布局解析核心（可注入目录，便于单测）：
/// 新布局已生效 → `(shared_dir, shared_file)`；否则 → `(legacy_dir, legacy_file)`。
pub(crate) fn resolve_auth_location(
    legacy_dir: &Path,
    shared_dir: &Path,
) -> (PathBuf, PathBuf) {
    let shared_file = shared_dir.join(WB_AUTH_FILE_NAME);
    if shared_layout_active(&shared_file) {
        (shared_dir.to_path_buf(), shared_file)
    } else {
        (legacy_dir.to_path_buf(), legacy_dir.join(WB_AUTH_FILE_NAME))
    }
}

/// WorkBuddy 国内版当前生效的 auth（目录, 文件）。
pub(crate) fn auth_location() -> (PathBuf, PathBuf) {
    resolve_auth_location(&legacy_auth_dir(), &shared_auth_dir())
}

/// WorkBuddy 国内版当前生效的 auth 文件。
pub(crate) fn resolved_auth_file() -> PathBuf {
    auth_location().1
}

/// 清理类操作（环境重置 / 彻底登出）需要覆盖的全部 WorkBuddy 国内版默认 auth 文件：
/// 新布局与旧布局各一份——迁移后旧文件是残留，同样应被清掉；新布局尚未建立时删除
/// 旧文件保持原有行为。
pub(crate) fn all_default_auth_files() -> Vec<PathBuf> {
    let mut files = vec![shared_auth_file(), legacy_auth_file()];
    files.dedup();
    files
}

/// Windows 路径比较（大小写不敏感、分隔符归一、忽略末尾分隔符）；其它平台按 Path 相等。
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        fn norm(p: &Path) -> String {
            p.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        }
        norm(a) == norm(b)
    } else {
        a == b
    }
}

/// 人工覆盖值解析核心（可注入默认路径，便于单测）：
/// 仅当覆盖值等于旧布局默认路径（历史环境配置页把自动探测结果保存成了“人工路径”引脚）
/// 且默认布局已切到新位置时，跟随默认布局；其它人工自定义路径原样尊重。
fn resolve_override_from(raw: &str, legacy_file: &Path, default_file: &Path) -> PathBuf {
    let p = PathBuf::from(raw.trim());
    if same_path(&p, legacy_file) {
        default_file.to_path_buf()
    } else {
        p
    }
}

/// auth 文件生效路径：`wb_auth_file_path` 人工指定优先（沿用既有语义），空/缺失回退
/// 布局解析；历史自动回填的旧默认路径引脚在客户端已迁址时随新布局解析（不再死盯旧文件）。
pub(crate) fn resolve_auth_override(override_path: Option<&str>) -> PathBuf {
    let default_file = resolved_auth_file();
    match override_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => resolve_override_from(raw, &legacy_auth_file(), &default_file),
        None => default_file,
    }
}

/// `settings_get` 返回给前端的生效路径：把历史自动回填的旧默认路径引脚归一为当前
/// 默认路径（仅内存归一，不写库；用户后续保存配置时自然落库新路径）。其它值不变。
pub(crate) fn effective_auth_setting(setting: Option<&str>) -> Option<String> {
    let raw = setting?;
    if raw.trim().is_empty() {
        return Some(raw.to_string());
    }
    Some(resolve_auth_override(Some(raw)).to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-paths-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 旧布局_无新布局证据时保持旧路径() {
        let base = tmp("legacy-only");
        let legacy = base.join("legacy");
        let shared = base.join("shared");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(WB_AUTH_FILE_NAME), r#"{"account":{"uid":"old"}}"#).unwrap();
        let (dir, file) = resolve_auth_location(&legacy, &shared);
        assert_eq!(dir, legacy);
        assert_eq!(file, legacy.join(WB_AUTH_FILE_NAME));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 新布局_仅新建目录不算迁址证据() {
        let base = tmp("empty-shared");
        let legacy = base.join("legacy");
        let shared = base.join("shared");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(legacy.join(WB_AUTH_FILE_NAME), "{}").unwrap();
        let (dir, _) = resolve_auth_location(&legacy, &shared);
        assert_eq!(dir, legacy, "空的新 auth 目录不足以证明客户端已迁址");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 新布局_新旧文件并存时以新位置为准() {
        let base = tmp("both");
        let legacy = base.join("legacy");
        let shared = base.join("shared");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        // 迁移后旧文件原地保留且不再更新——必须忽略它选新文件
        std::fs::write(legacy.join(WB_AUTH_FILE_NAME), r#"{"account":{"uid":"stale"}}"#).unwrap();
        std::fs::write(shared.join(WB_AUTH_FILE_NAME), r#"{"account":{"uid":"live"}}"#).unwrap();
        let (dir, file) = resolve_auth_location(&legacy, &shared);
        assert_eq!(dir, shared);
        assert_eq!(file, shared.join(WB_AUTH_FILE_NAME));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 新布局_仅迁移标记或仅登出标记也选新位置() {
        for (suffix, tag) in [(MIGRATED_SUFFIX, "migrated"), (LOGGED_OUT_SUFFIX, "logged-out")] {
            let base = tmp(tag);
            let legacy = base.join("legacy");
            let shared = base.join("shared");
            std::fs::create_dir_all(&legacy).unwrap();
            std::fs::create_dir_all(&shared).unwrap();
            std::fs::write(legacy.join(WB_AUTH_FILE_NAME), "{}").unwrap();
            std::fs::write(suffixed(&shared.join(WB_AUTH_FILE_NAME), suffix), "{}").unwrap();
            let (dir, file) = resolve_auth_location(&legacy, &shared);
            assert_eq!(dir, shared, "{tag}: {suffix} 应视为已迁址");
            assert_eq!(file, shared.join(WB_AUTH_FILE_NAME));
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn 人工覆盖_自定义路径始终尊重() {
        let base = tmp("custom");
        let legacy_file = base.join("legacy").join(WB_AUTH_FILE_NAME);
        let default_file = base.join("shared").join(WB_AUTH_FILE_NAME);
        let custom = base.join("custom").join("my-wb.info");
        assert_eq!(
            resolve_override_from(&custom.to_string_lossy(), &legacy_file, &default_file),
            custom,
            "非旧默认路径的人工覆盖不得被布局解析改写"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 人工覆盖_旧默认路径引脚随迁址在内存中归一() {
        let base = tmp("pinned");
        let legacy_file = base.join("legacy").join(WB_AUTH_FILE_NAME);
        let default_file = base.join("shared").join(WB_AUTH_FILE_NAME);
        let pinned = legacy_file.to_string_lossy().into_owned();
        assert_eq!(
            resolve_override_from(&pinned, &legacy_file, &default_file),
            default_file,
            "历史自动回填的旧默认路径引脚应跟随新布局"
        );
        // 未迁址时 default_file == legacy_file：旧引脚原样等于旧默认
        assert_eq!(
            resolve_override_from(&pinned, &legacy_file, &legacy_file),
            legacy_file
        );
        // Windows 下大小写/斜杠差异同样识别为旧默认路径
        #[cfg(windows)]
        {
            let alt = pinned.replace('\\', "/").to_uppercase();
            assert_eq!(
                resolve_override_from(&alt, &legacy_file, &default_file),
                default_file,
                "大小写/分隔符归一后仍应识别旧默认引脚"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 环境重置候选覆盖新旧两处() {
        let files = all_default_auth_files();
        let shared = shared_auth_file();
        let legacy = legacy_auth_file();
        assert!(files.iter().any(|p| p == &shared), "必须覆盖 ~/.workbuddy/auth 新位置");
        assert!(files.iter().any(|p| p == &legacy), "必须覆盖旧布局残留文件");
    }
}
