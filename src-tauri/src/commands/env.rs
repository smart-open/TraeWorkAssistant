use serde::Serialize;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, State};

use crate::state::AppState;

#[derive(Serialize)]
pub struct EnvStatus {
    pub installed: bool,
    pub running: bool,
    pub version: Option<String>,
    pub path: Option<String>,
}

// 以下命令含耗时操作（注册表全量搜索、PowerShell 进程调用、最多 5s 的进程关闭轮询），
// 一律标记 async 派发到线程池执行，避免阻塞 UI 主线程（与 updater 冻结修复同因）。

#[tauri::command]
pub fn open_trae_website(_app: AppHandle) -> Result<(), String> {
    Command::new("cmd")
        .args(["/c", "start", "https://www.trae.cn"])
        .creation_flags(0x08000000)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 检测 Trae 客户端（双应用合并后唯一客户端）。
/// 原 `env_check`（Trae Work 域）已随双应用合并退役，本命令为唯一 Trae 环境入口。
#[tauri::command(async)]
pub fn env_check_trae_cn(_app: AppHandle, state: State<AppState>) -> EnvStatus {
    let loc = app_locate_inner(&state, "trae");
    EnvStatus {
        installed: loc.exe.is_some(),
        running: is_running_cn(),
        version: loc.version,
        path: loc.exe,
    }
}

/// 打开 Trae 客户端（双应用合并后唯一客户端）。传入 proxy_port（代理运行中）时以
/// `--proxy-server` 启动，让 Trae 的流量走本地 MITM 代理（捕获账号/观察请求）。
#[tauri::command(async)]
pub fn open_trae_cn_app(_app: AppHandle, state: State<AppState>, proxy_port: Option<u16>) -> Result<(), String> {
    let loc = app_locate_inner(&state, "trae");
    let exe = loc
        .exe
        .ok_or("未检测到 Trae 安装，请在「环境配置」中指定 Trae 安装路径")?;
    persist_detected_path(&state, "trae_cn_path", &exe);
    // 直开前清理可能指向已停止本地代理的残留系统代理
    if proxy_port.is_none() {
        crate::commands::proxy::cleanup_stale_local_proxy(&state);
    }
    // Electron 单实例：已运行的窗口会忽略新启动参数，注入代理前先三级关闭现有进程确保生效
    if proxy_port.is_some() {
        crate::commands::process::graceful_kill_app("Trae")?;
    }
    // Agent 窗口修正（2026-10-14 合并版实测）：启动窗口类型取 live storage.json 的
    // runtimeWindow.lastTask（缺省回落 Agent）。客户端未运行时补丁为 Agent，保证
    // 顶部打开与切换恢复两条路径恒开 Agent 窗口；运行中不写（退出时会被客户端
    // 自身状态覆盖，写了也无效）。
    if !is_running_cn() {
        // 复用 app_locate 的 user_data_dir（与 app_profile/档案表同源，
        // 审查修复 2026-10-14：原手拼 %APPDATA%\Trae CN 为第三处硬编码）
        let live_dir = std::path::PathBuf::from(&loc.user_data_dir);
        // best-effort 不阻断打开，但失败落日志（与 restore 路径的 Warn 口径一致，
        // 便于 storage.json 异常时排查「为何开的是 IDE 窗口」）
        if let Err(e) = crate::switcher::icube::apply_agent_window_fixup(&live_dir) {
            crate::fs_utils::app_log_default(&format!("Agent 窗口修正失败（打开路径）: {e}"));
        }
    }
    let mut cmd = Command::new(&exe);
    // 子进程收口（macOS 审查 #2）：同 open_doubao_app
    cmd.creation_flags(0x0800_0000);
    if let Some(port) = proxy_port {
        cmd.arg(format!("--proxy-server=http://127.0.0.1:{port}"));
    }
    // 静默子进程 stdio：客户端自身日志不混入应用控制台（客户端有自己的日志文件）
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("启动 Trae 失败: {e}"))?;
    Ok(())
}

/// exe 路径持久化兜底（F-47）：自动探测成功时把结果写入 app_settings.json，
/// 之后即使注册表/默认目录变化，也能用上次成功的路径直接启动。
/// 用户手动指定（设置页）优先级更高，且仅在探测值与存量值不同时写盘。
fn persist_detected_path(state: &State<AppState>, key: &str, exe: &str) {
    // SQLite 化（P2）：app_settings 入 kv 文档；
    // 原子读-改-写（审查修复）：两段式 kv_get→kv_set 并发窗口内他方键
    // （如用户同时保存设置面板）会被旧快照整体覆盖丢失
    let store = crate::store::db(&state.data_dir);
    let result = store.kv_update("app_settings", |current| {
        let changed = current
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| s != exe)
            .unwrap_or(true);
        if changed {
            if let Some(obj) = current.as_object_mut() {
                obj.insert(key.to_string(), serde_json::json!(exe));
            }
        }
        // 无变化不写盘（仅在探测值变化时写盘，语义不变）
        Ok::<_, String>(changed)
    });
    // 审查修复（M13）：写失败原被 `let _` 吞掉——探测路径持久化兜底失效
    // （注册表/默认目录变化后无法用上次成功路径启动）且无迹可循，落 app.log 留痕
    if let Err(e) = result {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("app_settings 写入失败（探测路径 {key} 持久化兜底失效）: {e}"),
        );
    }
}

/// exe 文件版本（ProductVersion 优先，回退 FileVersion）——qoder_env_check 复用。
/// 原实现每次都 spawn powershell 读 VersionInfo（单次实测 1.2s+），而概览页 / 顶栏 /
/// 环境页在同一轮界面切换里会对同一个 exe 重复问；现改为三级：
/// 进程内按 (路径, mtime, 大小) 缓存 → 直读 PE 版本资源（`pe_version` 模块，微秒级）→
/// 读不到再回退原 powershell 实现（非 PE / 无版本资源 / 权限受限时兜底）。
pub(crate) fn version_of(path: &str) -> Option<String> {
    version_cached(path, || {
        crate::pe_version::product_or_file_version(path)
            .or_else(|| powershell_version_of(path))
            .map(normalize_version)
    })
}

/// 原实现（保留作 PE 资源读取失败时的兜底）：ProductVersion 优先，缺失回退 FileVersion。
/// 实测 Electron 系客户端两者差异巨大（CodeBuddy CN.exe FileVersion=1.106.1.0 而
/// ProductVersion=4.12.0），
/// 旧版恒读 FileVersion 导致顶栏版本显示为构建号而非产品版本
fn powershell_version_of(path: &str) -> Option<String> {
    let ps = format!(
        "$v=(Get-Item '{}').VersionInfo; if ($v.ProductVersion) {{ $v.ProductVersion }} else {{ $v.FileVersion }}",
        path.replace('\'', "''")
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .creation_flags(0x08000000)
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 版本串归一化：4 段式去掉末尾冗余 ".0"（WorkBuddy 5.4.7.0 → 5.4.7）；
/// 3 段式保持原样（CodeBuddy 4.12.0 不能截成 4.12）
fn normalize_version(s: String) -> String {
    if s.matches('.').count() == 3 && s.ends_with(".0") {
        s[..s.len() - 2].to_string()
    } else {
        s
    }
}

/// 版本缓存条目：(mtime 毫秒, 文件大小) → 版本串（None 也缓存，避免反复读无版本资源的文件）
type VersionEntry = (u64, u64, Option<String>);

fn version_cache() -> &'static Mutex<HashMap<String, VersionEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, VersionEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 文件「版本是否变化」指纹（mtime + 大小）；取不到（文件不存在/无权限）时不做缓存
fn file_stamp(path: &str) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

/// 版本读取的记忆化：指纹（路径 + mtime + 大小）未变则直接返回缓存，否则 `compute` 后写回
/// （None 同样缓存，避免反复读无版本资源的文件）；文件 stat 不到时不缓存，每次重试。
fn version_cached(path: &str, compute: impl FnOnce() -> Option<String>) -> Option<String> {
    let key = path.to_ascii_lowercase();
    let stamp = file_stamp(path);
    if let Some(stamp) = stamp {
        let guard = version_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((mtime, len, v)) = guard.get(&key) {
            if (*mtime, *len) == stamp {
                return v.clone();
            }
        }
    }
    let v = compute();
    if let Some((mtime, len)) = stamp {
        let mut guard = version_cache().lock().unwrap_or_else(|e| e.into_inner());
        // 防御：键集合本应有界（客户端 exe 数量级），异常膨胀时整体清空重来
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(key, (mtime, len, v.clone()));
    }
    v
}

/// Trae 客户端进程检测：原 tasklist 子进程（单次实测 ~260ms）改为 sysinfo 进程表
/// 枚举 + 短 TTL 复用（见 `switcher::proc::any_running`）
fn is_running_cn() -> bool {
    crate::switcher::proc::any_running(&["Trae CN"])
}

// ── F-01：安装位置自动识别 app_locate（跨应用通用，四级探测）────────────────
// 探测顺序：用户手动指定（app_settings.json 持久化值）→ 默认路径候选 → 注册表卸载键
// → 运行进程反查（F-45 对齐全库原有语义：默认路径优先、注册表兜底）。
// 方案依据 doubao-trae-switch-plan.md §1.3 / workbuddy-switch-plan.md §2.1。

#[derive(Serialize)]
pub struct AppLocate {
    /// 应用标识：trae | doubao | workbuddy
    pub app: String,
    pub exe: Option<String>,
    pub user_data_dir: String,
    pub version: Option<String>,
    /// settings | registry | default | process | not_found
    pub source: String,
}

struct AppProfile {
    display: &'static str,
    /// 注册表 DisplayName 匹配片段（按顺序尝试，大小写不敏感）
    reg_patterns: &'static [&'static str],
    /// 注册表 InstallLocation 下尝试的 exe 名
    reg_exe_names: &'static [&'static str],
    exe_candidates: &'static [&'static str],
    /// 进程名（不带 .exe）
    proc_names: &'static [&'static str],
    user_data_dir: String,
    /// 设置页手动路径的 settings 键（无则跳过 settings 级）
    settings_key: Option<&'static str>,
}

fn app_profile(target_app: Option<&str>) -> AppProfile {
    let key = target_app.unwrap_or("trae").to_lowercase();
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    match key.as_str() {
        "doubao" => AppProfile {
            display: "豆包",
            reg_patterns: &["Doubao", "豆包"],
            reg_exe_names: &["Doubao.exe"],
            exe_candidates: &[
                "%LOCALAPPDATA%\\Doubao\\Application\\Doubao.exe",
                "%ProgramFiles%\\Doubao\\Application\\Doubao.exe",
            ],
            proc_names: &["Doubao"],
            user_data_dir: format!("{local}\\Doubao\\User Data"),
            settings_key: Some("doubao_path"),
        },
        "workbuddy" => AppProfile {
            display: "WorkBuddy",
            reg_patterns: &["WorkBuddy", "CodeBuddy"],
            // 审查修复：5.13.2 装机 DisplayIcon 可能指向 versions\<版本>\ 主进程，
            // 注册表兜底发现须双名并存（与 proc_names/exe_candidates 口径对齐）
            reg_exe_names: &["WorkBuddy.exe", "WorkBuddy-app.exe"],
            // issue #310（2026-12-25 实测 5.13.2）：新安装目录 WorkBuddyCN（stub
            // 启动器 + versions\<版本>\WorkBuddy-app.exe），候选补 stub 路径
            exe_candidates: &[
                "%LOCALAPPDATA%\\Programs\\WorkBuddy\\WorkBuddy.exe",
                "%LOCALAPPDATA%\\Programs\\WorkBuddyCN\\WorkBuddy.exe",
            ],
            // #310：主进程改名 WorkBuddy-app.exe，运行中检测须双名并存
            proc_names: &["WorkBuddy", "WorkBuddy-app"],
            user_data_dir: format!("{home}\\.workbuddy"),
            settings_key: Some("workbuddy_path"),
        },
        // WorkBuddy AI 国际版客户端（buddy-ai 独立应用顶栏/环境配置专用档案，P1 审查修复）。
        // 2026-10-17 并存实测：国际版安装器与国内共用 %LOCALAPPDATA%\Programs\WorkBuddy\，
        // 以独立 exe 名 WorkBuddyAI.exe 区分（未落 WorkBuddyAI\ 独立目录）——候选表
        // 独立目录形态在前（标准布局优先），共享目录并存路径兜底；reg_exe_names 剔除
        // 国内 "WorkBuddy.exe" 防注册表/回查串台；注册表模式串收窄为 "WorkBuddyAI"/
        // "WorkBuddy AI"，避免误匹配国内 "WorkBuddy" 卸载项
        "workbuddy_ai" => AppProfile {
            display: "WorkBuddy AI",
            reg_patterns: &["WorkBuddyAI", "WorkBuddy AI"],
            // 审查修复：5.12.5 起装机 DisplayIcon 可能指向 versions\<版本>\ 主进程
            //（WorkBuddyAI-app.exe），注册表兜底发现同口径补 -app 名（与 CN 端对齐）
            reg_exe_names: &["WorkBuddyAI.exe", "WorkBuddy AI.exe", "WorkBuddyAI-app.exe"],
            exe_candidates: &[
                "%LOCALAPPDATA%\\Programs\\WorkBuddyAI\\WorkBuddyAI.exe",
                "%LOCALAPPDATA%\\Programs\\WorkBuddyAI\\WorkBuddy AI.exe",
                "%LOCALAPPDATA%\\Programs\\WorkBuddy\\WorkBuddyAI.exe",
            ],
            // issue #310：5.12.5 起主进程改名 WorkBuddyAI-app.exe（versions\<版本>\ 布局）
            proc_names: &["WorkBuddyAI", "WorkBuddy AI", "WorkBuddyAI-app"],
            user_data_dir: format!("{home}\\.workbuddy-ai"),
            settings_key: Some("workbuddy_ai_path"),
        },
        // CodeBuddy AI 国际客户端档案：用户实测与 codebuddy 同目录
        //（%LOCALAPPDATA%\Programs\CodeBuddy\CodeBuddy.exe），独立档案仅为
        // BuddyAI 应用上下文语义清晰（徽标/打开文案标注 AI，避免与国内页共用探测口径混淆）。
        // issue #290（2026-12-22 品牌改名）：国际端桌面快捷方式/注册表 DisplayName 已改
        // 「WorkBuddy Code」——新名候选追加；reg 宽片段 "WorkBuddy Code" 安全：
        // 国内 "WorkBuddy Code CN" 卸载项的 DisplayIcon "CodeBuddy CN.exe" 不在
        // reg_exe_names 内被过滤，WorkBuddy 桌面 5.12.3 无 "CodeBuddy" exe 同理
        "codebuddy_ai" => AppProfile {
            display: "CodeBuddy AI",
            reg_patterns: &["CodeBuddy", "WorkBuddy Code"],
            reg_exe_names: &["CodeBuddy.exe", "WorkBuddy Code.exe"],
            exe_candidates: &[
                "%LOCALAPPDATA%\\Programs\\CodeBuddy\\CodeBuddy.exe",
                "%LOCALAPPDATA%\\Programs\\WorkBuddy Code\\WorkBuddy Code.exe",
            ],
            proc_names: &["CodeBuddy", "WorkBuddy Code"],
            user_data_dir: format!("{home}\\.codebuddy"),
            settings_key: Some("codebuddy_ai_path"),
        },
        // CodeBuddy IDE 独立探测（顶栏安装徽标/打开客户端）：默认路径同 WorkBuddy 的 Electron 惯例。
        // 本机实测（2026-09-12）：安装形态为 CodeBuddy CN（带空格），exe/进程名均为 "CodeBuddy CN"，
        // 注册表 DisplayName=CodeBuddy CN (User)，故 exe/进程/注册表候选同时覆盖不带 CN 的通用形态。
        // issue #290（2026-12-22 品牌改名实测）：官方改名 WorkBuddy Code——注册表
        // DisplayName 已变「WorkBuddy Code CN (User)」、桌面快捷方式已变
        // 「WorkBuddy Code CN.lnk」，exe/进程/安装目录暂未变（1.122.1 实测）；
        // 新名候选全量追加（reg/proc/exe/exe_candidates），防全新安装迁移新目录
        // 形态时四级探测全灭。防串台：reg 片段必须 "WorkBuddy Code CN" 精确锚定，
        // 不能用裸 "WorkBuddy"（误命中 WorkBuddy 桌面 5.12.3 卸载项）
        "codebuddy" => AppProfile {
            display: "CodeBuddy",
            reg_patterns: &["CodeBuddy", "WorkBuddy Code CN"],
            reg_exe_names: &[
                "CodeBuddy.exe",
                "CodeBuddy CN.exe",
                "WorkBuddy Code CN.exe",
                "WorkBuddy Code.exe",
            ],
            // 2026-10-16（双客户端并存实测）：CN exe 优先——国际版 CodeBuddy.exe 读
            // %APPDATA%\CodeBuddy，环境探测/重置/「打开 CodeBuddy」若选它会操作错端；
            // 国际路径仅作老单安装布局兜底（国际版走 codebuddy_ai 档案）。
            // 审查修复（2026-12-22）：国内两候选必须整体先于国际两候选（同 switcher
            // 档案口径——CN 迁移新目录后不得先命中在盘的国际旧 exe）
            exe_candidates: &[
                "%LOCALAPPDATA%\\Programs\\CodeBuddy CN\\CodeBuddy CN.exe",
                "%LOCALAPPDATA%\\Programs\\WorkBuddy Code CN\\WorkBuddy Code CN.exe",
                "%LOCALAPPDATA%\\Programs\\CodeBuddy\\CodeBuddy.exe",
                "%LOCALAPPDATA%\\Programs\\WorkBuddy Code\\WorkBuddy Code.exe",
            ],
            proc_names: &["CodeBuddy", "CodeBuddy CN", "WorkBuddy Code CN", "WorkBuddy Code"],
            // W7 审查注记（2026-10-16 并存实测）：proc_names 仅第 4 级探测消费，而
            // CN 在盘时 exe_candidates 首位必先命中——"CodeBuddy" 映像名在并存布局
            // 下归属国际版的交叉仅影响 CN exe 缺失的极端现场（此时机器只装了国际
            // 端，兜底认国际 exe 是唯一可用语义）；运行态归属仲裁见 is_running_codebuddy
            // 的 codebuddy_cn_installed 收窄与切换器侧 ImageArk（switcher/profile.rs）
            user_data_dir: format!("{home}\\.codebuddy"),
            settings_key: Some("codebuddy_path"),
        },
        // trae / trae_cn / traecn / ide 及其它值 → 默认 Trae（双应用合并后唯一客户端）
        _ => AppProfile {
            display: "Trae",
            reg_patterns: &["Trae CN"],
            reg_exe_names: &["Trae CN.exe"],
            exe_candidates: &[
                "%LOCALAPPDATA%\\Programs\\Trae CN\\Trae CN.exe",
                "%ProgramFiles%\\Trae CN\\Trae CN.exe",
            ],
            proc_names: &["Trae CN"],
            user_data_dir: format!("{appdata}\\Trae CN"),
            settings_key: Some("trae_cn_path"),
        },
    }
}

// ── macOS 移植备忘（issue #45 修复时预埋）────────────────────────────────
// 本探测链路的 OS 耦合点集中在以下三处，移植时只需替换实现、档案表结构不变：
// 1. app_profile 本函数：exe_candidates / user_data_dir / proc_names 需按 macOS
//    实测路径出第二套档案（cfg(target_os) 分派）。已知映射：
//    - exe: /Applications/Trae Code.app/Contents/MacOS/Trae Code（默认安装无
//      per-user 目录，无 LOCALAPPDATA 等价物）
//    - 数据目录: ~/Library/Application Support/Trae CN（对应 %APPDATA%\Trae CN）
// 2. registry_app_path：注册表探测仅 Windows 有 → mac 实现直接返回 None
//    （或扩展为 Info.plist/Spotlight 查询，非必须）
// 3. process_exe_path / version_of / is_running_*：powershell+tasklist →
//    pgrep -l / mdls 或可执行文件属性读取；CommandExt.creation_flags 为
//    Windows 专属 API，需 cfg 包裹
// 注意：切换器侧 switcher/locate.rs（lnk/注册表/进程六级）有同构耦合点，
// mac 移植需一并处理；快照数据目录布局（switcher AppProfile.data_dir，即本文件
// AppProfile.user_data_dir 的对位字段）是行为核心，
// 移植前必须实机确认 macOS 版 Trae 的登录态文件结构与 Windows 同构。

/// 打开豆包桌面版（复用 app_locate 豆包档案四级探测；命中即回写设置以便下次直开）。
/// 与 Trae 同款代理注入：proxy_port 存在时以 --proxy-server 启动，让豆包客户端流量
/// 必走本地 MITM 代理（凭证/额度自动抓取不再依赖系统代理设置）。
#[tauri::command(async)]
pub fn open_doubao_app(state: State<AppState>, proxy_port: Option<u16>) -> Result<(), String> {
    let loc = app_locate_inner(&state, "doubao");
    let exe = loc.exe.ok_or("未检测到豆包安装，请在豆包「环境配置」中指定 Doubao.exe 路径")?;
    // 直开（不注入代理）前，清理可能指向已停止本地代理的残留系统代理
    if proxy_port.is_none() {
        crate::commands::proxy::cleanup_stale_local_proxy(&state);
    }
    // Chromium 单实例：已运行的窗口会忽略新启动参数，注入代理前先关闭现有进程确保生效
    if proxy_port.is_some() {
        crate::commands::process::graceful_kill_app("Doubao")?;
    }
    let mut cmd = Command::new(&exe);
    // 子进程收口（macOS 审查 #2）：GUI 启动客户端不闪控制台窗口
    // （open_trae_cn_app 同款；CREATE_NO_WINDOW 仅对 GUI 子进程无副作用）
    cmd.creation_flags(0x0800_0000);
    if let Some(port) = proxy_port {
        cmd.arg(format!("--proxy-server=http://127.0.0.1:{port}"));
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("启动豆包失败: {e}"))?;
    Ok(())
}

// ── Buddy 双应用（WorkBuddy / CodeBuddy）打开与环境检测 ────────────────────

/// 打开 WorkBuddy AI 国际版客户端（buddy-ai 应用顶栏/环境配置，P1 审查修复）：
/// 走 workbuddy_ai 独立档案探测（Programs\WorkBuddyAI），不再误开国内 WorkBuddy。
/// 代理运行中传 proxy_port 以 `--proxy-server` 启动（对齐 Trae/豆包同款注入，
/// workbuddy.ai 流量必走本地 MITM 代理——模型目录 /v3/config 等官网请求可抓）。
#[tauri::command(async)]
pub fn open_workbuddy_ai_app(state: State<AppState>, proxy_port: Option<u16>) -> Result<(), String> {
    open_buddy_app(&state, "workbuddy_ai", "WorkBuddy AI", proxy_port, "WorkBuddy AI")
}

/// 打开 CodeBuddy AI 国际客户端（buddy-ai 应用上下文；探测同 codebuddy 目录）。
/// 审查修复（M6）：kill_kind 传 "CodeBuddy AI"（映像表仅国际 CodeBuddy.exe），
/// 原传 "CodeBuddy" 在双客户端并存时会连带关闭国内 "CodeBuddy CN.exe" 实例。
#[tauri::command(async)]
pub fn open_codebuddy_ai_app(state: State<AppState>, proxy_port: Option<u16>) -> Result<(), String> {
    open_buddy_app(&state, "codebuddy_ai", "CodeBuddy AI", proxy_port, "CodeBuddy AI")
}

/// 打开 WorkBuddy 桌面版：复用 app_locate workbuddy 档案四级探测取 exe。
/// 代理运行中传 proxy_port 以 `--proxy-server` 启动（copilot.tencent.com/codebuddy.cn/
/// workbuddy.cn 已入解密白名单，客户端侧流量可抓包观察）。
#[tauri::command(async)]
pub fn open_workbuddy_app(state: State<AppState>, proxy_port: Option<u16>) -> Result<(), String> {
    open_buddy_app(&state, "workbuddy", "WorkBuddy", proxy_port, "WorkBuddy")
}

/// 打开 CodeBuddy 桌面版：复用 app_locate codebuddy 档案四级探测取 exe。
/// 代理注入同 open_workbuddy_app。
#[tauri::command(async)]
pub fn open_codebuddy_app(state: State<AppState>, proxy_port: Option<u16>) -> Result<(), String> {
    open_buddy_app(&state, "codebuddy", "CodeBuddy", proxy_port, "CodeBuddy")
}

/// Buddy 双应用打开共用实现。CN 双应用（open_workbuddy_app/open_codebuddy_app）
/// 传 proxy_port=None 走极简路径；国际双应用代理运行中注入 `--proxy-server`
/// （对齐 open_doubao_app：直开前清理残留系统代理；注入前三级关闭既有进程——
/// Electron/Chromium 单实例会忽略新启动参数）。
fn open_buddy_app(
    state: &State<AppState>,
    app: &str,
    display: &str,
    proxy_port: Option<u16>,
    kill_kind: &str,
) -> Result<(), String> {
    let loc = app_locate_inner(state, app);
    let exe = loc
        .exe
        .ok_or_else(|| format!("未检测到 {display} 客户端，请先安装或手动指定路径"))?;
    // 直开（不注入代理）前，清理可能指向已停止本地代理的残留系统代理
    if proxy_port.is_none() {
        crate::commands::proxy::cleanup_stale_local_proxy(state);
    }
    if proxy_port.is_some() {
        crate::commands::process::graceful_kill_app(kill_kind)?;
    }
    let mut cmd = Command::new(&exe);
    // 子进程收口（macOS 审查 #2）：同 open_doubao_app
    cmd.creation_flags(0x0800_0000);
    if let Some(port) = proxy_port {
        cmd.arg(format!("--proxy-server=http://127.0.0.1:{port}"));
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("启动 {display} 失败: {e}"))?;
    Ok(())
}

/// CodeBuddy 桌面环境检测结果（Buddy 双应用域；字段 snake_case 直出前端）
#[derive(Serialize)]
pub struct CodeBuddyEnvCheck {
    pub installed: bool,
    pub running: bool,
    pub exe: Option<String>,
    pub version: Option<String>,
    /// auth 文件当前登录 uid（解析失败/未登录为 None）
    pub uid: Option<String>,
    /// auth 文件当前登录昵称（解析失败/未登录为 None）
    pub nickname: Option<String>,
}

/// CodeBuddy 桌面环境检测：exe/版本走 app_locate codebuddy 档案；uid/昵称复用
/// workbuddy_scan_auth_file 读取的 WorkBuddy 共享账号身份（历史实测两端曾共用同一
/// auth 文件，路径由 workbuddy_paths 统一按 WorkBuddy 布局解析：5.13.2+ 为
/// ~/.workbuddy/auth/workbuddy-desktop.info，旧版为
/// %LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\workbuddy-desktop.info）。
/// CodeBuddy 本身不参与迁址：其登录真源/身份在自身 vscdb，不写也不以该 auth 文件为
/// 登录驱动，恢复跳过 L1、确认不检查 auth；此处跟随 WorkBuddy 布局只是为了让环境
/// 检测展示的共享账号身份与 WorkBuddy 当前登录一致。环境检查不抛错：auth 文件不存在/
/// 解析失败时 uid/nickname 置 None。
#[tauri::command(async)]
pub fn codebuddy_env_check(state: State<AppState>) -> CodeBuddyEnvCheck {
    let loc = app_locate_inner(&state, "codebuddy");
    let running = is_running_codebuddy();
    let (uid, nickname) = match crate::commands::workbuddy::workbuddy_scan_auth_file(state.clone())
    {
        Ok(Some(scan)) => (
            (!scan.uid.is_empty()).then_some(scan.uid),
            (!scan.nickname.is_empty()).then_some(scan.nickname),
        ),
        _ => (None, None),
    };
    CodeBuddyEnvCheck {
        installed: loc.exe.is_some(),
        running,
        exe: loc.exe,
        version: loc.version,
        uid,
        nickname,
    }
}

/// CodeBuddy 进程检测：同时覆盖通用形态 CodeBuddy.exe 与本机实测的 "CodeBuddy CN.exe"。
/// 原实现逐个名字跑 tasklist 子进程（未运行时 2 次 ≈ 520ms），改 sysinfo 进程表一次枚举
/// （见 `switcher::proc::any_running`）。
/// 审查修复（W8，2026-10-16 双客户端并存实测）：CN 拆分形态在盘时只认 "CodeBuddy CN"——
/// 映像名 "CodeBuddy" 被国际版客户端与国内老单安装共用，并存时国际进程在跑会让
/// 国内环境检测误报 running=true；CN 不在盘（老单安装布局）保持两形态全认。
/// issue #290（2026-12-22 品牌改名）：新名 "WorkBuddy Code"/"WorkBuddy Code CN"
/// 进程候选同步加入（官方暂未改 exe/进程名，防御性布防；改名落地后无需再动）。
fn is_running_codebuddy() -> bool {
    if codebuddy_cn_installed() {
        crate::switcher::proc::any_running(&["CodeBuddy CN", "WorkBuddy Code CN"])
    } else {
        crate::switcher::proc::any_running(&[
            "CodeBuddy CN",
            "CodeBuddy",
            "WorkBuddy Code CN",
            "WorkBuddy Code",
        ])
    }
}

/// CN 拆分形态安装判定（exe 候选首位同款路径）：用于区分共用映像名 "CodeBuddy"
/// 的归属——在盘 = 并存布局，国际进程属国际版；不在盘 = 老单布局，归国内。
/// issue #290：新目录形态（Programs\WorkBuddy Code CN）同判在盘
fn codebuddy_cn_installed() -> bool {
    let exe_names = ["CodeBuddy CN.exe", "WorkBuddy Code CN.exe"];
    let dir_names = ["CodeBuddy CN", "WorkBuddy Code CN"];
    std::env::var("LOCALAPPDATA")
        .map(|l| {
            dir_names.iter().any(|d| {
                exe_names.iter().any(|e| {
                    std::path::Path::new(&l)
                        .join("Programs")
                        .join(d)
                        .join(e)
                        .is_file()
                })
            })
        })
        .unwrap_or(false)
}

/// 兜底两级（注册表搜索 / 进程反查）结果短 TTL 缓存（P1 去重）。
/// 一轮界面切换里概览页与顶栏会对同一应用各探测一次（CodeBuddy 本机默认路径不存在，
/// 每轮都会走 `reg query`，实测 ~250ms/次），命中缓存直接复用上一轮结果。
/// 只缓存兜底两级：手动指定与默认路径仍实时判定，用户刚改设置需立即生效。
const LOCATE_FALLBACK_TTL: Duration = Duration::from_secs(3);

fn locate_fallback_cached<F>(app: &str, level: &str, f: F) -> Option<String>
where
    F: FnOnce() -> Option<String>,
{
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Option<String>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = format!("{app}:{level}");
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        // 「未找到」同样缓存：避免同轮切换里重复跑一次注定失败的注册表全量搜索
        if let Some((at, v)) = guard.get(&key) {
            if at.elapsed() < LOCATE_FALLBACK_TTL {
                return v.clone();
            }
        }
    }
    let v = f();
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    // 防御：键集合本应有界（应用数 × 两级），异常膨胀时整体清空重来
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(key, (Instant::now(), v.clone()));
    v
}

/// api_server 指纹解析复用：读 settings 自定义路径（键与 app_locate 同源，
/// 仅读 kv 不依赖 AppState；无自定义或路径无效返回 None）
pub(crate) fn custom_path_kv(data_dir: &std::path::Path, app: &str) -> Option<String> {
    let profile = app_profile(Some(app));
    let key = profile.settings_key?;
    let settings: serde_json::Value = crate::store::db(data_dir).kv_get("app_settings");
    let p = settings.get(key)?.as_str()?.trim().to_string();
    (!p.is_empty() && std::path::Path::new(&p).is_file()).then_some(p)
}

/// api_server 指纹解析复用：注册表卸载键解析（复用 app_locate 的 registry 源）
pub(crate) fn registry_app_path_for(app: &str) -> Option<String> {
    registry_app_path(&app_profile(Some(app)))
}

/// app_locate 的内部版本（供 open_* 命令与 workbuddy 模块复用；无需 Option 包装）。
/// 取 &AppState（Deref 强转兼容 &State<AppState> 调用点），启动期后台线程亦可直接构造
pub(crate) fn app_locate_inner(state: &AppState, app: &str) -> AppLocate {
    let profile = app_profile(Some(app));

    if let Some(sk) = profile.settings_key {
        let settings = state.settings();
        let custom = match sk {
            "trae_cn_path" => settings.trae_cn_path,
            "doubao_path" => settings.doubao_path,
            "workbuddy_path" => settings.workbuddy_path,
            "codebuddy_path" => settings.codebuddy_path,
            "workbuddy_ai_path" => settings.workbuddy_ai_path,
            "codebuddy_ai_path" => settings.codebuddy_ai_path,
            _ => None,
        };
        if let Some(p) = custom {
            let p = p.trim().to_string();
            if !p.is_empty() && std::path::Path::new(&p).is_file() {
                return finish_locate(&profile, p, "settings", None);
            }
        }
    }
    // 探测顺序对齐全库原有语义（旧 detect_trae/detect_trae_cn 与切换器 locate.rs
    // 均为默认路径优先、注册表兜底）：多安装共存时优先取官方默认位置的最新安装，
    // 注册表残留的过期条目只作兜底，避免选到已卸载/迁移的旧路径
    for c in profile.exe_candidates {
        let expanded = c
            .replace("%LOCALAPPDATA%", &std::env::var("LOCALAPPDATA").unwrap_or_default())
            .replace("%ProgramFiles%", &std::env::var("ProgramFiles").unwrap_or_default());
        if std::path::Path::new(&expanded).is_file() {
            return finish_locate(&profile, expanded, "default", None);
        }
    }
    if let Some(exe) = locate_fallback_cached(app, "registry", || registry_app_path(&profile)) {
        return finish_locate(&profile, exe, "registry", None);
    }
    if let Some(exe) = locate_fallback_cached(app, "process", || process_exe_path(profile.proc_names))
    {
        return finish_locate(&profile, exe, "process", None);
    }
    AppLocate {
        app: app.to_string(),
        exe: None,
        user_data_dir: profile.user_data_dir,
        version: None,
        source: "not_found".into(),
    }
}

/// 安装位置自动识别：统一返回 {exe, userDataDir, version, source}。
/// async 派发：内部有注册表全量搜索与 PowerShell 调用，同步会冻结 UI。
#[tauri::command(async)]
pub fn app_locate(state: State<AppState>, target_app: Option<String>) -> AppLocate {
    app_locate_inner(&state, target_app.as_deref().unwrap_or("trae"))
}

/// 命中后统一补齐版本号并组装结果
fn finish_locate(profile: &AppProfile, exe: String, source: &str, version: Option<String>) -> AppLocate {
    let mut version = version.or_else(|| version_of(&exe));
    // 豆包客户端版本号官方形态带平台后缀（与安装包命名一致，如 2.28.13_win）
    if profile.settings_key == Some("doubao_path") {
        if let Some(v) = version.as_mut() {
            if !v.ends_with("_win") {
                *v = format!("{v}_win");
            }
        }
    }
    AppLocate {
        app: profile.display.to_lowercase().replace(' ', "_"),
        exe: Some(exe),
        user_data_dir: profile.user_data_dir.clone(),
        version,
        source: source.into(),
    }
}

/// 注册表卸载键搜索（按应用档案的 DisplayName 片段与 exe 名参数化）。
/// windows-registry 进程内枚举（HKCU + HKLM 64 位视图 + 32 位视图 WOW6432Node，
/// 与原 `reg query /s /f` 语义对齐）：DisplayName 含模式串 → DisplayIcon /
/// InstallLocation 解析。
/// 不再 spawn reg.exe 子进程（issue #137：开机自启后登录早期 spawn 的 reg.exe
/// 撞系统初始化窗口期报 0xc0000142），同时消除 /s /f 全量搜索 ~250ms/次开销；
/// 同键直读三个值，原「/f 输出不全再回查全值」的两段式不再需要。
/// WOW6432Node：64 位进程视角不发生 WOW64 重定向，32 位安装器条目的真实落点是
/// HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall（reg query
/// 实证存在大量此类子键），只枚举直接卸载键会漏检；HKCU\Software 无 WOW64
/// 重定向、其下对应视图键通常不存在，open 失败自然跳过。
fn registry_app_path(profile: &AppProfile) -> Option<String> {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};
    let uninstall_sub = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall";
    let uninstall_views = [
        uninstall_sub,
        "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    ];
    for pattern in profile.reg_patterns {
        let pat_upper = pattern.to_uppercase();
        for root in [CURRENT_USER, LOCAL_MACHINE] {
            for view in uninstall_views {
                let Ok(uninstall) = root.open(view) else {
                    continue;
                };
                let Ok(subkeys) = uninstall.keys() else {
                    continue;
                };
                for key in subkeys {
                    let Ok(item) = uninstall.open(&key) else {
                        continue;
                    };
                    // 原实现仅接受 DisplayName 数据含模式串的键（/f 命中行人工过滤）
                    let Ok(display) = item.get_string("DisplayName") else {
                        continue;
                    };
                    if !display.to_uppercase().contains(&pat_upper) {
                        continue;
                    }
                    let icon = item.get_string("DisplayIcon").ok();
                    let loc = item.get_string("InstallLocation").ok();
                    if let Some(hit) = resolve_reg_profile_candidate(&icon, &loc, profile) {
                        return Some(hit);
                    }
                }
            }
        }
    }
    None
}

/// 从注册表 DisplayIcon / InstallLocation 推导 exe 路径（按档案 exe 名匹配）
fn resolve_reg_profile_candidate(
    icon: &Option<String>,
    loc: &Option<String>,
    profile: &AppProfile,
) -> Option<String> {
    if let Some(icon) = icon {
        // DisplayIcon 可能带 ",0" 图标索引后缀
        let clean = icon.split(',').next().unwrap_or(icon).trim().to_string();
        // icon 文件名须精确命中档案白名单：国内档案 reg_patterns 含 "WorkBuddy"
        // 会 contains 匹配国际键 "WorkBuddyAI (User)"，无白名单则其 DisplayIcon
        // （WorkBuddyAI.exe）被国内档案误收，注册表级串台
        let fname_ok = std::path::Path::new(&clean)
            .file_name()
            .and_then(|f| f.to_str())
            .map(|f| {
                let f = f.to_lowercase();
                profile.reg_exe_names.iter().any(|n| n.to_lowercase() == f)
            })
            .unwrap_or(false);
        if fname_ok
            && clean.to_lowercase().ends_with(".exe")
            && std::path::Path::new(&clean).is_file()
        {
            return Some(clean);
        }
    }
    if let Some(loc) = loc {
        for name in profile.reg_exe_names {
            let cand = format!("{loc}\\{name}");
            if std::path::Path::new(&cand).is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 运行进程反查 exe 路径（应用运行中时最准）：精确映像名匹配，取首个带路径的进程。
/// 原实现 spawn powershell（`Get-Process -Name @(...) | Select -First 1`，单次实测 1.2s+），
/// 改由 sysinfo 进程表直读（`switcher::proc::running_exe_exact`）。
fn process_exe_path(proc_names: &[&str]) -> Option<String> {
    let exe = crate::switcher::proc::running_exe_exact(proc_names)?;
    let s = exe.to_string_lossy().to_string();
    if s.is_empty() || !std::path::Path::new(&s).is_file() {
        None
    } else {
        Some(s)
    }
}

// ==================== Trae cloud_agent BASE_KEY（issue #277） ====================

// 启动自动提取落盘槽字段名（trae_agent_base_key_auto）权威定义已单源化到
// trae_agent::AUTO_KEY_SETTINGS_FIELD（审查修复 2026-12-24 A）：传输层解析链
// 新增槽级与本文件 status 链同序同源，本文件删除重复常量定义、统一引用 ta::。

/// 探针结果（前端 TraeAgentKeyStatus.probe_result 形态）
#[derive(Serialize)]
pub struct ProbeOutcome {
    pub ok: bool,
    /// 结构化口径（审查修复 E，替代前端文案耦合）：true = 探针不适用——当前为
    /// 明文默认态（无任何已配置 key、无扫描候选、上游未要求加密），非失败态；
    /// 恒写（无 skip_serializing_if），其余分支恒 false
    pub not_applicable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl From<Result<(), String>> for ProbeOutcome {
    fn from(r: Result<(), String>) -> Self {
        match r {
            Ok(()) => ProbeOutcome { ok: true, not_applicable: false, message: None },
            Err(e) => ProbeOutcome { ok: false, not_applicable: false, message: Some(e) },
        }
    }
}

/// BASE_KEY 解析状态（环境配置页输入框 + 来源徽标 + 探针结果）
#[derive(Serialize)]
pub struct TraeAgentKeyStatus {
    /// 环境配置页手动录入已配置（settings.trae_agent_base_key；启动自动提取落盘走
    /// 独立槽 trae_agent_base_key_auto，不影响本徽标——2026-12-24 审查修复）
    pub manual_set: bool,
    /// 环境变量 TRAE_AGENT_BASE_KEY 已配置
    pub env_set: bool,
    /// 自动提取 key（完整 hex，供前端回填输入框）：启动提取落盘槽（已探针验证）
    /// 优先，其次 harness.dll 扫描首候选（未验证，仅供参考）；None = 未找到
    pub auto_key: Option<String>,
    /// harness.dll 扫描候选数（诊断用）
    pub auto_candidates: usize,
    /// Trae 客户端 exe 是否定位成功
    pub exe_found: bool,
    /// 当前生效来源：manual | env | auto | builtin（builtin = 上游已要求加密且
    /// 手动/环境变量/自动提取均未配置，传输层加密瀑布以内置参考 key 兜底）
    pub resolved_source: String,
    /// 当前生效 key（掩码展示）
    pub resolved_key_masked: String,
    /// 当前生效 key 是否为合法 64 位 hex（内置参考 key 兜底生效时同样为 true；
    /// false 仅在明文默认态出现）
    pub resolved_valid: bool,
    /// 手动录入值格式非法（提示用户修正）
    pub manual_invalid: bool,
    /// 探针结果：None = 未执行（status 快路径无网络）；Some(ok=true) / Some(ok=false, message)
    pub probe_result: Option<ProbeOutcome>,
    /// 全部解析路径失败时的指引文案
    pub guidance: Option<String>,
}

/// 审查修复（2026-12-24 F①）：auto 级（启动提取落盘槽/进程缓存）命中值为内置
/// 参考常量时报 "builtin"——常量非本机提取产物，标 auto 会误导 UI/日志
/// （hex 比对基于解析字节的归一化裸小写形态，与 DEFAULT_BASE_KEY_HEX 同形）
fn builtin_or_auto(normalized_hex: &str) -> &'static str {
    use crate::api_server::trae_agent as ta;
    if normalized_hex == ta::DEFAULT_BASE_KEY_HEX {
        "builtin"
    } else {
        ta::KeySource::Auto.as_str()
    }
}

/// 组装状态（status/probe 共用）：手动 > 环境变量 > 启动自动提取落盘槽 > 进程
/// 缓存（探针验证后的缓存，与传输层 trae_agent::resolve_base_key 同源；harness.dll
/// 扫描候选未经验证不进此级）。全部未配置 = 明文默认态；传输层加密 key 瀑布
/// 末级会在上游要求加密时以内置参考 key 兜底——status 快路径无网络，读传输层
/// ENCRYPTION_REQUIRED 静态态（`ta::encryption_required()`）对齐口径，已置位且
/// 无已配置 key 时报 "builtin"。status 直读 live settings（不受手动键 kv 10s TTL
/// 缓存影响，保存后立即可见）
///
/// 审查修复（2026-12-23）：缓存写入从 status 快路径移入 probe 成功路径——
/// harness.dll 扫描候选可能不止一个且首个未必是 BASE_KEY（64 位 hex 形态
/// 未必唯一），未经验证就写入进程内缓存会抢占传输层解析链的「自动提取」级，
/// 打开环境配置页即可能让 Trae agent 池全量请求加密失败。缓存生效改为
/// 「探针验证通过才写入」；同理，本函数状态解析链的自动提取级只认探针
/// 验证缓存（2026-12-23 二轮审查补：否则 UI 在启动提取未落定时谎报加密模式）。
/// 2026-12-24 审查修复：启动自动提取改写独立槽 `trae_agent_base_key_auto`
/// （不再占用手动录入槽），本字段命中报 "auto"
fn trae_agent_key_status_impl(state: &AppState) -> TraeAgentKeyStatus {
    use crate::api_server::trae_agent as ta;
    let settings = state.settings();
    let manual = settings
        .trae_agent_base_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let manual_invalid = manual
        .as_ref()
        .map(|s| ta::parse_key_hex(s).is_none())
        .unwrap_or(false);
    let env_key = std::env::var(ta::BASE_KEY_ENV).ok();
    let env_set = env_key.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false);
    // 启动自动提取独立落盘槽（探针验证通过后持久化；与手动录入槽分离，
    // manual_set 徽标只看手动字段）
    let auto_field = settings
        .trae_agent_base_key_auto
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // 自动提取（快路径：定位 exe + 扫描 harness.dll，无网络）。候选仅作展示/
    // 回填参考；进程内缓存由 probe 命令在探针验证通过后写入（见 impl 顶部注记）
    let loc = app_locate_inner(state, "trae");
    let mut auto_key: Option<String> = None;
    let mut auto_candidates = 0usize;
    if let Some(exe) = &loc.exe {
        if let Ok(cands) = ta::auto_extract(exe) {
            auto_candidates = cands.len();
            auto_key = cands.into_iter().next();
        }
    }

    // 与传输层同优先级、同取值源的解析链（手动/环境变量直读 live 值；启动自动
    // 提取落盘槽与探针验证缓存级只认已验证值——扫描候选未经验证不得让 UI 谎报
    // 加密模式）；全部未配置 = 明文默认态（上游要求加密时传输层以内置参考 key
    // 兜底，见下方 builtin 分支）
    let mut resolved_source = "plaintext";
    let mut resolved_valid = false;
    let mut resolved_hex = String::new();
    if let Some(m) = &manual {
        if let Some(k) = ta::parse_key_hex(m) {
            resolved_source = ta::KeySource::Manual.as_str();
            resolved_valid = true;
            resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    if !resolved_valid {
        if let Some(e) = &env_key {
            if let Some(k) = ta::parse_key_hex(e) {
                resolved_source = ta::KeySource::Env.as_str();
                resolved_valid = true;
                resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
            }
        }
    }
    // 启动自动提取落盘槽（独立于手动录入槽；命中报 "auto"；命中值为内置参考
    // 常量时报 "builtin"——审查修复 2026-12-24 F①：提取回填值即常量时不得让
    // UI 谎报「自动提取」）
    if !resolved_valid {
        if let Some(a) = &auto_field {
            if let Some(k) = ta::parse_key_hex(a) {
                resolved_valid = true;
                resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
                resolved_source = builtin_or_auto(&resolved_hex);
            }
        }
    }
    if !resolved_valid {
        if let Some(a) = ta::auto_key_cached() {
            if let Some(k) = ta::parse_key_hex(&a) {
                resolved_valid = true;
                resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
                resolved_source = builtin_or_auto(&resolved_hex);
            }
        }
    }
    // 审查修复（2026-12-24 D）：传输层加密 key 瀑布末级会用内置参考 key 兜底
    // （trae_agent::resolve_encryption_key_skipping 末级），但仅在上游已确认要求
    // 加密（ENCRYPTION_REQUIRED 置位）后生效。status 原无网络快路径恒报
    // "plaintext" 与传输层口径矛盾——现读静态态对齐：已置位且手动/env/自动均
    // 未配置 → 报 "builtin"（resolved_valid=true，内置参考 key 本就是合法 hex）
    if !resolved_valid && ta::encryption_required() {
        resolved_source = "builtin";
        resolved_valid = true;
        resolved_hex = ta::DEFAULT_BASE_KEY_HEX.to_string();
    }

    // 明文默认态给出指引（并注明传输层内置 key 兜底行为）；builtin 态给出兜底
    // 说明与配置建议；有明确已配置来源则无需指引
    let guidance = if resolved_source == "plaintext" {
        Some(format!(
            "{}若上游要求加密，将自动使用内置参考 key 兜底。",
            ta::BASE_KEY_GUIDANCE
        ))
    } else if resolved_source == "builtin" {
        Some(
            "上游已要求加密，正使用内置参考 key（社区公开常量）兜底，建议配置 BASE_KEY 或点击「自动获取」"
                .to_string(),
        )
    } else {
        None
    };

    TraeAgentKeyStatus {
        manual_set: manual.is_some(),
        env_set,
        // 自动提取展示/回填值：已验证的落盘槽优先，其次未验证的扫描首候选
        //（后者仅供参考，未探针验证不进解析链）。审查修复（2026-12-24 L）：
        // 回填值须过 parse_key_hex——脏值不进 UI 输入框（解析链层面本有校验，
        // 仅展示面收敛）
        // 审查修复（2026-12-24 T3/T4）：回落分支同样过 parse_key_hex，且两支均
        // 剔除内置公开常量——公开常量不得回填进 UI 手动输入框（探针验证过的
        // builtin 态已由 resolved_source 单独表达）
        auto_key: auto_field
            .clone()
            .filter(|s| {
                ta::parse_key_hex(s).is_some()
                    && !s.trim().eq_ignore_ascii_case(ta::DEFAULT_BASE_KEY_HEX)
            })
            .or_else(|| {
                auto_key.filter(|s| {
                    ta::parse_key_hex(s).is_some()
                        && !s.trim().eq_ignore_ascii_case(ta::DEFAULT_BASE_KEY_HEX)
                })
            }),
        auto_candidates,
        exe_found: loc.exe.is_some(),
        resolved_source: resolved_source.to_string(),
        resolved_key_masked: ta::key_masked(&resolved_hex),
        resolved_valid,
        manual_invalid,
        probe_result: None,
        guidance,
    }
}

/// BASE_KEY 解析状态查询（快路径，无网络）：UI 打开环境配置页时调用。
/// 审查修复（M2，2026-12-24）：实现内含 exe 定位 + harness.dll 全量扫描（可达
/// 数十 MB、多形态扫描），同步体在 async command 上直接占用 tokio worker 会拖慢
/// 同期所有命令/网关任务——仿探针命令包进 spawn_blocking。返回 Result 仅为
/// async command 含借用入参的签名要求；前端对 Err 走既有静默分支
#[tauri::command]
pub async fn trae_agent_base_key_status(
    state: State<'_, AppState>,
) -> Result<TraeAgentKeyStatus, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || trae_agent_key_status_impl(&st))
        .await
        .map_err(|e| format!("BASE_KEY 状态查询任务执行失败: {e}"))
}

/// BASE_KEY 真实性探针（有网络，零积分）：取池内首个带 JWT 的账号，以
/// agent_version=v4 形态打 create_agent_task——key 正确必返回 8000001
/// （post-crypto pre-LLM）；错误 key 在加密层即被拒。探针同时把当前生效
/// key 缓存进传输层解析链（自动提取级）。
/// 审查修复（2026-12-24 F⑥）：候选瀑布最多 17 次串行阻塞 HTTP，整体包进
/// spawn_blocking（仿 api_wb_catalog_sync），不占 async runtime worker。
/// 返回 Result 仅因 Tauri 对含借用入参的 async command 的签名要求；正常路径
/// 恒 Ok（前端 onOk 载荷形态不变），Err 仅阻塞任务 panic（不可恢复态）
#[tauri::command]
pub async fn trae_agent_base_key_probe(
    state: State<'_, AppState>,
) -> Result<TraeAgentKeyStatus, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || trae_agent_base_key_probe_impl(&st))
        .await
        .map_err(|e| format!("探针任务执行失败: {e}"))
}

/// 探针实现（spawn_blocking 内执行；签名取 &AppState 供 'static 闭包捕获）
fn trae_agent_base_key_probe_impl(state: &AppState) -> TraeAgentKeyStatus {
    use crate::api_server::trae_agent as ta;
    let mut st = trae_agent_key_status_impl(state);
    // 当前生效 key（完整 hex）：与状态组装同链路取值
    let settings = state.settings();
    let manual = settings
        .trae_agent_base_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|s| ta::parse_key_hex(&s));
    let env_key = std::env::var(ta::BASE_KEY_ENV)
        .ok()
        .and_then(|s| ta::parse_key_hex(&s));
    // 启动自动提取落盘槽（与状态组装同源；独立于手动录入槽）
    let auto_field = settings
        .trae_agent_base_key_auto
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(key) = manual.or(env_key) else {
        // 无显式 key 来源（手动/环境变量均未配置或格式非法）：harness.dll 扫描候选可能不止
        // 一个且首个未必是 BASE_KEY——逐个零积分探针，首个通过者生效（此前只探
        // 解析链首个候选，扫到错误 hex 即整体失败，正确候选排后时永远探不到）
        let scan_cands = st
            .exe_found
            .then(|| {
                app_locate_inner(&state, "trae")
                    .exe
                    .and_then(|exe| ta::auto_extract(&exe).ok())
            })
            .flatten()
            .unwrap_or_default();
        // 审查修复（2026-12-24 E/F）：明文默认态（无已配置 key、无已验证自动来源、
        // 扫描无候选、上游未要求加密）探针不适用——结构化 not_applicable 提前返回，
        // 替代前端对「无需探针」文案的耦合。原瀑布后的 `else if` 分支不可达已删除
        // （见循环后注记）
        if auto_field.is_none()
            && ta::auto_key_cached().is_none()
            && scan_cands.is_empty()
            && !ta::encryption_required()
        {
            // 审查修复（2026-12-24 F②）：手动录入格式非法时文案如实描述回退链，
            // 不与「手动录入格式非法」红字矛盾
            let msg = if st.manual_invalid {
                "手动录入格式非法，已回退下一级；无其余可用来源，当前走明文通道，无需探针。修正录入或配置有效 key 后可再探针验证加密通道".to_string()
            } else {
                "当前为明文通道（未配置 BASE_KEY），无需探针。配置 key 后可再探针验证加密通道".to_string()
            };
            st.probe_result = Some(ProbeOutcome {
                ok: false,
                not_applicable: true,
                message: Some(msg),
            });
            return st;
        }
        let mut cands: Vec<String> = Vec::new();
        // 启动自动提取落盘槽（若已设）：探针验证过的 key 优先复探——命中即确认
        // 仍有效，也避免未验证的扫描假阳性候选抢先（2026-12-24 审查修复）
        // 审查修复（docker ⑨）：记录槽候选索引——证伪清槽需要精确定位槽位
        let mut slot_at: Option<usize> = None;
        if let Some(a) = &auto_field {
            if ta::parse_key_hex(a).is_some() {
                slot_at = Some(cands.len());
                cands.push(a.clone());
            }
        }
        // 审查修复（2026-12-24 F⑤）：扫描候选区间记录——probe 成功仅当验证 key
        // 来自扫描候选时才写进程内 auto 缓存；槽显式路径与末位参考常量命中不写
        //（防「清除手动 key 后旧 key 以 auto 名义静默生效」；常量写缓存还会让
        // UI 以 auto 名义谎报内置兜底 key，见 F①）
        let scan_begin = cands.len();
        let scan_len = scan_cands.len();
        cands.extend(scan_cands);
        let scan_end = scan_begin + scan_len;
        // 客户端新版（2026-12-21 起）已不再静态嵌入 BASE_KEY（全形态扫描实证：
        // ASCII/UTF16/raw32/XOR 均无），dll 候选可能全部为假阳性——追加参考
        // 常量（2026-12-23 线上探针验证可用）作为末位候选，探针通过才生效，
        // 纪律同扫描候选（未通过验证绝不进解析链）
        // 审查修复（docker ⑨）：常量去重改归一化身份比较——裸串比较会把同 key
        // 的 0x 前缀/大写形态误判为非常量而重复追加候选
        if !cands.iter().any(|c| cand_is_default_key(c)) {
            cands.push(ta::DEFAULT_BASE_KEY_HEX.to_string());
        }
        let accounts = crate::vault::load_accounts(&state);
        let probe_acct = accounts
            .accounts
            .iter()
            .find(|a| !a.jwt.trim().is_empty() && a.user_id.as_deref().map(|u| !u.is_empty()).unwrap_or(false))
            .cloned();
        let Some(acct) = probe_acct else {
            // cands 恒非空（末位必追加内置参考常量）：按是否定位到本机 Trae 客户端
            // 分文案（2026-12-24 审查修复 G——未找到客户端时原「扫描到候选 key」误导）
            let hint = if st.exe_found {
                "扫描到候选 key（含内置参考 key）但池内暂无 Trae 账号，无法探针（先导入账号）"
            } else {
                "未检测到本机 Trae 客户端，仅内置参考 key 可试；且池内暂无 Trae 账号，无法探针（先导入账号）"
            };
            st.probe_result = Some(ProbeOutcome {
                ok: false,
                not_applicable: false,
                message: Some(hint.to_string()),
            });
            return st;
        };
        let uid = acct.user_id.unwrap_or_default();
        let device_id = crate::commands::accounts::derive_device(&uid).device_id;
        let machine_id = crate::api_server::pool::seeded_hex(64, &uid, "mach");
        let mut last_err: Option<String> = None;
        for (ci, c) in cands.into_iter().enumerate() {
            let Some(k) = ta::parse_key_hex(&c) else {
                continue;
            };
            match ta::probe_key(&acct.jwt, &uid, &device_id, &machine_id, &k).map(|()| {
                k.iter().map(|b| format!("{b:02x}")).collect::<String>()
            }) {
                Ok(key_hex) => {
                    // 审查修复（2026-12-24 F⑤）：仅扫描候选命中才写进程内 auto 缓存
                    //（槽显式路径/参考常量命中不写——防清除手动 key 后旧 key 以
                    // auto 名义静默生效）
                    if ci >= scan_begin && ci < scan_end {
                        ta::set_auto_key(Some(key_hex.clone()));
                    }
                    ta::note_encryption_success(&key_hex);
                    // 同步刷新 auto_key 字段：前端探针成功且 manual/env 均未配置时
                    // 以 auto_key 自动回填输入框（Settings autoFetchBaseKey）——
                    // 候选瀑布新探通过的 key 不回写会让回填链路断裂（审查修复）。
                    // 回填限定扫描候选命中（与上方 F⑤ 写 auto 缓存同口径）：槽
                    // 显式路径/内置参考常量命中不回填——公开常量不得进 UI 手动
                    // 输入框（T4 同源缺口，2026-12-24 修复批复审补）
                    if ci >= scan_begin && ci < scan_end {
                        st.auto_key = Some(key_hex.clone());
                    }
                    if !st.resolved_valid {
                        // 审查修复（2026-12-24 F①）：验证命中的是内置参考常量时
                        // 报 "builtin" 而非 "auto"
                        st.resolved_source = builtin_or_auto(&key_hex).to_string();
                        st.resolved_valid = true;
                        st.resolved_key_masked = ta::key_masked(&key_hex);
                        st.guidance = None;
                    }
                    st.probe_result = Some(ProbeOutcome { ok: true, not_applicable: false, message: None });
                    return st;
                }
                Err(e) => {
                    // 审查修复（docker ⑨）：证伪槽自愈——槽候选被「key 无效」确定性
                    // 拒绝时原子移除落盘槽 + 复位进程内槽缓存，否则坏 key 每次启动
                    // 仍被解析链优先尝试（探针证伪槽不自愈）；网络态失败不清除
                    //（可能只是瞬时故障，槽 key 未必真的失效）
                    if Some(ci) == slot_at && e.contains("key 无效") {
                        let store = crate::store::db(&state.data_dir);
                        match store.kv_update("app_settings", |current| {
                            let had = current
                                .get(ta::AUTO_KEY_SETTINGS_FIELD)
                                .and_then(|v| v.as_str())
                                .is_some();
                            if let Some(obj) = current.as_object_mut() {
                                obj.remove(ta::AUTO_KEY_SETTINGS_FIELD);
                            }
                            Ok::<_, String>(had)
                        }) {
                            Ok(()) => {
                                ta::invalidate_auto_slot_cache();
                                // 审查复核（2026-12-25）：进程缓存级（AUTO_KEY）同值一并复位——
                                // 启动提取/状态探针成功路径会 set_auto_key 回灌，同会话内该
                                // key 被上游吊销后槽证伪仅清槽时，解析链降级到进程缓存级仍
                                // 命中同一坏 key，每请求先打一轮失败（skip 机制仅当次跳过）
                                // 才落到内置常量；同值才清，异值缓存（如手动「自动获取」的
                                // 其他 key）不受影响
                                if ta::auto_key_cached().and_then(|s| ta::parse_key_hex(&s))
                                    == ta::parse_key_hex(&c)
                                {
                                    ta::set_auto_key(None);
                                }
                                crate::fs_utils::app_log(
                                    &state.data_dir,
                                    "BASE_KEY 启动提取槽候选被探针证伪（key 无效），已移除落盘槽并复位缓存",
                                );
                            }
                            Err(kv_err) => {
                                crate::fs_utils::app_log(
                                    &state.data_dir,
                                    &format!("BASE_KEY 证伪槽移除写失败（下次启动重试）: {kv_err}"),
                                );
                            }
                        }
                    }
                    last_err = Some(e);
                }
            }
        }
        if let Some(e) = last_err {
            st.probe_result = Some(ProbeOutcome { ok: false, not_applicable: false, message: Some(e) });
        }
        // 审查修复（2026-12-24 F）：原 `else if !st.manual_set && !st.env_set &&
        // !st.resolved_valid` 分支不可达已删除——cands 末位恒含内置参考 key（必可
        // parse），循环要么探针成功提前 return、要么 last_err 恒有值；明文默认态
        // 「无需探针」语义已前移为瀑布前 not_applicable 提前返回（见上）
        return st;
    };

    // 池内首个可用账号（带 JWT + uid）作为探针身份；无账号直接给出可读错误。
    // 必须 vault::load_accounts（回填 vault 凭据）——库表经占位化后 jwt 恒空，
    // 直读 accounts_load 会永远误报「池内暂无账号」
    let accounts = crate::vault::load_accounts(&state);
    let probe_acct = accounts
        .accounts
        .iter()
        .find(|a| !a.jwt.trim().is_empty() && a.user_id.as_deref().map(|u| !u.is_empty()).unwrap_or(false))
        .cloned();
    let Some(acct) = probe_acct else {
        st.probe_result = Some(ProbeOutcome {
            ok: false,
            not_applicable: false,
            message: Some("池内暂无 Trae 账号，无法探针（先导入账号）".to_string()),
        });
        return st;
    };
    let uid = acct.user_id.unwrap_or_default();
    let device_id = crate::commands::accounts::derive_device(&uid).device_id;
    let machine_id = crate::api_server::pool::seeded_hex(64, &uid, "mach");
    let outcome: ProbeOutcome = ta::probe_key(&acct.jwt, &uid, &device_id, &machine_id, &key).into();
    let key_hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    // 探针通过才把 key 写入进程内缓存（自动提取级）：验证失败的候选（如 harness.dll
    // 扫出的错误 hex）绝不进传输层解析链；探针验证的 key 已确认真实可用（写入后
    // 行为不变）。失败则不写入，传输层继续沿用既有解析链结果
    if outcome.ok {
        // 审查修复（2026-12-24 F⑤）：探针验证的 key 来自手动/env 显式路径，不再
        // 写进程内 auto 缓存——传输层解析链本就先于 auto 级命中手动/env，写入是
        // no-op；而用户清除手动 key 后该缓存会让旧 key 以 auto 名义静默生效
        // 探针证明该 key 真实可用 → 同步复位传输层加密失败熔断，否则会出现
        // 「探针通过但传输层仍熔断走明文」的矛盾态（2026-12-23 审查补）
        ta::note_encryption_success(&key_hex);
        // 探针验证的 key 是扫描候选且此前无任何生效来源时，status 组装发生在探针
        // 之前（resolved 仍为 plaintext/空 masked）——不刷新会让前端 toast 显示
        // 「探针通过（当前生效：明文通道）」的自相矛盾文案（2026-12-23 五轮审查补）；
        // 命中值为内置参考常量时报 "builtin"（审查修复 2026-12-24 F①）
        if !st.resolved_valid {
            st.resolved_source = builtin_or_auto(&key_hex).to_string();
            st.resolved_valid = true;
            st.resolved_key_masked = ta::key_masked(&key_hex);
            st.guidance = None;
        }
    }
    st.probe_result = Some(outcome);
    st
}

/// 内置参考 key 身份判定（docker ⑨ 归一化）：容忍 0x/0X 前缀与大写形态——
/// 裸串比较会把同 key 的 "0x…" 变体误判为非常量（重复追加候选/虚假归因）
fn cand_is_default_key(c: &str) -> bool {
    match crate::api_server::trae_agent::parse_key_hex(c) {
        Some(k) => {
            let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
            hex == crate::api_server::trae_agent::DEFAULT_BASE_KEY_HEX
        }
        None => false,
    }
}

/// 启动期 BASE_KEY 自动提取（issue #277 双模式，main.rs setup 后台线程调用）：
/// 手动/环境变量/已持久化自动 key/进程缓存任一格式合法 → 跳过不覆盖；否则定位
/// 本地 Trae 客户端 → harness.dll 扫描候选（缺 dll/无候选按空候选继续，不再落
/// 失败级日志——新版客户端不内嵌 key 属常态，2026-12-24 F③）→ 逐个零积分探针
/// （agent_version=v4 → 8000001）验证 → 首个通过者持久化写入启动自动提取槽
/// （settings.trae_agent_base_key_auto，独立于手动录入字段）并同步进程内缓存
/// （传输层立即生效）。探针需要池内账号 JWT（vault 回填）——**未经验证的候选
/// 绝不写盘**（防止错误候选抢占加密通道，审查纪律同 UI「自动获取」）。
/// 无客户端/无候选/无可用账号均返回 Ok(None) 不阻断启动；返回 Some(hex) =
/// 已提取并持久化。
/// 旧数据兼容：曾写入手动字段的存量提取值由 trae_agent::resolve_base_key 的手动级
/// 命中，维持 manual 语义，无需迁移
pub fn trae_agent_startup_key_extract(state: &AppState) -> Result<Option<String>, String> {
    use crate::api_server::trae_agent as ta;
    // 任一显式 key 来源已存在（手动字段 / 环境变量 / 启动提取落盘槽 / 进程内
    // 缓存）→ 不覆盖。审查修复（2026-12-24 M1）：trae_agent::resolve_base_key
    // 修复 A 后解析链已含落盘槽级（env 级之后、进程缓存级之前），槽值合法时
    // 上一判定直接命中返回——此处不再重复补判回灌（原块已不可达，其「解析链
    // 只有三级」注释亦与修复 A 矛盾，一并删除）
    if ta::resolve_base_key(&state.data_dir).is_some() {
        return Ok(None);
    }
    let loc = app_locate_inner(state, "trae");
    let Some(exe) = loc.exe else {
        return Ok(None);
    };
    // 审查修复（2026-12-24 F③）：auto_extract Err（缺 harness.dll / 无候选）按
    // Ok(空候选) 处理——新版客户端不再静态嵌入 BASE_KEY 属常态而非故障，不再
    // 每次启动落失败级日志；候选为空时下方末位恒追加参考常量照常探针
    let mut cands = ta::auto_extract(&exe).unwrap_or_default();
    // 客户端新版已不再静态嵌入 BASE_KEY（dll 候选可能全部假阳性）——追加参考
    // 常量作末位候选，探针通过才持久化，纪律同扫描候选
    // 审查修复（docker ⑨）：常量去重改归一化身份比较（裸串比较会漏 0x/大写形态）
    if !cands.iter().any(|c| cand_is_default_key(c)) {
        cands.push(ta::DEFAULT_BASE_KEY_HEX.to_string());
    }
    // 探针身份：池内首个带 JWT 账号（vault::load_accounts 回填；启动时 vault 迁移已完成）
    let accounts = crate::vault::load_accounts(state);
    let probe_acct = accounts.accounts.iter().find(|a| {
        !a.jwt.trim().is_empty() && a.user_id.as_deref().map(|u| !u.is_empty()).unwrap_or(false)
    });
    let Some(acct) = probe_acct else {
        // 无法探针：宁走明文也不写未验证 key（加密失败兜底有代价，错误 key 每请求都白打一轮）
        crate::fs_utils::app_log(
            &state.data_dir,
            "BASE_KEY 启动提取：本地客户端扫描到候选但池内无可用账号 JWT，跳过持久化（走明文模式）",
        );
        return Ok(None);
    };
    let uid = acct.user_id.clone().unwrap_or_default();
    let device_id = crate::commands::accounts::derive_device(&uid).device_id;
    let machine_id = crate::api_server::pool::seeded_hex(64, &uid, "mach");
    for c in cands {
        let Some(key) = ta::parse_key_hex(&c) else {
            continue;
        };
        if ta::probe_key(&acct.jwt, &uid, &device_id, &machine_id, &key).is_ok() {
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            // 持久化到启动自动提取槽（kv 原子读改写；值相同则不写盘）。
            // 审查修复（2026-12-24 C）：改写独立槽 trae_agent_base_key_auto，
            // 不再占用手动录入字段 trae_agent_base_key
            let store = crate::store::db(&state.data_dir);
            store.kv_update("app_settings", |current| {
                let changed = current
                    .get(ta::AUTO_KEY_SETTINGS_FIELD)
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim() != hex)
                    .unwrap_or(true);
                if changed {
                    // 审查修复（docker D）：槽位根损坏为非 JSON 对象时 as_object_mut
                    // 返回 None 会静默跳过写入仍假成功——fail-closed 上抛
                    let Some(obj) = current.as_object_mut() else {
                        return Err(
                            "app_settings 条目损坏为非 JSON 对象，BASE_KEY 启动提取槽写入失败".to_string(),
                        );
                    };
                    obj.insert(ta::AUTO_KEY_SETTINGS_FIELD.to_string(), serde_json::json!(hex));
                }
                Ok::<_, String>(changed)
            })?;
            // 进程内立即生效（传输层解析链新增落盘槽级，TTL 10s 内必然读到；
            // 手动键缓存与本槽无关，不再触发 invalidate_manual_cache no-op——
            // 审查修复 2026-12-24 F④）
            ta::set_auto_key(Some(hex.clone()));
            // 审查修复（docker ⑬）：日志归因如实——内置常量命中不得虚假归因
            // 「从本地 Trae 客户端扫描」（新版客户端不内嵌 key，常量兜底属常态）
            let attribution = if cand_is_default_key(&hex) {
                "内置参考 key 命中".to_string()
            } else {
                format!("从本地 Trae 客户端（{exe}）扫描候选命中")
            };
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "BASE_KEY 启动提取：{attribution}，已写入启动自动提取槽（{}），Agent 通道切换加密模式",
                    ta::key_masked(&hex)
                ),
            );
            return Ok(Some(hex));
        }
    }
    crate::fs_utils::app_log(
        &state.data_dir,
        "BASE_KEY 启动提取：本地客户端候选探针全部未通过，跳过持久化（走明文模式）",
    );
    Ok(None)
}
