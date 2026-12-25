//! 进程管理（原 PS Stop-Trae / Start-Trae 对译）：
//! 三级关闭 = 优雅关闭（EnumWindows→PostMessageW(WM_CLOSE)，让 Electron 正常落盘
//! 避免 leveldb/vscdb 文件锁）→ 强杀（TerminateProcess）→ 等待完全退出；
//! 启动支持 --proxy-server 注入（C1 一键以账号打开走代理抓包）。

use std::time::{Duration, Instant};

use sysinfo::{ProcessesToUpdate, System};

use super::{profile, profile::AppProfile, ProgressSink, Session};

/// sysinfo System 句柄持有成本高（快照全进程表），封装短生命周期枚举
fn snapshot() -> System {
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys
}

/// 进程名是否 ∈ 精确白名单（Get-Process -Name 语义，大小写不敏感）
/// 审查修复（实测 2026-09-15）：sysinfo（NtQuerySystemInformation ImageName）在
/// Windows 上返回的映像名**带 .exe 后缀**（如 "Doubao.exe"），而白名单为不带后缀
/// 形态——精确比较恒不命中 → list_procs 恒空 → stop_app 恒报「未运行」从不关闭
/// 客户端，快照在运行中被覆盖 + 启动变多开（豆包/CodeBuddy/TRAE 全线「切换不生效」
/// 的根因）。匹配前统一剥离 .exe 后缀（大小写不敏感）。
fn name_matches(prof: &AppProfile, name: &str) -> bool {
    let base = strip_exe_suffix(name);
    prof.proc_names.iter().any(|n| base.eq_ignore_ascii_case(n))
}

/// 审查修复（M5/W5，2026-10-16 双客户端并存实测）：共用映像名 "CodeBuddy" 的
/// 归属仲裁（ImageArk 布尔等式 is_self = marker.exists() == owner_is_self）。
/// 返回 false = 本档案在当前安装布局下无权操作该映像（并存布局杀国际会误杀
/// 国内实例、老单布局杀国内会误杀国际实例），调用方必须跳过该进程。
/// 仅歧义映像名受仲裁；白名单内其余无歧义名（"CodeBuddy CN" 等）直通。
/// 四消费点统一接入：list_procs / running_exe_of / pid_alive_matching / kill_pids。
fn ark_allows(prof: &AppProfile, name: &str) -> bool {
    let Some(ark) = &prof.image_ark else {
        return true;
    };
    let base = strip_exe_suffix(name);
    if !ark.ambiguous.iter().any(|a| base.eq_ignore_ascii_case(a)) {
        return true;
    }
    ark.marker.exists() == ark.owner_is_self
}

/// 剥离映像名尾部的 ".exe"（大小写不敏感；无后缀原样返回）。
/// 用 get 防多字节字符下标越界（非字符边界时 get 返回 None → 原样返回）。
fn strip_exe_suffix(name: &str) -> &str {
    if name.len() > 4 {
        if let Some(base) = name.get(..name.len() - 4) {
            if name[base.len()..].eq_ignore_ascii_case(".exe") {
                return base;
            }
        }
    }
    name
}

/// 枚举目标应用进程（精确映像名匹配）。返回 (pid, exe 全路径)——
/// Stop 前缓存 exe、Find-TraeExe 第 5 级复用。
pub fn list_procs(prof: &AppProfile) -> Vec<(u32, Option<std::path::PathBuf>)> {
    let sys = snapshot();
    sys.processes()
        .iter()
        .filter(|(_, p)| {
            let name = &p.name().to_string_lossy();
            name_matches(prof, name) && ark_allows(prof, name)
        })
        .map(|(pid, p)| (pid.as_u32(), p.exe().map(|e| e.to_path_buf())))
        .collect()
}

pub fn is_running(sess: &Session) -> bool {
    !list_procs(&sess.prof).is_empty()
}

/// exe 发现第 5 级专用（PS 322-333）：proc_patterns 通配组命中（大小写不敏感，
/// PS Get-Process -Name 'Trae*'/'TRAE*' 语义）的进程 → 取 exe 全路径（首个命中）。
/// 与 list_procs 的精确 proc_names 组双轨并存（PS 同款：Find 用 ProcPatterns、
/// Stop 用 ProcNames）。
pub fn running_exe_of(prof: &AppProfile) -> Option<std::path::PathBuf> {
    let sys = snapshot();
    sys.processes()
        .iter()
        .filter(|(_, p)| {
            let name = p.name().to_string_lossy();
            // M5/W5：glob 命中后仍须经映像归属仲裁（"CodeBuddy.exe" glob 在老单
            // 布局下会命中国内同名映像，国际档案不得取其 exe）
            prof.proc_patterns.iter().any(|pat| super::glob_match_ci(pat, &name)) && ark_allows(prof, &name)
        })
        .find_map(|(_, p)| p.exe().map(|e| e.to_path_buf()))
}

// ── 环境检测用进程查询（零子进程）──────────────────────────────────────────

/// 进程映像名集合快照的复用时长：环境检测在「一轮界面切换」里会被概览页与顶栏各问
/// 一次（Buddy 一次切换实测 5 次），短 TTL 复用同一份进程表快照即可。
const PROC_NAME_TTL: Duration = Duration::from_secs(2);

/// 全进程映像名集合（剥离 `.exe` 后缀、统一小写）。
/// 原实现用 `tasklist` 子进程逐次探测（单次实测 ~260ms），改为 sysinfo 枚举一次 +
/// 短 TTL 复用。注意：关闭/强杀轮询需实时快照，走 `list_procs`，不要用本缓存。
pub fn running_name_set() -> std::sync::Arc<std::collections::HashSet<String>> {
    type Entry = (Instant, std::sync::Arc<std::collections::HashSet<String>>);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Entry>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, set)) = guard.as_ref() {
        if at.elapsed() < PROC_NAME_TTL {
            return set.clone();
        }
    }
    let set: std::sync::Arc<std::collections::HashSet<String>> = std::sync::Arc::new(
        snapshot()
            .processes()
            .values()
            .map(|p| {
                let name = p.name().to_string_lossy();
                strip_exe_suffix(&name).to_ascii_lowercase()
            })
            .collect(),
    );
    *guard = Some((Instant::now(), set.clone()));
    set
}

/// 是否有任一映像名命中（Get-Process -Name 语义：精确名、大小写不敏感、自动兼容
/// sysinfo 的 `.exe` 后缀形态）。环境检测专用，零子进程。
pub fn any_running(names: &[&str]) -> bool {
    let set = running_name_set();
    names
        .iter()
        .any(|n| set.contains(strip_exe_suffix(n).to_ascii_lowercase().as_str()))
}

/// 精确映像名命中的进程 exe 全路径（首个命中）：`Get-Process -Name @(...) | Select -First 1`
/// 的进程内等价实现（原 `env::process_exe_path` 走 powershell，单次 ~1.2s）。
/// 需要返回路径，故取实时快照，不复用只存名字的 `running_name_set`。
pub fn running_exe_exact(names: &[&str]) -> Option<std::path::PathBuf> {
    snapshot()
        .processes()
        .values()
        .filter(|p| {
            let name = p.name().to_string_lossy();
            names
                .iter()
                .any(|want| strip_exe_suffix(&name).eq_ignore_ascii_case(strip_exe_suffix(want)))
        })
        .find_map(|p| p.exe().map(|e| e.to_path_buf()))
}

// ── 画像漂移探针（issue #310 观测项，2026-12-25）────────────────────────────
// 实测形态：Buddy 5.13.2 主进程由 WorkBuddy.exe 改名 WorkBuddy-app.exe（stub
// 启动器 + versions\<版本>\ 布局）——精确白名单恒 miss，stop_app 恒报「未运行」
// 从不关客户端：恢复在运行中被覆盖、启动走单实例拉回旧会话，切换必 30s 超时。
// 探针在 stop 阶段扫「安装目录之下、映像名不在任何档案白名单」的存活进程，命中
// 即告警并随会话暂存（Session::stop_drift_procs），切换超时/回退文案追加归因——
// 让下次改名第一时间在 switcher.log 现形，而非依赖用户复现 + 人工对日志。

/// 归一化家族名：小写 + 去空白（"WorkBuddy AI" → "workbuddyai"）。仅用于家族
/// 前缀仲裁；proc_names 白名单带空格，比对用普通小写，两者不可混用
fn norm_family(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// 疑似客户端进程判定（纯函数，供单测直测）：
/// ①映像名不在任何档案白名单（新旧名一律不算漂移）；
/// ②非更新/卸载/修复辅助进程（常驻服务不算）；
/// ③属本档案家族前缀（防同装目录的他族客户端串台——WorkBuddy 与 WorkBuddyAI
///   共用 Programs\WorkBuddy，CN 操作时不得把国际端改名进程误报为本端漂移；
///   更长的同族名优先认领前缀）。
fn is_drift_stem(stem: &str, prof: &AppProfile, known: &[String], family_norms: &[String]) -> bool {
    let stem_l = stem.to_ascii_lowercase();
    if known.iter().any(|n| *n == stem_l) {
        return false;
    }
    const NOISE: [&str; 6] = ["update", "uninstall", "repair", "crashpad", "setup", "install"];
    if NOISE.iter().any(|n| stem_l.contains(n)) {
        return false;
    }
    let self_norm = norm_family(&prof.app_name);
    // 家族前缀仲裁用去空白归一化的 stem（与 norm_family 同口径）：带空格映像名
    //（沿用 "WorkBuddy AI.exe" 命名风格的未来改名形态）若用原 stem 比对，
    // "workbuddy ai-app2".starts_with("workbuddyai") 恒 false，CN 档案 stop 阶段
    // 会把国际端改名进程误归因为本端漂移（审查修复：仅观测告警面，不涉误杀）
    let stem_norm = norm_family(stem);
    if !stem_norm.starts_with(&self_norm) {
        return false;
    }
    if family_norms.iter().any(|f| f.len() > self_norm.len() && stem_norm.starts_with(f)) {
        return false;
    }
    true
}

/// 本档案安装目录前缀集（小写、带尾分隔符；供测试的纯函数）：
/// exe_candidates 各自父目录 + exe_cache 父目录（settings 手动指定路径的用户，
/// 其安装目录最准）。尾分隔符必须有——"…\WorkBuddy" 是 "…\WorkBuddyCN" 的
/// 字符串前缀，组件级比对才能防混串。
fn install_dir_prefixes(prof: &AppProfile, exe_cache: Option<&std::path::Path>) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    let push = |p: &std::path::Path, out: &mut Vec<String>| {
        if let Some(dir) = p.parent() {
            let mut s = dir.to_string_lossy().to_ascii_lowercase();
            if !s.ends_with('\\') {
                s.push('\\');
            }
            if !out.contains(&s) {
                out.push(s);
            }
        }
    };
    for c in &prof.exe_candidates {
        push(c, &mut prefixes);
    }
    if let Some(cache) = exe_cache {
        push(cache, &mut prefixes);
    }
    prefixes
}

/// exe 是否落在本档案安装目录之下（小写字符串前缀 + 尾分隔符，语义见上）
fn exe_under_install_dirs(exe_l: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|pfx| exe_l.starts_with(pfx))
}

/// 全档案扫描上下文：已知名并集（小写）+ 各档案归一化家族名。
/// profile_for 只用 app_data_dir 拼 profiles_dir，传 temp 目录无副作用。
fn family_scan_context() -> (Vec<String>, Vec<String>) {
    const ALL: [crate::switcher::TargetApp; 8] = [
        crate::switcher::TargetApp::Trae,
        crate::switcher::TargetApp::Doubao,
        crate::switcher::TargetApp::WorkBuddy,
        crate::switcher::TargetApp::CodeBuddy,
        crate::switcher::TargetApp::Qoder,
        crate::switcher::TargetApp::QoderWork,
        crate::switcher::TargetApp::WorkBuddyAI,
        crate::switcher::TargetApp::CodeBuddyAI,
    ];
    let mut known = Vec::new();
    let mut families = Vec::new();
    for t in ALL {
        let p = profile::profile_for(t, std::env::temp_dir().as_path());
        known.extend(p.proc_names.iter().map(|n| n.to_ascii_lowercase()));
        families.push(norm_family(p.app_name));
    }
    (known, families)
}

/// 扫描「疑似本应用客户端但映像名未入任何档案白名单」的存活进程。
/// 返回 "映像名（完整路径）" 列表；无 exe 路径的进程跳过。
fn unexpected_family_procs(sess: &Session) -> Vec<String> {
    let prefixes = install_dir_prefixes(&sess.prof, sess.exe_cache.as_deref());
    if prefixes.is_empty() {
        return Vec::new();
    }
    let (known, families) = family_scan_context();
    snapshot()
        .processes()
        .iter()
        .filter_map(|(_, p)| {
            let exe = p.exe()?;
            let exe_l = exe.to_string_lossy().to_ascii_lowercase();
            if !exe_under_install_dirs(&exe_l, &prefixes) {
                return None;
            }
            let name = p.name().to_string_lossy().to_string();
            let stem = strip_exe_suffix(&name);
            if is_drift_stem(stem, &sess.prof, &known, &families) {
                Some(format!("{name}（{}）", exe.display()))
            } else {
                None
            }
        })
        .collect()
}

/// stop 阶段漂移告警：命中即 Warn（落 switcher.log + 前端进度）并暂存进会话，
/// 供切换超时/回退文案追加归因。
fn warn_drift_procs(sess: &mut Session, sink: &dyn ProgressSink) {
    let drift = unexpected_family_procs(sess);
    if drift.is_empty() {
        return;
    }
    sess.stop_drift_procs = drift.clone();
    sink.step(
        "stop",
        super::StepStatus::Warn,
        &format!(
            "发现疑似 {} 客户端进程：{}——映像名不在进程画像白名单内，客户端新版可能已改名主进程，\
             旧实例未被关闭会覆盖恢复的登录态；若本次操作未生效，请携带 switcher.log 反馈",
            sess.prof.app_name,
            drift.join("、")
        ),
    );
}


/// Stop-Trae 对译：三级关闭。
/// 自身/父进程排除逻辑不再需要：精确映像名匹配（Trae CN.exe 等）永不命中
/// ai-work-assistant.exe；旧版进程名「Trae Work 助手」的兼容排除为死代码，删除
///（8.2 #2 有意差异）。
pub fn stop_app(sess: &mut Session, sink: &dyn ProgressSink) -> Result<(), String> {
    let procs = list_procs(&sess.prof);
    if procs.is_empty() {
        sink.step("stop", super::StepStatus::Skip, &format!("{} 未运行", sess.prof.app_name));
        // 进程未运行时也尝试查找 exe 路径并缓存（PS 450-457）
        if sess.exe_cache.is_none() {
            sess.exe_cache = super::locate::find_exe(sess);
        }
        // 画像漂移探针（issue #310）：白名单恒 miss 的客户端残留实例在此现形。
        // 放 find_exe 之后——exe_cache（settings 手动指定路径）父目录一并纳入扫描
        warn_drift_procs(sess, sink);
        return Ok(());
    }
    sink.step(
        "stop",
        super::StepStatus::Running,
        &format!("正在关闭 {}", sess.prof.app_name),
    );

    // 在关闭前缓存 exe 路径，供 Start 复用（进程退出后第 5 级发现失效）。
    // sysinfo exe() 可能返回短名/大小写形态不同的同一路径——经 path_eq 规范化比对
    // 防重复覆盖缓存（规则 R4）
    if let Some((_, Some(exe))) = procs
        .iter()
        .find(|(_, e)| e.as_ref().map(|p| profile::exe_matches(p, &sess.prof)).unwrap_or(false))
    {
        let same = sess
            .exe_cache
            .as_ref()
            .map(|c| super::path_eq(c, exe))
            .unwrap_or(false);
        if !same {
            sess.exe_cache = Some(exe.clone());
        }
    }

    // 一级：优雅关闭（EnumWindows→PostMessageW(WM_CLOSE)，等价 PS CloseMainWindow
    // 的全窗口版——覆盖多窗口 Electron 应用），等待 graceful_wait_secs
    for (pid, _) in &procs {
        post_wm_close(*pid);
    }
    sink.step(
        "stop",
        super::StepStatus::Running,
        &format!(
            "已发送优雅关闭请求，等待进程退出（最长 {} 秒）",
            sess.prof.graceful_wait_secs
        ),
    );
    // 审查修复（L12）：等待与强杀收窄到 stop 前捕获的 PID 集合——优雅关闭等待
    // 期间用户新启的实例不属本次关闭目标，不应被映像名全量匹配连带关闭
    //（对齐 stop_spawned 的 PID 精确语义，含 PID 复用防护）
    let pids: Vec<u32> = procs.iter().map(|(pid, _)| *pid).collect();
    if !wait_gone_pids(&pids, &sess.prof, Duration::from_secs(sess.prof.graceful_wait_secs)) {
        // 二级：仍有存活进程 → 强杀（仅限捕获的 PID）
        sink.step("stop", super::StepStatus::Warn, "优雅关闭超时，强制结束进程");
        kill_pids(&pids, &sess.prof);
    }
    // 三级：等待完全退出 ≤5 秒（强杀后 handle 释放）
    if !wait_gone_pids(&pids, &sess.prof, Duration::from_secs(5)) {
        sink.step(
            "stop",
            super::StepStatus::Error,
            "进程未在 5 秒内完全退出，可能仍有文件锁，请手动关闭后重试",
        );
    }
    // 画像漂移探针（issue #310）：白名单内进程已关闭，但改名的新主进程可能仍活着
    //（本轮不会被杀，恢复内容会被它覆盖）——同样告警并暂存
    warn_drift_procs(sess, sink);
    Ok(())
}

/// 按 PID 精确关闭（保活专用）：只处理给定 PID 集合中「仍存活且映像名匹配」的
/// 进程，绝不触碰运行中的其他实例——消除 keepalive「启动后 8 秒等待窗口内
/// 用户手动开启应用 → stop 连带误关」的 TOCTOU 风险，同时防 PID 复用误杀
///（PID 存在但映像名不匹配 → 视为原进程已退出，跳过）。
/// 三级关闭策略与 stop_app 一致：WM_CLOSE 优雅关闭 → 按 PID 强杀 → 等待退出。
/// Electron 主进程收到 WM_CLOSE 后其子进程随之正常退出（避免 leveldb 文件锁）。
pub fn stop_spawned(sess: &mut Session, sink: &dyn ProgressSink, pids: &[u32]) -> Result<(), String> {
    // stop 前重检（重执行一次 is_running 语义）：比对启动时刻记录的 PID 集合，
    // 只保留「仍存活且映像名匹配」的 PID——spawn 实例已自行退出则无需关闭
    let sys = snapshot();
    let alive: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| pid_alive_matching(&sys, *pid, &sess.prof))
        .collect();
    drop(sys);
    if alive.is_empty() {
        sink.step(
            "stop",
            super::StepStatus::Skip,
            &format!("本次启动的 {} 实例已自行退出，无需关闭", sess.prof.app_name),
        );
        return Ok(());
    }
    let pid_list = alive
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    sink.step(
        "stop",
        super::StepStatus::Running,
        &format!("正在关闭本次启动的 {}（PID {}）", sess.prof.app_name, pid_list),
    );

    // 一级：优雅关闭（仅投递 spawn PID 的窗口，不波及其他实例）
    for pid in &alive {
        post_wm_close(*pid);
    }
    sink.step(
        "stop",
        super::StepStatus::Running,
        &format!(
            "已发送优雅关闭请求，等待进程退出（最长 {} 秒）",
            sess.prof.graceful_wait_secs
        ),
    );
    if !wait_gone_pids(&alive, &sess.prof, Duration::from_secs(sess.prof.graceful_wait_secs)) {
        // 二级：仍有存活 PID → 按 PID 强杀（不使用映像名 kill_all，防误伤）
        sink.step("stop", super::StepStatus::Warn, "优雅关闭超时，按 PID 强制结束");
        kill_pids(&alive, &sess.prof);
    }
    // 三级：等待完全退出 ≤5 秒
    if !wait_gone_pids(&alive, &sess.prof, Duration::from_secs(5)) {
        sink.step(
            "stop",
            super::StepStatus::Error,
            "本次启动实例未在 5 秒内完全退出，可能仍有文件锁，请手动关闭后重试",
        );
    }
    Ok(())
}

/// PID 是否存活且映像名匹配白名单（PID 复用防护：复用后映像名不同 → 视为已退出）
fn pid_alive_matching(sys: &System, pid: u32, prof: &AppProfile) -> bool {
    sys.process(sysinfo::Pid::from_u32(pid))
        .map(|p| {
            let name = p.name().to_string_lossy();
            name_matches(prof, &name) && ark_allows(prof, &name)
        })
        .unwrap_or(false)
}

/// 在 deadline 内等待给定 PID 全部退出（1s 轮询）。
/// 审查修复（PID 复用防护，与 stop_spawned 初始 alive 过滤同口径）：
/// 按「存活 + 映像名匹配」判定——原进程退出后 PID 被无关进程复用时，
/// 身份不匹配视同已退出，不再无谓等满超时。
fn wait_gone_pids(pids: &[u32], prof: &AppProfile, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        let sys = snapshot();
        if !pids.iter().any(|pid| pid_alive_matching(&sys, *pid, prof)) {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// 按 PID 强杀（sysinfo TerminateProcess）。
/// 审查修复（PID 复用防护，与 stop_spawned 初始 alive 过滤同口径）：
/// PID 已退出或身份不匹配（复用为无关进程）时静默跳过，绝不误杀。
fn kill_pids(pids: &[u32], prof: &AppProfile) {
    let sys = snapshot();
    for pid in pids {
        if !pid_alive_matching(&sys, *pid, prof) {
            continue;
        }
        if let Some(p) = sys.process(sysinfo::Pid::from_u32(*pid)) {
            let _ = p.kill();
        }
    }
}

/// Start-Trae 对译（PS 460-473）：可选 --proxy-server 注入。
/// PS 双行输出对译：start error「未找到 X 安装路径，请在设置中指定」
/// + throw「未找到 X 可执行文件」→ 顶层 catch fatal「失败: …」（经 thrown 补发）。
pub fn start_app(sess: &mut Session, sink: &dyn ProgressSink) -> Result<(), String> {
    start_app_pid(sess, sink).map(|_| ())
}

/// start_app 的 PID 版（保活精确关闭用）：spawn 后返回主进程 PID，
/// 供 keepalive 流程在关闭阶段按 PID 精确命中本次自己启动的实例。
pub fn start_app_pid(sess: &mut Session, sink: &dyn ProgressSink) -> Result<u32, String> {
    let Some(exe) = super::locate::find_exe(sess) else {
        sink.step(
            "start",
            super::StepStatus::Error,
            &format!("未找到 {} 安装路径，请在设置中指定", sess.prof.app_name),
        );
        return Err(super::thrown(
            sink,
            &format!("未找到 {} 可执行文件", sess.prof.app_name),
        ));
    };
    let mut cmd = std::process::Command::new(&exe);
    // 子进程收口（macOS 审查 #14）：GUI 启动客户端不闪控制台窗口
    // （CREATE_NO_WINDOW；切换器 spawn 的都是 Electron GUI 子进程，无副作用）
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if let Some(port) = sess.launch_proxy_port.filter(|p| *p > 0) {
        sink.step(
            "start",
            super::StepStatus::Running,
            &format!(
                "正在启动 {}（注入代理 127.0.0.1:{port}）: {}",
                sess.prof.app_name,
                exe.display()
            ),
        );
        // 规则 R1：参数数组传值（标准库按 MSVCRT 规则自动加引号，空格路径安全），
        // 禁止手拼命令行字符串
        cmd.arg(format!("--proxy-server=http://127.0.0.1:{port}"));
    } else {
        sink.step(
            "start",
            super::StepStatus::Running,
            &format!("正在启动 {}: {}", sess.prof.app_name, exe.display()),
        );
    }
    // 分离启动（对齐 PS Start-Process，不等待）；启动失败 throw → 顶层 catch fatal。
    // 记录 spawn 主进程 PID：Electron 主进程关闭时其子进程（GPU/renderer 等）随之退出，
    // 关闭阶段按此 PID 精确命中本次实例。
    // 静默子进程 stdio：客户端（Electron）自身的弃用警告/RequestStore 日志
    // 不再混入应用控制台（客户端有自己的日志文件，排障不受影响）
    let child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
        super::thrown(sink, &format!("启动 {} 失败: {e}", sess.prof.app_name))
    })?;
    let pid = child.id();
    Ok(pid)
}

/// 向 pid 的所有顶层窗口投递 WM_CLOSE（PS $proc.CloseMainWindow() 的全窗口版，
/// 覆盖多窗口 Electron 应用；投递不阻塞）
pub fn post_wm_close(pid: u32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };
    // windows-sys 0.59：LPARAM 为 isize 类型别名、BOOL 为 i32 类型别名
    unsafe extern "system" fn cb(hwnd: windows_sys::Win32::Foundation::HWND, lparam: isize) -> i32 {
        let pid_of_interest = lparam as u32;
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == pid_of_interest {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        1 // TRUE：继续枚举
    }
    unsafe { EnumWindows(Some(cb), pid as isize) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::switcher::TargetApp;

    fn prof(app: TargetApp) -> AppProfile {
        profile::profile_for(app, std::env::temp_dir().as_path())
    }

    #[test]
    fn image_ark_归属仲裁双向() {
        let _lock = crate::switcher::test_io_lock();
        let dir = std::env::temp_dir().join(format!("sw-ark-test-{}", std::process::id()));
        let marker = dir.join("CodeBuddy.exe");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 覆盖为测试专用 marker（档案默认 marker 指向本机真实安装路径，
        // 存在性随环境变化，测试必须确定性）
        let mk = |owner_is_self: bool| profile::ImageArk {
            marker: marker.clone(),
            owner_is_self,
            ambiguous: &["CodeBuddy"],
        };
        let mut intl = prof(TargetApp::CodeBuddyAI);
        intl.image_ark = Some(mk(true));
        let mut cn = prof(TargetApp::CodeBuddy);
        cn.image_ark = Some(mk(false));
        // 无仲裁档案（image_ark=None）恒允许
        assert!(ark_allows(&prof(TargetApp::Doubao), "Doubao.exe"));
        // 布局一：国际 exe 在盘（并存布局）——歧义映像 "CodeBuddy" 归国际版
        std::fs::write(&marker, b"").unwrap();
        assert!(ark_allows(&intl, "CodeBuddy.exe"));
        assert!(ark_allows(&intl, "codebuddy.EXE"));
        assert!(!ark_allows(&cn, "CodeBuddy"));
        // 无歧义名（国内 CN 映像）不受仲裁直通——并存时国内端仍可正常关闭
        assert!(ark_allows(&cn, "CodeBuddy CN.exe"));
        // 布局二：国际 exe 不在盘（老单布局）——歧义映像 "CodeBuddy" 归国内
        std::fs::remove_file(&marker).unwrap();
        assert!(!ark_allows(&intl, "CodeBuddy.exe"));
        assert!(ark_allows(&cn, "CodeBuddy"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_matches_兼容sysinfo带exe后缀() {
        // 实测根因回归：sysinfo ImageName 带 .exe 后缀，白名单不带——必须能命中
        let p = prof(TargetApp::Doubao);
        assert!(name_matches(&p, "Doubao.exe"));
        assert!(name_matches(&p, "DOUBAO.EXE"));
        assert!(name_matches(&p, "Doubao"));
        assert!(!name_matches(&p, "DoubaoUpdate.exe"));
        let trae = prof(TargetApp::Trae);
        assert!(name_matches(&trae, "Trae CN.exe"));
        // 白名单外（TRAE SOLO CN 随 Trae Work 退役）拒绝
        assert!(!name_matches(&trae, "TRAE SOLO CN.exe"));
        // 自身应用不应命中任何白名单
        let cb = prof(TargetApp::CodeBuddy);
        assert!(!name_matches(&cb, "ai-work-assistant.exe"));
    }

    #[test]
    fn workbuddy_新旧主进程名并存且不串台() {
        // issue #310（2026-12-25 实测 Buddy 5.13.2）：主进程改名 WorkBuddy-app.exe
        //（stub 启动器 + versions\<版本>\ 布局）——旧白名单恒 miss，stop_app 恒报
        //「未运行」从不关客户端：恢复在运行中被覆盖 + 启动单实例拉起旧会话，
        // 切换必 30s 超时。锁定新旧名都命中、国际端互不误杀。
        let cn = prof(TargetApp::WorkBuddy);
        assert!(name_matches(&cn, "WorkBuddy.exe"));
        assert!(name_matches(&cn, "WorkBuddy-app.exe"));
        assert!(!name_matches(&cn, "WorkBuddyAI-app.exe"));
        assert!(!name_matches(&cn, "WorkBuddyUpdate.exe"));
        let ai = prof(TargetApp::WorkBuddyAI);
        assert!(name_matches(&ai, "WorkBuddyAI-app.exe"));
        assert!(name_matches(&ai, "WorkBuddyAI.exe"));
        assert!(!name_matches(&ai, "WorkBuddy-app.exe"));
        // 第 5 级 exe 发现（proc_patterns 精确 glob）同样认得新主进程名
        assert!(crate::switcher::glob_match_ci("WorkBuddy-app.exe", "WorkBuddy-app.exe"));
        assert!(!crate::switcher::glob_match_ci(
            "WorkBuddy-app.exe",
            "WorkBuddyAI-app.exe"
        ));
    }

    #[test]
    fn is_drift_stem_漂移判定语义() {
        let cn = prof(TargetApp::WorkBuddy);
        let (known, families) = family_scan_context();
        // 白名单已知名一律不报（含 #310 新旧主进程名）
        assert!(!is_drift_stem("WorkBuddy", &cn, &known, &families));
        assert!(!is_drift_stem("WorkBuddy-app", &cn, &known, &families));
        assert!(!is_drift_stem("WorkBuddyAI-app", &cn, &known, &families));
        // 假想的未来改名 → 报
        assert!(is_drift_stem("WorkBuddy-app2", &cn, &known, &families));
        // 同装目录的他族改名不报：更长的同族名优先认领前缀（防 CN/AI 串台）
        assert!(!is_drift_stem("WorkBuddyAI-app2", &cn, &known, &families));
        let ai = prof(TargetApp::WorkBuddyAI);
        assert!(!is_drift_stem("WorkBuddy-app2", &ai, &known, &families));
        assert!(is_drift_stem("WorkBuddyAI-app2", &ai, &known, &families));
        // 更新/卸载/修复辅助进程与常驻服务不报
        assert!(!is_drift_stem("WorkBuddyUpdateService", &cn, &known, &families));
        assert!(!is_drift_stem("RepairApp", &cn, &known, &families));
        assert!(!is_drift_stem("Uninstall WorkBuddy", &cn, &known, &families));
        assert!(!is_drift_stem("WorkBuddyCrashpadHandler", &cn, &known, &families));
    }

    #[test]
    fn install_dir_prefix_组件级边界防混串() {
        let cn = prof(TargetApp::WorkBuddy);
        let prefixes = install_dir_prefixes(&cn, None);
        // 新旧两处安装目录都在候选父级里
        assert!(prefixes.iter().any(|p| p.ends_with("programs\\workbuddy\\")));
        assert!(prefixes.iter().any(|p| p.ends_with("programs\\workbuddycn\\")));
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default().to_ascii_lowercase();
        assert!(exe_under_install_dirs(
            &format!(r"{local}\programs\workbuddy\versions\5.13.2\workbuddy-app.exe"),
            &prefixes
        ));
        assert!(exe_under_install_dirs(
            &format!(r"{local}\programs\workbuddycn\versions\5.13.2\workbuddy-app.exe"),
            &prefixes
        ));
        // 字符串前缀陷阱：…\workbuddy\ 不是 …\workbuddytest\ 的合法目录前缀
        assert!(!exe_under_install_dirs(
            &format!(r"{local}\programs\workbuddytest\workbuddy-app.exe"),
            &prefixes
        ));
        // exe_cache 父目录（settings 手动指定路径）一并纳入
        let with_cache = install_dir_prefixes(
            &cn,
            Some(std::path::Path::new("C:\\custom\\wb\\WorkBuddy.exe")),
        );
        assert!(with_cache.iter().any(|p| p.ends_with("custom\\wb\\")));
    }

    #[test]
    fn list_procs_不误杀前缀相似进程() {
        // 本测试进程名（ai-work-assistant 或其测试变体）不在任何白名单内；
        // Trae 白名单 "Trae CN" 与其无交集——精确映像名匹配永不误命中
        let p = prof(TargetApp::Trae);
        let procs = list_procs(&p);
        // 自身测试进程绝不应命中任何档案白名单
        assert!(procs.iter().all(|(_, exe)| {
            exe.as_ref()
                .map(|e| profile::exe_matches(e, &p))
                .unwrap_or(true)
        }));
    }

    #[test]
    fn running_exe_of_通配组语义() {
        // Doubao 通配组 Doubao* 不应命中本测试进程
        assert!(running_exe_of(&prof(TargetApp::Doubao))
            .map_or(true, |p| profile::exe_matches(&p, &prof(TargetApp::Doubao))));
    }

    #[test]
    fn any_running_命中自身且不误命中() {
        // 环境检测进程查询（原 tasklist 子进程）零子进程化的语义锁定：
        // 自身测试进程必命中；sysinfo 带 .exe 后缀形态同样命中；不存在名字不误命中
        let own = std::env::current_exe().expect("取当前测试进程路径");
        let stem = own
            .file_stem()
            .expect("测试进程应有文件名")
            .to_string_lossy()
            .to_string();
        assert!(any_running(&[&stem]), "自身进程应命中: {stem}");
        assert!(any_running(&[&format!("{stem}.exe")]), "带 .exe 后缀应命中");
        assert!(!any_running(&["aiwork-definitely-not-a-process"]));
    }

    #[test]
    fn running_name_set_ttl内复用同一份快照() {
        let a = running_name_set();
        let b = running_name_set();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn post_wm_close_对不存在pid无副作用() {
        post_wm_close(u32::MAX - 1);
    }

    // ── PID 精确关闭（保活优化）测试 ─────────────────────────────────────────
    // 优化点：stop_spawned 只处理「仍存活且映像名匹配」的 spawn PID，
    // 消除 8s 等待窗口 TOCTOU + PID 复用误杀；以下测试锁定双重防护语义。

    use crate::switcher::{Action, RunArgs, StepStatus};

    /// 收集步骤的内存 Sink（与 switcher::mod tests 的 MemSink 同构，模块私有不可复用）
    struct MemSink {
        steps: std::sync::Mutex<Vec<(String, String, String)>>,
    }
    impl MemSink {
        fn new() -> MemSink {
            MemSink { steps: std::sync::Mutex::new(Vec::new()) }
        }
    }
    impl ProgressSink for MemSink {
        fn step(&self, stage: &str, status: StepStatus, message: &str) {
            self.steps
                .lock()
                .unwrap()
                .push((stage.to_string(), status.as_str().to_string(), message.to_string()));
        }
    }

    /// 构造豆包会话（data_dir 用临时目录，本组测试不做文件 IO）
    fn doubao_session() -> Session {
        Session::new(&RunArgs {
            action: Action::KeepAlive,
            target_app: TargetApp::Doubao,
            user_id: None,
            proxy_port: None,
            include_indexeddb: false,
            expected_current_uid: String::new(),
            machine_id_override: None,
            device_id_override: None,
            data_dir: std::env::temp_dir(),
        })
    }

    #[test]
    fn pid_alive_matching_不存在pid返回false() {
        // u32::MAX - 1 实际不存在：sys.process 返回 None → false
        let sys = snapshot();
        assert!(!pid_alive_matching(&sys, u32::MAX - 1, &prof(TargetApp::Doubao)));
    }

    #[test]
    fn pid_alive_matching_pid复用映像名不匹配返回false() {
        // 本测试进程 PID 真实存在，但映像名不在豆包白名单内：
        // 复现「PID 复用 → 原实例已退出」防护路径，必须判 false（防误杀）
        let sys = snapshot();
        assert!(!pid_alive_matching(&sys, std::process::id(), &prof(TargetApp::Doubao)));
    }

    #[test]
    fn pid_alive_matching_白名单命中存活pid返回true() {
        // 白名单临时替换为本测试进程映像名（leak 成 'static 以适配
        // &'static [&'static str]）：验证「存活 + 匹配」正路径
        let stem = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .expect("无法获取测试进程映像名");
        let leaked: &'static str = Box::leak(stem.into_boxed_str());
        let whitelist: &'static [&'static str] = Box::leak(vec![leaked].into_boxed_slice());
        let mut p = prof(TargetApp::Doubao);
        p.proc_names = whitelist;
        let sys = snapshot();
        assert!(pid_alive_matching(&sys, std::process::id(), &p));
    }

    #[test]
    fn wait_gone_pids_不存在pid立即返回true() {
        // 第一轮枚举即无命中（PID 不存在 → 身份匹配 false）→ 立即 true，不做 1s 轮询空转
        assert!(wait_gone_pids(
            &[u32::MAX - 1, u32::MAX - 2],
            &prof(TargetApp::Doubao),
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn wait_gone_pids_存活pid超时返回false() {
        // 身份匹配口径引入后，「存活」必须同时映像名匹配：白名单临时替换为本测试
        // 进程映像名（leak 成 'static 适配 &'static [&'static str]，同
        // pid_alive_matching_白名单命中存活pid返回true），自身 PID 存活且匹配
        // → 走满超时返回 false（负路径）
        let stem = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .expect("无法获取测试进程映像名");
        let leaked: &'static str = Box::leak(stem.into_boxed_str());
        let whitelist: &'static [&'static str] = Box::leak(vec![leaked].into_boxed_slice());
        let mut p = prof(TargetApp::Doubao);
        p.proc_names = whitelist;
        assert!(!wait_gone_pids(&[std::process::id()], &p, Duration::from_millis(100)));
    }

    #[test]
    fn stop_spawned_本次实例已全部退出时跳过关闭() {
        // spawn PID 已自行退出（用不存在的 PID 模拟）：alive 为空 →
        // 仅发一条 Skip 步骤且返回 Ok，绝不触碰运行中的其他实例
        let mut sess = doubao_session();
        let sink = MemSink::new();
        stop_spawned(&mut sess, &sink, &[u32::MAX - 1, u32::MAX - 2]).unwrap();
        let steps = sink.steps.lock().unwrap();
        assert_eq!(steps.len(), 1, "空 alive 集合只应有一条 Skip 步骤");
        assert_eq!(steps[0].0, "stop");
        assert_eq!(steps[0].1, "skip");
        assert!(steps[0].2.contains("已自行退出"), "实际消息: {}", steps[0].2);
    }
}
