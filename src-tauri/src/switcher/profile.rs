//! 应用档案表（F-48 表驱动）：6 应用 × 4 快照布局（原 trae-switch-bridge.ps1
//! 82-198 行对译）。icube 布局（Trae/Qoder）同为 icube 内核的 VSCode fork，
//! 登录态文件结构完全同构，按档案参数化复用全部切换逻辑；chromium（豆包）/
//! authfile（WorkBuddy/CodeBuddy）布局各有独立快照管线。
//! （2026-10-14：Trae Work 与 Trae CN 合并为单一客户端，TraeWork 档案退役删除）

use std::path::PathBuf;

use super::TargetApp;

/// 快照布局（PS $Script:SnapshotLayout）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layout {
    Icube,
    Chromium,
    /// Electron 根级 Chromium 会话（Qoder Work：userData 根直挂 Network/Local
    /// Storage，无 Default/Profile N 子目录，与 Chromium 布局不同构）
    ElectronRoot,
    Authfile,
}

impl Layout {
    /// 字符串形态（与 PS 值一致，用于日志/错误消息）
    pub fn as_str(self) -> &'static str {
        match self {
            Layout::Icube => "icube",
            Layout::Chromium => "chromium",
            Layout::ElectronRoot => "electron-root",
            Layout::Authfile => "authfile",
        }
    }
}

/// 审查修复（M5/W5，2026-10-16 双客户端并存实测）：进程映像名 "CodeBuddy" 的
/// 归属仲裁。该映像名被国际版（Programs\CodeBuddy\CodeBuddy.exe）与国内老单
/// 安装（无 "CodeBuddy CN" 目录时代的 CodeBuddy.exe）共用，proc_names 精确
/// 匹配无法区分归属。布尔等式 `is_self = marker.exists() == owner_is_self`：
///   - 国内档案 owner_is_self=false：国际 exe 在盘 → "CodeBuddy" 属国际版 →
///     跳过杀（防并存时误杀国际实例）；国际 exe 不在盘 → 老单布局 → 归国内
///   - 国际档案 owner_is_self=true：国际 exe 在盘 → 归国际版 → 允许杀；
///     不在盘 → 跳过（防误杀国内老单布局下的同名国内进程）
#[derive(Clone, Debug)]
pub struct ImageArk {
    /// 归属标记路径（国际版 exe 存在性即「并存布局」的判据）
    pub marker: PathBuf,
    /// marker 存在时进程映像是否归本档案
    pub owner_is_self: bool,
    /// 受仲裁约束的歧义映像名（不带 .exe，精确匹配；白名单内其余无歧义名
    /// 如 "CodeBuddy CN" 不受仲裁直通）
    pub ambiguous: &'static [&'static str],
}

pub struct AppProfile {
    /// 应用显示名（PS $Script:AppName，进入全部进度文案）
    pub app_name: &'static str,
    pub layout: Layout,
    /// 应用真实数据目录（PS $Script:TraeDataDir）
    pub data_dir: PathBuf,
    /// 快照槽根目录（PS $Script:ProfilesDir）
    pub profiles_dir: PathBuf,
    /// app_settings.json 的手动路径键（PS $Script:SettingsPathKey）
    pub settings_path_key: &'static str,
    /// 优雅关闭等待秒数（豆包 8 / WB+CB 5 / 默认 3）
    pub graceful_wait_secs: u64,
    /// 进程名白名单（不带 .exe，精确匹配 = Get-Process -Name 语义；Stop 用）
    pub proc_names: &'static [&'static str],
    /// 进程名通配组（**exe 发现第 5 级专用**，比 Stop 的精确组更宽，再经
    /// exe_names 白名单过滤防串台；PS $Script:ProcPatterns，双轨刻意保留）
    pub proc_patterns: &'static [&'static str],
    /// exe 文件名白名单（Test-ExeMatchesApp 语义：lnk/注册表/进程回退防串台）
    pub exe_names: &'static [&'static str],
    /// .lnk 文件名匹配模式（大小写双形态，PS -like 语义）
    pub lnk_patterns: &'static [&'static str],
    /// 注册表 DisplayName 匹配模式
    pub reg_patterns: &'static [&'static str],
    /// exe 候选路径（环境变量展开后的绝对路径，PS $Script:ExeCandidates）
    pub exe_candidates: Vec<PathBuf>,
    /// 仅 CodeBuddy：L3 vscdb 登录真源目录（%APPDATA%\CodeBuddy CN\User\globalStorage）
    pub cb_global_storage_dir: Option<PathBuf>,
    /// icube 布局快照白名单（F-80 M3 档案化：TRAE_ICUBE_ITEMS / QODER_IDE_ITEMS；
    /// 非 icube 布局为空表，backup/restore 不消费）
    pub icube_items: &'static [super::icube::Item],
    /// 恢复快照后把 `runtimeWindow.lastTask.windowType` 补丁为 Agent（合并版 Trae
    /// 客户端启动窗口类型取该键，缺省回落 Agent；快照冻结旧窗口类型会让恢复后
    /// 打开 IDE 窗口。2026-10-14 实测，见 switcher/icube.rs apply_agent_window_fixup）
    pub force_agent_window: bool,
    /// 仅 CodeBuddy 系：共用映像名 "CodeBuddy" 的归属仲裁（None = 档案进程名
    /// 无歧义，无需仲裁）
    pub image_ark: Option<ImageArk>,
}

impl AppProfile {
    /// current_account.txt 路径（PS $Script:CurrentAccountFile）
    pub fn current_account_file(&self) -> PathBuf {
        self.profiles_dir.join("current_account.txt")
    }
}

/// Test-ExeMatchesApp 对译：路径文件名必须 ∈ exe_names 白名单
///（防 lnk/注册表/进程回退解析到另一个应用；大小写不敏感）
pub fn exe_matches(path: &std::path::Path, prof: &AppProfile) -> bool {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => prof.exe_names.iter().any(|e| e.eq_ignore_ascii_case(name)),
        None => false,
    }
}

/// CodeBuddy 系 roaming 登录真源目录多候选解析（issue #290）。
/// 官方品牌改名 WorkBuddy Code 后，%APPDATA% 目录暂未变（本机实测 1.122.1），
/// 但防官方后续迁移：单候选在盘取该目录，全部不在盘回落首个候选
/// （保持旧行为——全新装快照/恢复时目录尚不存在，与旧单值语义一致）。
/// 审查修复（L，2026-12-24）：多候选同时在盘（官方迁移后旧目录残留常见）按
/// state.vscdb mtime 取登录态较新者——原「按序取首个在盘」会永远命中含陈旧
/// 凭证的旧目录，快照/恢复读错真源。
fn cb_storage_dir(appdata: &str, candidates: &[&str]) -> PathBuf {
    let dirs = candidates
        .iter()
        .map(|c| PathBuf::from(format!("{appdata}\\{c}\\User\\globalStorage")))
        .collect::<Vec<_>>();
    let existing: Vec<PathBuf> = dirs.iter().filter(|d| d.is_dir()).cloned().collect();
    if existing.len() <= 1 {
        return existing.into_iter().next().unwrap_or_else(|| dirs[0].clone());
    }
    existing
        .into_iter()
        .max_by_key(|d| {
            std::fs::metadata(d.join("state.vscdb"))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        })
        .unwrap_or_else(|| dirs[0].clone())
}

/// 版本目录名排序键（issue #276 审查修复）：字符串排序会把 `0.6.11` 排在
/// `0.6.9` 之后（'1'<'9'），降序枚举反而先启动旧版——必须按数字段比较。
/// 每段取前导 ASCII 数字解析（`0.6.11-beta` → 11），解析失败回退 0；
/// 数字段标 1、非数字段标 0——非数字目录名此前与 0.x 版本同为 (0, seg) 首段
/// 比较，"abc" > "0" 反而排最前占掉降序 take(4) 名额（复审修复）
pub(crate) fn version_sort_key(dir_name: &str) -> Vec<(u64, u8, String)> {
    dir_name
        .trim_start_matches('v')
        .split('.')
        .map(|seg| {
            let digits: &str = seg.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
            let rank = u8::from(!digits.is_empty());
            (digits.parse::<u64>().unwrap_or(0), rank, seg.to_string())
        })
        .collect()
}

/// 档案表（PS switch 块逐项对译；参数顺序见各分支注释）
pub fn profile_for(app: TargetApp, app_data_dir: &std::path::Path) -> AppProfile {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let appdata = env("APPDATA");
    let local = env("LOCALAPPDATA");
    let home = env("USERPROFILE");
    let program_files = env("ProgramFiles");
    let data = app_data_dir;
    match app {
        TargetApp::Trae => AppProfile {
            app_name: "Trae",
            layout: Layout::Icube,
            data_dir: PathBuf::from(format!("{appdata}\\Trae CN")),
            profiles_dir: data.join("data").join("profiles_trae"),
            settings_path_key: "trae_cn_path",
            // 审查修复（2026-09-15）：3s 实测恒超时 → 每次切换都强杀，vscdb WAL 残留
            // 被客户端启动重放导致旧账号复活（与豆包 8s 同理：落盘/退出需要时间）
            graceful_wait_secs: 8,
            proc_names: &["Trae CN"],
            proc_patterns: &["Trae*", "TRAE*"],
            exe_names: &["Trae CN.exe"],
            lnk_patterns: &["*TRAE*", "*Trae*"],
            reg_patterns: &["*TRAE*", "*Trae*"],
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Programs\\Trae CN\\Trae CN.exe")),
                PathBuf::from(format!("{program_files}\\Trae CN\\Trae CN.exe")),
                PathBuf::from("D:\\Programs\\Trae CN\\Trae CN.exe"),
            ],
            cb_global_storage_dir: None,
            icube_items: super::icube::TRAE_ICUBE_ITEMS,
            force_agent_window: true,
            image_ark: None,
        },
        TargetApp::Doubao => AppProfile {
            app_name: "豆包",
            layout: Layout::Chromium,
            data_dir: PathBuf::from(format!("{local}\\Doubao\\User Data")),
            profiles_dir: data.join("data").join("profiles_doubao"),
            settings_path_key: "doubao_path",
            // chromium 壳退出前要落盘 leveldb/cookie，3 秒实测经常不够（强杀导致
            // 文件锁 → 备份静默缺文件 → 恢复后登录态丢失）
            graceful_wait_secs: 8,
            proc_names: &["Doubao"],
            proc_patterns: &["Doubao*"],
            exe_names: &["Doubao.exe"],
            lnk_patterns: &["*Doubao*", "*豆包*"],
            reg_patterns: &["*Doubao*", "*豆包*"],
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Doubao\\Application\\Doubao.exe")),
                PathBuf::from(format!("{program_files}\\Doubao\\Application\\Doubao.exe")),
            ],
            cb_global_storage_dir: None,
            icube_items: &[],
            force_agent_window: false,
            image_ark: None,
        },
        TargetApp::WorkBuddy => AppProfile {
            app_name: "WorkBuddy",
            layout: Layout::Authfile,
            data_dir: PathBuf::from(format!("{home}\\.workbuddy")),
            profiles_dir: data.join("data").join("profiles_workbuddy"),
            settings_path_key: "workbuddy_path",
            graceful_wait_secs: 5,
            // F2-3 双端解耦：auth 文件虽与 CodeBuddy 共用同一物理文件，但实测确认
            // CodeBuddy 从不回写共享 auth 文件（登录真源在自身 vscdb）——
            // 切/存 WorkBuddy 不关停 CodeBuddy，两端完全独立（ProcNames 仅本端）
            // issue #310（2026-12-25 实测 Buddy 5.13.2）：客户端改为「stub 启动器 +
            // versions\<版本>-app.exe」布局，主进程改名 WorkBuddy-app.exe（auth 目录
            // logout-origin.json 自称 workbuddy-daemon）——精确匹配旧名恒 miss，
            // stop_app 恒报「未运行」从不关客户端：恢复在运行中被覆盖（实测恢复目标
            // uid 后 4 分钟被存活实例回写为旧账号）、启动走单实例拉起旧会话，切换必
            // 30s 超时。新旧名并存（5.12.x 仍为 WorkBuddy.exe 直接运行）
            proc_names: &["WorkBuddy", "WorkBuddy-app"],
            // 审查修复（2026-10-17 双客户端并存实测）："WorkBuddy*" 通配会命中国际版
            // WorkBuddyAI.exe——第 5 级 exe 发现/进程列表会把国际进程误认作国内在跑；
            // 收窄为精确映像名 glob（与 proc_names 精确组语义对齐）。#310 新名
            // "WorkBuddy-app.exe" 为精确 glob，不会命中国际 "WorkBuddyAI-app.exe"
            proc_patterns: &["WorkBuddy.exe", "WorkBuddy-app.exe"],
            exe_names: &["WorkBuddy.exe", "WorkBuddy-app.exe"],
            lnk_patterns: &["*WorkBuddy*"],
            reg_patterns: &["*WorkBuddy*"],
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Programs\\WorkBuddy\\WorkBuddy.exe")),
                // issue #310（2026-12-25 实测 5.13.2）：新安装目录 WorkBuddyCN——
                // 根目录 WorkBuddy.exe 为 stub 启动器（真主进程 versions\<版本>\
                // WorkBuddy-app.exe），启动 stub 即可拉起客户端
                PathBuf::from(format!("{local}\\Programs\\WorkBuddyCN\\WorkBuddy.exe")),
            ],
            cb_global_storage_dir: None,
            icube_items: &[],
            force_agent_window: false,
            image_ark: None,
        },
        TargetApp::CodeBuddy => AppProfile {
            app_name: "CodeBuddy",
            layout: Layout::Authfile,
            data_dir: PathBuf::from(format!("{home}\\.codebuddy")),
            profiles_dir: data.join("data").join("profiles_codebuddy"),
            settings_path_key: "codebuddy_path",
            graceful_wait_secs: 5,
            // F2-1 进程解耦：CodeBuddy 登录真源在自身 state.vscdb（%APPDATA%\CodeBuddy CN），
            // 不消费共享 auth 文件——切/存 CodeBuddy 不关停在跑的 WorkBuddy
            // issue #290（2026-12-22 品牌改名实测）：官方把 CodeBuddy 改名 WorkBuddy Code，
            // 国内桌面快捷方式/注册表 DisplayName 已改「WorkBuddy Code CN」——发现级
            // （lnk/注册表）旧模式恒 miss；exe/进程/安装目录暂未变（本机实测 1.122.1），
            // 新名候选全部追加防官方后续把 exe/进程/目录一并改名（全新安装新目录形态
            // 时旧候选全 miss → 四级探测全灭，即 #290「无法切换」最合理成因）
            proc_names: &["CodeBuddy", "CodeBuddy CN", "WorkBuddy Code CN"],
            proc_patterns: &["CodeBuddy*", "WorkBuddy Code CN*"],
            exe_names: &["CodeBuddy.exe", "CodeBuddy CN.exe", "WorkBuddy Code CN.exe"],
            lnk_patterns: &["*CodeBuddy*", "*WorkBuddy Code CN*"],
            // 审查修复（2026-12-22）：reg 必须带 * 通配（locate.rs glob_match_ci
            // 无通配 = 逐字全等，对 "… (User)" DisplayName 形态恒 miss）
            reg_patterns: &["*CodeBuddy*", "*WorkBuddy Code CN*"],
            // 2026-10-16（双客户端并存实测）：CN exe 必须优先——国际版 exe 读
            // %APPDATA%\CodeBuddy，启动它看不到恢复到 %APPDATA%\CodeBuddy CN 的
            // 登录态；国际路径仅作老单安装布局的兜底（国际版切换走 CodeBuddyAI 档案）。
            // 审查修复（2026-12-22）：国内两候选（旧/新目录）必须整体先于国际两候选，
            // 否则 CN 迁移新目录后第 2 级会先命中在盘的国际旧 exe（错端启动）
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Programs\\CodeBuddy CN\\CodeBuddy CN.exe")),
                PathBuf::from(format!("{local}\\Programs\\WorkBuddy Code CN\\WorkBuddy Code CN.exe")),
                PathBuf::from(format!("{local}\\Programs\\CodeBuddy\\CodeBuddy.exe")),
                PathBuf::from(format!("{local}\\Programs\\WorkBuddy Code\\WorkBuddy Code.exe")),
            ],
            // F1-1 L3 层：CodeBuddy CN（VS Code fork）登录真源实测在自身 roaming 的
            // state.vscdb secret storage，不在共享 auth 文件——快照/恢复必须覆盖此处。
            // roaming 目录多候选按存在性解析（cb_storage_dir，#290 防官方迁移 %APPDATA%）
            cb_global_storage_dir: Some(cb_storage_dir(
                &appdata,
                &["CodeBuddy CN", "WorkBuddy Code CN"],
            )),
            icube_items: &[],
            force_agent_window: false,
            // 审查修复（M5）：proc_names 含 "CodeBuddy"——并存布局下该映像属
            // 国际版，必须跳过杀；国际 exe 不在盘（老单布局）才归国内
            image_ark: Some(ImageArk {
                marker: PathBuf::from(format!("{local}\\Programs\\CodeBuddy\\CodeBuddy.exe")),
                owner_is_self: false,
                ambiguous: &["CodeBuddy"],
            }),
        },
        TargetApp::Qoder => AppProfile {
            // 【跨平台审查 2026-10-03】macOS 适配预留：Qoder 档案是 macOS 分支的
            // 单点扩展位——AppProfile 为纯数据表，macOS 无需动切换管线，只需
            // profile_for 内按 cfg(target_os) 返回 mac 档案。预期映射：
            //   data_dir        = ~/Library/Application Support/QoderCN
            //                     （Electron userData 惯例，需真机实测）
            //   exe_candidates  = /Applications/Qoder CN IDE.app/Contents/MacOS/<可执行名>
            //   proc_names/exe_names = 去 .exe 后缀形态（"Qoder CN IDE"），
            //                     strip_exe_suffix（switcher/proc.rs）在 mac 上天然
            //                     剥不动无后缀名，双平台白名单可直接并存
            //   lnk_patterns/reg_patterns = Windows 专属发现级（.lnk/注册表），
            //                     macOS 分支对应「/Applications 下 .app 扫描 +
            //                     Spotlight (mdfind)」，AppProfile 字段语义可承载，
            //                     由 locate.rs 分平台消费
            app_name: "Qoder",
            layout: Layout::Icube,
            // F-80 M0 实测 2026-09-27：IDE 数据目录为 %APPDATA%\QoderCN（设计文档
            // §2.3 的 com.qodercn.app.stable 与本机不符，按实测修正）
            data_dir: PathBuf::from(format!("{appdata}\\QoderCN")),
            profiles_dir: data.join("data").join("profiles_qoder"),
            // F-80 R-2：与前端写入键对齐（QoderSettings 写 qoder_ide_path = IDE exe 路径，
            // commands/qoder/common.rs::ide_exe_candidates 同源消费）；原 "qoder_path" 为死键，
            // locate 按它读 settings 永得 None，用户显式指定的路径在切换链路中失效
            settings_path_key: "qoder_ide_path",
            // 同 Trae 系：VSCode fork 强杀后 vscdb WAL 残留被启动回放，8s 优雅落盘
            graceful_wait_secs: 8,
            // 2026-10-02 收窄：IDE 全部进程均名为 "Qoder CN IDE"（安装目录仅此一个
            // exe，实测）；旧「壳进程 Qoder CN.exe」已被 Qoder Work 独立客户端接管
            //（%LOCALAPPDATA%\Programs\Qoder CN\Qoder CN.exe），保留会让
            // exe_names/lnk/注册表/运行进程发现三级串台启动 Work exe → 白名单只留
            // IDE 本体。切 IDE 不再连带关 Work（进程名已无交集）
            proc_names: &["Qoder CN IDE"],
            proc_patterns: &["Qoder CN IDE*"],
            exe_names: &["Qoder CN IDE.exe"],
            lnk_patterns: &["*Qoder*"],
            reg_patterns: &["*Qoder*"],
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Programs\\Qoder CN IDE\\Qoder CN IDE.exe")),
                PathBuf::from(format!("{program_files}\\Qoder CN IDE\\Qoder CN IDE.exe")),
            ],
            cb_global_storage_dir: None,
            icube_items: super::icube::QODER_IDE_ITEMS,
            force_agent_window: false,
            image_ark: None,
        },
        // 2026-10-16：BuddyAI 国际版 WorkBuddy AI（authfile 布局变体）：
        // 数据目录 ~/.workbuddy-ai（与国内 .workbuddy 不同根）；auth 文件同目录
        // 异名 workbuddy-desktop-ai.info（Session::new 按 target 注入）；进程名
        // 精确匹配 "WorkBuddyAI"/"WorkBuddy AI"，不会误杀国内 WorkBuddy 进程
        // 2026-10-16（用户实测修复）：国际版 CodeBuddy AI 独立档案——此前
        // CodeBuddyAI 归一国内 CodeBuddy 档案，切换走了国内 CN 客户端（进程
        // "CodeBuddy CN" + %APPDATA%\CodeBuddy CN vscdb）。本机实测两客户端并存：
        // 国际 = Programs\CodeBuddy\CodeBuddy.exe（进程 "CodeBuddy"）+
        // %APPDATA%\CodeBuddy；国内 = Programs\CodeBuddy CN\CodeBuddy CN.exe +
        // %APPDATA%\CodeBuddy CN；~/.codebuddy 双端共享。槽目录独立
        //（profiles_codebuddy_ai），进程/快照/启动全部只认国际客户端
        TargetApp::CodeBuddyAI => AppProfile {
            app_name: "CodeBuddy AI",
            layout: Layout::Authfile,
            data_dir: PathBuf::from(format!("{home}\\.codebuddy")),
            profiles_dir: data.join("data").join("profiles_codebuddy_ai"),
            settings_path_key: "codebuddy_ai_path",
            graceful_wait_secs: 5,
            // 精确匹配国际客户端进程（"CodeBuddy"）；不得命中国内 "CodeBuddy CN"
            proc_names: &["CodeBuddy", "WorkBuddy Code"],
            // 审查修复（W5）：proc_patterns 是 exe 发现第 5 级（running_exe_of）
            // 的通配组，sysinfo 映像名带 .exe——原 "CodeBuddy AI*" 匹配不到国际
            // 客户端映像 "CodeBuddy.exe"，第 5 级发现恒失效。补精确 glob 项；
            // 老单布局下它可能命中国内同名映像，由 image_ark 在消费点仲裁。
            // #290 新名 "WorkBuddy Code*" 精确锚国际（CN 端是 "WorkBuddy Code CN"，
            // 前缀含空格不会被 "WorkBuddy Code*" 命中）
            proc_patterns: &["CodeBuddy.exe", "CodeBuddy AI*", "WorkBuddy Code.exe"],
            exe_names: &["CodeBuddy.exe", "WorkBuddy Code.exe"],
            // #290：lnk 新名 "WorkBuddy Code.lnk" 不能用裸 "*WorkBuddy*"（误命中
            // 国内 WorkBuddy 桌面 5.12.3 快捷方式）；"*WorkBuddy Code*" 会同时命中
            // 国内 "WorkBuddy Code CN.lnk"，但目标 exe "CodeBuddy CN.exe" 不在
            // exe_names 白名单内被 exe_matches 过滤，故宽模式安全（reg 同理：
            // 宽 glob 命中国际卸载项 DisplayName，CN 卸载项的 DisplayIcon
            // "CodeBuddy CN.exe" 被白名单滤掉）。
            // 审查修复（2026-12-22）：reg_patterns 必须带 * 通配——locate.rs 注册表级
            // glob_match_ci 无通配 = 逐字全等，"WorkBuddy Code"/"CodeBuddy" 对
            // DisplayName "… (User)" 形态恒 miss（既有 "CodeBuddy" 老项同病一并修）；
            // 宽 glob "*CodeBuddy*" 命中 CN 旧卸载项也被白名单滤掉，安全
            lnk_patterns: &["CodeBuddy.lnk", "*CodeBuddy AI*", "*WorkBuddy Code*"],
            reg_patterns: &["*CodeBuddy*", "*WorkBuddy Code*"],
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Programs\\CodeBuddy\\CodeBuddy.exe")),
                PathBuf::from(format!("{local}\\Programs\\WorkBuddy Code\\WorkBuddy Code.exe")),
            ],
            // 国际客户端登录真源 = %APPDATA%\CodeBuddy\User\globalStorage 的 vscdb
            //（2026-10-16 本机实测存在），与国内 CodeBuddy CN 的 roaming 隔离。
            // #290 防官方迁移：新名 roaming 候选次之
            cb_global_storage_dir: Some(cb_storage_dir(
                &appdata,
                &["CodeBuddy", "WorkBuddy Code"],
            )),
            icube_items: &[],
            force_agent_window: false,
            // 审查修复（M5）：映像名 "CodeBuddy" 在老单布局下归国内，国际 exe
            // 不在盘时必须跳过杀（防误杀国内老单实例）
            image_ark: Some(ImageArk {
                marker: PathBuf::from(format!("{local}\\Programs\\CodeBuddy\\CodeBuddy.exe")),
                owner_is_self: true,
                ambiguous: &["CodeBuddy"],
            }),
        },
        TargetApp::WorkBuddyAI => AppProfile {
            app_name: "WorkBuddy AI",
            layout: Layout::Authfile,
            data_dir: PathBuf::from(format!("{home}\\.workbuddy-ai")),
            profiles_dir: data.join("data").join("profiles_workbuddy_ai"),
            settings_path_key: "workbuddy_ai_path",
            graceful_wait_secs: 5,
            // issue #310 同源（2026-12-25 实测）：AI 端 5.12.5 起主进程同样改名
            // WorkBuddyAI-app.exe（versions\<版本>\ 布局）——精确组补新名；
            // proc_patterns "WorkBuddyAI*" 通配本就覆盖 -app 形态
            proc_names: &["WorkBuddyAI", "WorkBuddy AI", "WorkBuddyAI-app"],
            proc_patterns: &["WorkBuddyAI*", "WorkBuddy AI*"],
            // 审查修复（2026-10-17 并存实测）：白名单剔除国内专属 "WorkBuddy.exe"——
            // 留着会让 lnk/注册表级把国内 exe 误认成国际客户端（串台）。
            // #310：新主进程名 WorkBuddyAI-app.exe 追加（AI 专属，不含国内形态）
            exe_names: &["WorkBuddyAI.exe", "WorkBuddy AI.exe", "WorkBuddyAI-app.exe"],
            lnk_patterns: &["*WorkBuddyAI*", "*WorkBuddy AI*"],
            reg_patterns: &["WorkBuddyAI", "WorkBuddy AI"],
            // 2026-10-17 并存实测：国际版安装器未落 WorkBuddyAI\ 独立目录，而是与国内
            // 共用 Programs\WorkBuddy\（以独立 exe 名 WorkBuddyAI.exe 区分；原第三项
            // "独立目录下 WorkBuddy.exe" 形态无实据且与国内 exe 撞名，删除）。
            // 独立目录候选在前（标准布局优先），共享目录并存路径兜底（参照 CodeBuddy
            // 档案双路径先例）——BuddyAI 环境配置「未检测到」即共享路径缺失所致
            exe_candidates: vec![
                PathBuf::from(format!("{local}\\Programs\\WorkBuddyAI\\WorkBuddyAI.exe")),
                PathBuf::from(format!("{local}\\Programs\\WorkBuddyAI\\WorkBuddy AI.exe")),
                PathBuf::from(format!("{local}\\Programs\\WorkBuddy\\WorkBuddyAI.exe")),
            ],
            cb_global_storage_dir: None,
            icube_items: &[],
            force_agent_window: false,
            image_ark: None,
        },
        TargetApp::QoderWork => AppProfile {
            // 【跨平台审查 2026-10-03】macOS 适配预留：ElectronRoot 布局快照管线
            // （switcher/electron_root.rs）纯文件拷贝，跨平台零改动；macOS 差异仅
            //   data_dir        = ~/Library/Application Support/com.qodercn.app.stable
            //                     （Electron userData 惯例，与 Windows 同名不同根，需实测）
            //   exe_candidates  = /Applications/Qoder CN.app/Contents/MacOS/<可执行名>
            //   proc_names      = "Qoder CN"（macOS 映像名无 .exe 后缀）
            // 注意：macOS 上 QoderWork 与 Qoder IDE 进程名同样可能含 "Qoder" 前缀，
            // 精确匹配防串台的收窄语义（见下方 proc_names 注释）必须保持
            app_name: "Qoder Work",
            // 2026-10-02 实测：独立 Electron 客户端（0.4.3，.qoder-versions 滚动更新），
            // 数据目录 %APPDATA%\com.qodercn.app.stable（默认会话挂 userData 根：
            // Network/Cookies、Local Storage、Session Storage、Local State、Preferences）
            layout: Layout::ElectronRoot,
            data_dir: PathBuf::from(format!("{appdata}\\com.qodercn.app.stable")),
            profiles_dir: data.join("data").join("profiles_qoder_work"),
            // issue #276：必须与 models::Settings 的 serde 字段名一致（qoderwork_path）。
            // 原 "qoder_work_path" 在 app_settings JSON 中恒不存在 → 用户手动指定的
            // QoderWork exe 路径在切换器六级发现第 1 级被静默丢弃，掉进候选路径
            // 命中根目录旧基座
            settings_path_key: "qoderwork_path",
            // Electron 退出前要落盘 leveldb/cookie（同豆包 chromium 布局 8s 理由）
            graceful_wait_secs: 8,
            // 进程名 "Qoder CN" 与 IDE 壳同名（Work 接管了该进程名）：精确匹配
            // 只停 Work 本体，不 wildcard（"Qoder CN*" 会误杀 Qoder CN IDE）
            proc_names: &["Qoder CN"],
            proc_patterns: &["Qoder CN"],
            exe_names: &["Qoder CN.exe"],
            lnk_patterns: &["*Qoder*"],
            reg_patterns: &["*Qoder*"],
            // issue #276（2026-12-24）：0.6.x 起增量更新只写 `Programs\Qoder CN\
            // .qoder-versions\<ver>\`（Launcher state.ini 指定 appExecutable），
            // 根目录 Qoder CN.exe 恒为首装基座旧版——版本化目录按版本降序枚举
            // 优先，根目录 exe 降为兜底；否则切换/保存快照重启旧基座，客户端
            // 检测到数据由更高版本创建反复弹「部分功能可能不兼容」
            exe_candidates: {
                let mut cands: Vec<PathBuf> = Vec::new();
                if let Ok(entries) =
                    std::fs::read_dir(format!("{local}\\Programs\\Qoder CN\\.qoder-versions"))
                {
                    // 审查修复：字符串排序会把 0.6.11 排在 0.6.9 之后（'1'<'9'），
                    // 必须按数字段比较（version_sort_key）后降序取最新 4 个
                    let mut vers: Vec<(Vec<(u64, u8, String)>, PathBuf)> = entries
                        .into_iter()
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .map(|p| {
                            let name = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or_default()
                                .to_string();
                            (version_sort_key(&name), p)
                        })
                        .collect();
                    vers.sort_by(|a, b| b.0.cmp(&a.0));
                    for (_, v) in vers.into_iter().take(4) {
                        cands.push(v.join("Qoder CN.exe"));
                    }
                }
                cands.push(PathBuf::from(format!(
                    "{local}\\Programs\\Qoder CN\\Qoder CN.exe"
                )));
                cands.push(PathBuf::from(format!(
                    "{program_files}\\Qoder CN\\Qoder CN.exe"
                )));
                cands
            },
            cb_global_storage_dir: None,
            icube_items: &[],
            force_agent_window: false,
            image_ark: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data() -> PathBuf {
        std::env::temp_dir().join(format!("sw-profile-test-{}", std::process::id()))
    }

    #[test]
    fn 六应用档案字段与ps常量表一致() {
        let data = temp_data();
        let db = profile_for(TargetApp::Doubao, &data);
        assert_eq!(db.layout, Layout::Chromium);
        assert_eq!(db.graceful_wait_secs, 8);
        assert_eq!(db.profiles_dir, data.join("data").join("profiles_doubao"));
        assert!(db.icube_items.is_empty());

        let wb = profile_for(TargetApp::WorkBuddy, &data);
        assert_eq!(wb.layout, Layout::Authfile);
        assert_eq!(wb.graceful_wait_secs, 5);
        // issue #310（2026-12-25 实测 5.13.2）：主进程改名 WorkBuddy-app.exe，
        // 新旧名并存；CN 名单不含国际形态（"WorkBuddyAI-app" 精确比较不命中）
        assert_eq!(wb.proc_names, &["WorkBuddy", "WorkBuddy-app"]);
        // 2026-10-17 双客户端并存实测：国内通配 "WorkBuddy*" 会误杀国际
        // WorkBuddyAI.exe，proc_patterns 收窄为精确映像名（#310 新名为精确 glob）
        assert_eq!(wb.proc_patterns, &["WorkBuddy.exe", "WorkBuddy-app.exe"]);
        assert_eq!(wb.exe_names, &["WorkBuddy.exe", "WorkBuddy-app.exe"]);

        // 2026-10-17 并存实测：国际 exe 与国内同装于 Programs\WorkBuddy\
        // （独立 exe 名区分，未落 WorkBuddyAI\ 独立目录），候选表以独立
        // 目录为标准布局、共享目录路径兜底
        let wbai = profile_for(TargetApp::WorkBuddyAI, &data);
        // issue #310：5.12.5 起主进程改名 WorkBuddyAI-app.exe，精确组补新名
        assert_eq!(
            wbai.proc_names,
            &["WorkBuddyAI", "WorkBuddy AI", "WorkBuddyAI-app"]
        );
        assert_eq!(
            wbai.exe_names,
            &["WorkBuddyAI.exe", "WorkBuddy AI.exe", "WorkBuddyAI-app.exe"]
        );
        assert_eq!(wbai.exe_candidates.len(), 3);
        assert!(wbai.exe_candidates.contains(&PathBuf::from(format!(
            "{}\\Programs\\WorkBuddy\\WorkBuddyAI.exe",
            std::env::var("LOCALAPPDATA").unwrap_or_default()
        ))));

        let cb = profile_for(TargetApp::CodeBuddy, &data);
        // issue #290（2026-12-22 品牌改名）：新名指纹与旧名并存，防串台约束 =
        // CN 档案只锚 "WorkBuddy Code CN" 精确片段（裸 "WorkBuddy" 会误命中
        // WorkBuddy 桌面 5.12.3；裸 "WorkBuddy Code" 会命中国际版）
        assert_eq!(
            cb.proc_names,
            &["CodeBuddy", "CodeBuddy CN", "WorkBuddy Code CN"]
        );
        assert_eq!(
            cb.exe_names,
            &["CodeBuddy.exe", "CodeBuddy CN.exe", "WorkBuddy Code CN.exe"]
        );
        assert_eq!(cb.exe_candidates.len(), 4);
        assert!(cb
            .lnk_patterns
            .contains(&"*WorkBuddy Code CN*"));
        assert!(cb
            .reg_patterns
            .contains(&"*WorkBuddy Code CN*"));
        assert!(cb.cb_global_storage_dir.is_some());
        // M5/W5（2026-10-16 双客户端并存实测）：CodeBuddy 系共用映像名 "CodeBuddy"
        // 的归属仲裁——国内档案 owner_is_self=false（国际在盘时跳过）、国际档案
        // owner_is_self=true（国际不在盘时跳过）；其余档案无仲裁
        assert!(cb.image_ark.is_some());
        assert!(!cb.image_ark.as_ref().unwrap().owner_is_self);
        let cbai = profile_for(TargetApp::CodeBuddyAI, &data);
        assert_eq!(
            cbai.proc_patterns,
            &["CodeBuddy.exe", "CodeBuddy AI*", "WorkBuddy Code.exe"]
        );
        assert_eq!(cbai.exe_candidates.len(), 2);
        assert_eq!(cbai.exe_names, &["CodeBuddy.exe", "WorkBuddy Code.exe"]);
        assert!(cbai.image_ark.is_some());
        assert!(cbai.image_ark.as_ref().unwrap().owner_is_self);
        assert!(db.image_ark.is_none());

        let trae = profile_for(TargetApp::Trae, &data);
        assert_eq!(trae.settings_path_key, "trae_cn_path");
        assert_eq!(trae.profiles_dir, data.join("data").join("profiles_trae"));
        assert_eq!(trae.exe_candidates.len(), 3);
        assert_eq!(trae.icube_items.len(), 15);
        // 合并版实测（2026-10-14）：仅 Trae 开启恢复后 Agent 窗口修正
        assert!(trae.force_agent_window);
        assert!(!db.force_agent_window);

        // F-80 M3：Qoder IDE 档案（icube 布局，复用 Trae 切号管线；M0 实测数据目录 QoderCN）
        let qd = profile_for(TargetApp::Qoder, &data);
        assert_eq!(qd.app_name, "Qoder");
        assert_eq!(qd.layout, Layout::Icube);
        assert_eq!(
            qd.data_dir,
            PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("QoderCN")
        );
        assert_eq!(qd.profiles_dir, data.join("data").join("profiles_qoder"));
        assert_eq!(qd.settings_path_key, "qoder_ide_path");
        assert_eq!(qd.graceful_wait_secs, 8);
        // 2026-10-02 收窄：Qoder CN.exe 已归 Qoder Work，IDE 白名单只留本名
        assert_eq!(qd.proc_names, &["Qoder CN IDE"]);
        assert_eq!(qd.exe_names, &["Qoder CN IDE.exe"]);
        assert_eq!(qd.exe_candidates.len(), 2);
        assert!(qd.cb_global_storage_dir.is_none());
        assert_eq!(qd.icube_items.len(), 15);

        // 2026-10-02：Qoder Work 独立客户端（electron-root 布局，数据目录 com.qodercn.app.stable）
        let qw = profile_for(TargetApp::QoderWork, &data);
        assert_eq!(qw.app_name, "Qoder Work");
        assert_eq!(qw.layout, Layout::ElectronRoot);
        assert_eq!(
            qw.data_dir,
            PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("com.qodercn.app.stable")
        );
        assert_eq!(qw.profiles_dir, data.join("data").join("profiles_qoder_work"));
        assert_eq!(qw.settings_path_key, "qoderwork_path");
        assert_eq!(qw.graceful_wait_secs, 8);
        assert_eq!(qw.proc_names, &["Qoder CN"]);
        // issue #276：exe_candidates 含版本化目录枚举（机器相关），根目录基座与
        // Program Files 两个兜底恒在
        assert!(qw.exe_candidates.len() >= 2);
        assert!(qw
            .exe_candidates
            .iter()
            .any(|p| p.file_name() == Some(std::ffi::OsStr::new("Qoder CN.exe"))));
        assert!(qw.cb_global_storage_dir.is_none());
        assert!(qw.icube_items.is_empty());
    }

    #[test]
    fn current_account_file_位于profiles根() {
        let data = temp_data();
        let trae = profile_for(TargetApp::Trae, &data);
        assert_eq!(
            trae.current_account_file(),
            data.join("data").join("profiles_trae").join("current_account.txt")
        );
    }

    #[test]
    fn exe_matches_大小写不敏感与白名单外拒绝() {
        let data = temp_data();
        let trae = profile_for(TargetApp::Trae, &data);
        assert!(exe_matches(std::path::Path::new("C:\\x\\Trae CN.exe"), &trae));
        assert!(exe_matches(std::path::Path::new("D:\\a\\trae cn.EXE"), &trae));
        // 白名单外的 exe 拒绝（TRAE SOLO CN 随 Trae Work 退役，恒不在白名单）
        assert!(!exe_matches(std::path::Path::new("C:\\x\\TRAE SOLO CN.EXE"), &trae));
        assert!(!exe_matches(std::path::Path::new("C:\\x\\Doubao.exe"), &trae));
    }

    #[test]
    fn version_sort_key_数字段比较修复字符串错序() {
        // issue #276 审查修复：字符串排序 "0.6.11" < "0.6.9"（'1'<'9'），
        // 恰为用户机器的实际版本对——降序枚举会优先启动旧版。数字段比较后
        // 0.6.11 必须严格大于 0.6.9
        let k9 = version_sort_key("0.6.9");
        let k11 = version_sort_key("0.6.11");
        assert!(k11 > k9, "0.6.11 必须大于 0.6.9（数字段比较）");
        assert!(version_sort_key("0.10.0") > version_sort_key("0.9.5"));
        // 前导 v 与段后缀（如 beta）解析不 panic：数字段取前导数字
        assert_eq!(version_sort_key("v0.6.11"), k11);
        assert_eq!(
            version_sort_key("0.6.11-beta"),
            vec![
                (0, 1, "0".to_string()),
                (6, 1, "6".to_string()),
                (11, 1, "11-beta".to_string())
            ]
        );
        // 非数字段回退 0，不排在数字段之前
        assert!(version_sort_key("0.6") < version_sort_key("0.6.1"));
        // 复审修复：非数字目录名（rank=0）恒小于数字目录（rank=1），
        // 不再与 0.x 版本同首段比较反超占位（此前 "abc" > "0"）
        assert!(version_sort_key("abc") < version_sort_key("0.6.9"));
    }
}
