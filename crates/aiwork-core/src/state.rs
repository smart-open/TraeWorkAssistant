use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::models::Settings;

/// 应用数据目录名（品牌 ai-work-assistant）
pub const DATA_DIR_NAME: &str = "AIWorkAssistant";
/// 默认数据根目录（v1.0.0 起默认目录切换，AIWORK_DATA_DIR 可覆盖）：
/// Windows 下 `/data` 按进程**当前盘符**解析（如从 D:\code\AIWorkAssistant 启动则为 D:\data）；
/// Linux/macOS 为根级 /data；Docker 部署不受影响（compose 已显式注入 AIWORK_DATA_DIR=/app/data）
pub const DEFAULT_DATA_ROOT: &str = "/data";
/// 旧版数据目录名（品牌迁移前为 Trae Work Assistant），启动时自动迁移到新版目录
pub const LEGACY_DATA_DIR_NAME: &str = "TraeWorkAssistant";
/// 旧版 bundle identifier（品牌迁移前），其 WebView2 数据目录同样需要迁移
pub const LEGACY_IDENTIFIER: &str = "com.traework.assistant";
/// 新版 bundle identifier
pub const IDENTIFIER: &str = "com.aiwork.assistant";

/// 品牌迁移：老版本遗留目录**复制**到新目录（旧目录原地保留，老应用可继续使用，两版可并存）。
/// 覆盖两处：
/// 1. 数据目录 %APPDATA%\TraeWorkAssistant → %APPDATA%\AIWorkAssistant
/// 2. WebView2 用户数据目录 %LOCALAPPDATA%\com.traework.assistant → com.aiwork.assistant
///    （保存 localStorage 等界面偏好）
///
/// 策略：
/// - 目标目录已存在且有数据 → 视为「已迁移过」，跳过，绝不再次覆盖老应用数据；
/// - 否则递归复制旧目录 → 新目录（**复制而非移动**，旧目录保持完整）；
/// - 任一步失败静默跳过（下次启动重试），绝不影响本次启动。
/// 返回迁移结果说明（无迁移时为 None），供启动日志记录。
///
/// 审查标注（Web/Docker 分支）：本函数与 `LEGACY_*` 常量属桌面版品牌迁移遗留——
/// 桌面 main 由 `main.rs` 启动时调用，本分支数据目录恒由 `AIWORK_DATA_DIR`/默认
/// `/data` 决定，无 %APPDATA%/%LOCALAPPDATA% 迁移场景，故全仓无调用点。保留仅为
/// 与蓝本同位一致（将来若支持 Windows 非容器部署可直接接线），运行时零影响。
pub fn migrate_legacy_dirs() -> Option<String> {
    let mut notes: Vec<String> = Vec::new();

    // 1) 数据目录迁移（复制语义）
    if let Ok(appdata) = std::env::var("APPDATA") {
        let legacy = PathBuf::from(&appdata).join(LEGACY_DATA_DIR_NAME);
        let new_dir = PathBuf::from(&appdata).join(DATA_DIR_NAME);
        if legacy.is_dir() {
            if new_dir.is_dir() && dir_is_empty(&new_dir) == Some(false) {
                // 已迁移过：跳过（老应用数据原地保留，两版并存）
            } else {
                // 数据目录不排除任何子目录（完整迁移）；排除清单仅用于 WebView2 缓存
                match copy_dir_recursive(&legacy, &new_dir, &[]) {
                    Ok(n) => notes.push(format!(
                        "品牌迁移：数据目录已由 {} 复制迁移至 {}（{n} 个文件；旧目录原地保留，老应用可继续使用）",
                        legacy.display(),
                        new_dir.display()
                    )),
                    Err(e) => {
                        // 清理复制一半的半成品：避免下次启动误判「已迁移」而丢失部分文件
                        let _ = std::fs::remove_dir_all(&new_dir);
                        notes.push(format!(
                            "品牌迁移：数据目录复制迁移失败（{e}），已回滚半成品，下次启动重试；旧目录保留于 {}",
                            legacy.display()
                        ))
                    }
                }
            }
        }
    }

    // 2) WebView2 用户数据目录迁移（identifier 变更所致；复制语义，失败不影响启动）
    //    排除缓存类子目录（Cache/GPUCache 等）：体积可达 GB 级且常被运行中的老应用锁定，
    //    跳过后由新版本首次运行时自动重建，界面偏好等关键文件仍完整迁移
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let legacy = PathBuf::from(&local).join(LEGACY_IDENTIFIER);
        let new_dir = PathBuf::from(&local).join(IDENTIFIER);
        if legacy.is_dir() && dir_is_empty(&new_dir) != Some(false) {
            match copy_dir_recursive(&legacy, &new_dir, &WEBVIEW_CACHE_DIRS) {
                Ok(_) => notes.push("品牌迁移：WebView2 界面偏好目录已复制迁移（旧目录保留）".to_string()),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&new_dir);
                    notes.push(format!(
                        "品牌迁移：WebView2 目录复制失败（{e}），已回滚半成品，界面偏好将重置（旧目录保留）"
                    ))
                }
            }
        }
    }

    if notes.is_empty() { None } else { Some(notes.join("；")) }
}

/// 递归复制目录（复制而非移动：源目录保持完整，老应用可继续使用）。
/// 目标目录不存在则创建；同名文件直接覆盖（仅在首次迁移时发生）；
/// 遇到 exclude_dirs 中的目录名则整目录跳过（用于排除 WebView2 缓存）。
/// 返回复制的文件数。
pub(crate) fn copy_dir_recursive(src: &PathBuf, dst: &PathBuf, exclude_dirs: &[&str]) -> Result<usize, String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("创建目录 {} 失败: {e}", dst.display()))?;
    let mut copied = 0usize;
    let entries = std::fs::read_dir(src).map_err(|e| format!("读取 {} 失败: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("遍历 {} 失败: {e}", src.display()))?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let ft = entry
            .file_type()
            .map_err(|e| format!("读取 {} 类型失败: {e}", sp.display()))?;
        if ft.is_dir() {
            // 排除缓存类目录：体积大、常被锁定、可由应用自动重建
            if exclude_dirs.contains(&entry.file_name().to_string_lossy().as_ref()) {
                continue;
            }
            copied += copy_dir_recursive(&sp, &dp, exclude_dirs)?;
        } else if ft.is_file() {
            std::fs::copy(&sp, &dp)
                .map_err(|e| format!("复制 {} 失败: {e}", sp.display()))?;
            copied += 1;
        }
        // 符号链接等特殊类型跳过（Windows 数据目录中基本不存在）
    }
    Ok(copied)
}

/// WebView2 用户数据目录中可跳过的缓存类子目录（迁移时排除，运行时自动重建）
const WEBVIEW_CACHE_DIRS: [&str; 8] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "ShaderCache",
    "Crashpad",
];

/// 目录是否为空：None 表示读取失败
fn dir_is_empty(dir: &PathBuf) -> Option<bool> {
    std::fs::read_dir(dir)
        .ok()
        .map(|mut entries| entries.next().is_none())
}

/// 旧默认数据根（品牌期：Windows %APPDATA% / macOS ~/Library/Application Support /
/// Linux $XDG_DATA_HOME 或 ~/.local/share）。v1.0.0 默认目录切换后仅作为一次性迁移源。
fn platform_data_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var("HOME")
            .map(|h| PathBuf::from(h).join("Library").join("Application Support"))
            .unwrap_or_else(|_| PathBuf::from("."))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg);
            }
        }
        std::env::var("HOME")
            .map(|h| PathBuf::from(h).join(".local").join("share"))
            .unwrap_or_else(|_| PathBuf::from("."))
    }
}

/// 桌面时代退役的遗留数据子目录（切换器 profiles 快照等，Web 版不再使用且体积可达 GB 级）——
/// 默认目录迁移时整目录排除，不搬进新目录（旧目录中原样保留）
const RETIRED_DESKTOP_DIRS: [&str; 4] = ["profiles", "profiles_trae", "profiles_codebuddy", "profiles_workbuddy"];

/// 默认数据目录切换（旧平台目录 → /data/AIWorkAssistant）的一次性迁移：
/// 旧目录有数据且目标为空/不存在时递归**复制**（旧目录原地保留，与品牌迁移同语义），
/// 排除桌面退役遗留子目录（RETIRED_DESKTOP_DIRS）；失败回滚半成品下次启动重试；
/// 显式设置 AIWORK_DATA_DIR 时完全不触发。
fn migrate_platform_data_to_default(target: &PathBuf) -> Option<String> {
    let legacy = platform_data_root().join(DATA_DIR_NAME);
    if !legacy.is_dir() || dir_is_empty(&legacy) != Some(false) {
        return None; // 无旧数据可迁
    }
    if target.is_dir() && dir_is_empty(target) == Some(false) {
        return None; // 已迁移过（或目标已有数据）
    }
    match copy_dir_recursive(&legacy, target, &RETIRED_DESKTOP_DIRS) {
        Ok(n) => Some(format!(
            "数据目录已切换至默认 {}：旧目录 {} 数据已复制迁移（{n} 个文件，旧目录原地保留）",
            target.display(),
            legacy.display()
        )),
        Err(e) => {
            // 清理复制一半的半成品：避免下次启动误判「已迁移」而丢文件
            let _ = std::fs::remove_dir_all(target);
            Some(format!(
                "数据目录切换迁移失败（{e}），已回滚半成品，下次启动重试；旧数据保留于 {}",
                legacy.display()
            ))
        }
    }
}

/// 应用全局状态。base_dir 指向 /data/AIWorkAssistant（AIWORK_DATA_DIR 可覆盖；
/// Windows 下 /data 按进程当前盘符解析）；子目录: conf/ (配置), data/ (数据), logs/ (日志)
/// Clone 支持把状态克隆进后台工作线程（签到/任务等直调场景）。
#[derive(Clone)]
pub struct AppState {
    pub data_dir: PathBuf,
    /// JWT 刷新锁：防止多个并发请求同时 ExchangeToken（Arc 共享跨线程）
    pub jwt_refresh_lock: Arc<Mutex<()>>,
    /// Qoder 账号池整池读写锁：防并发整池覆盖丢写（直操原始 JSON 路径共用）
    pub qoder_pool_lock: Arc<Mutex<()>>,
    /// CodeArts（华为云码道）账号池读-改-写互斥：AK/SK 入池/改名/移除/
    /// 签到回写等路径并发时整池覆盖会丢更新，统一持锁执行
    pub codearts_pool_lock: Arc<Mutex<()>>,
    /// WorkBuddy 账号池读-改-写互斥：全部「load_pool→内存改→save_pool」写点
    /// （命令线程/后台刷新线程/调度器三方并发）持锁执行，防旧副本整文档覆盖
    /// 丢账号（lost-update）；长窗口网络调用（回填/续期）在锁外完成后短临界区写回
    pub wb_pool_lock: Arc<Mutex<()>>,
    /// Buddy 国际版（buddy-ai）账号池读-改-写互斥：与 wb_pool_lock 同语义、
    /// 独立实例（失败域与锁域均不与国内池交织；移植 main f5f2cd3..61cc245）
    pub buddy_ai_pool_lock: Arc<Mutex<()>>,
    /// 组织定义（groups / tags 行文档表）读-改-写互斥：shared_groups 的
    /// create/update/delete、tags 的 create/update/delete、qoder 导入的 defs
    /// 合并、account_tags_set 的校验+写入全部持锁执行，杜绝并发「load→save」
    /// 互相覆盖（丢新分组/丢新标签/复活已删项）与「校验后删除」幽灵 TOCTOU。
    /// 锁序固定「池锁 → defs锁」：需要双锁的路径（qoder 导入、账号 move 复检）
    /// 先持池锁再持本锁（单向嵌套）；本锁为叶子锁，之下不再嵌套其他锁
    pub group_defs_lock: Arc<Mutex<()>>,
    /// 事件广播通道（Web 版事件出口）：scheduler 等后台模块 emit 看板刷新等
    /// 软通知，aiwork-server 的 admin events（WS/SSE）订阅转发给前端。
    /// None（启动早期/未注入）时 emit 静默丢弃——事件不参与业务正确性
    pub events: Arc<Mutex<Option<tokio::sync::broadcast::Sender<(String, serde_json::Value)>>>>,
}

/// 配置文件名列表（路由到 conf/ 目录）
const CONF_FILES: &[&str] = &["app_settings.json"];

impl AppState {
    pub fn new() -> Result<Self, String> {
        // 数据目录（T3 可配置）：AIWORK_DATA_DIR 环境变量优先（server/Docker 部署）；
        // 未设置时默认 /data/AIWorkAssistant（v1.0.0 起），首启自动从旧平台目录一次性复制迁移
        let data_dir = match std::env::var("AIWORK_DATA_DIR") {
            Ok(v) if !v.trim().is_empty() => PathBuf::from(v.trim()),
            _ => {
                let dir = PathBuf::from(DEFAULT_DATA_ROOT).join(DATA_DIR_NAME);
                if let Some(note) = migrate_platform_data_to_default(&dir) {
                    eprintln!("aiwork-server: {note}");
                }
                dir
            }
        };
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            format!(
                "创建数据目录失败: {e}（目录 {} 不可写时可设置 AIWORK_DATA_DIR 指定其他位置）",
                data_dir.display()
            )
        })?;

        // 修复 3（issue #153）：canonicalize 解析 Junction/目录联接（或 unix symlink）
        // 到真实路径。数据目录若存在联接链（如用户手工迁移目录），路径不解析会让
        // vault 等组件踩 os error 448（ERROR_UNTRUSTED_MOUNT_POINT）；解析失败
        // （理论上仅在极端 IO 环境发生）退回未解析路径，不阻塞启动
        let data_dir = data_dir.canonicalize().unwrap_or(data_dir);

        // 创建子目录结构
        let conf_dir = data_dir.join("conf");
        let data_subdir = data_dir.join("data");
        let logs_dir = data_dir.join("logs");
        let _ = std::fs::create_dir_all(&conf_dir);
        let _ = std::fs::create_dir_all(&data_subdir);
        let _ = std::fs::create_dir_all(&logs_dir);

        Ok(Self {
            data_dir,
            jwt_refresh_lock: Arc::new(Mutex::new(())),
            qoder_pool_lock: Arc::new(Mutex::new(())),
            codearts_pool_lock: Arc::new(Mutex::new(())),
            wb_pool_lock: Arc::new(Mutex::new(())),
            buddy_ai_pool_lock: Arc::new(Mutex::new(())),
            group_defs_lock: Arc::new(Mutex::new(())),
            events: Arc::new(Mutex::new(None)),
        })
    }

    /// 以既有数据目录构造（vault ns_* 等只有 data_dir 的调用方使用）；
    /// 仅持有目录与锁，不做目录创建等副作用（目录已由主实例创建）。
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            jwt_refresh_lock: Arc::new(Mutex::new(())),
            qoder_pool_lock: Arc::new(Mutex::new(())),
            codearts_pool_lock: Arc::new(Mutex::new(())),
            wb_pool_lock: Arc::new(Mutex::new(())),
            buddy_ai_pool_lock: Arc::new(Mutex::new(())),
            group_defs_lock: Arc::new(Mutex::new(())),
            events: Arc::new(Mutex::new(None)),
        }
    }

    /// 配置文件路径：base_dir/conf/name
    pub fn conf_path(&self, name: &str) -> PathBuf {
        let dir = self.data_dir.join("conf");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name)
    }

    /// 数据文件路径：base_dir/data/name
    pub fn data_path(&self, name: &str) -> PathBuf {
        let dir = self.data_dir.join("data");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name)
    }

    /// 日志目录路径：base_dir/logs
    pub fn logs_dir(&self) -> PathBuf {
        let dir = self.data_dir.join("logs");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// 兼容性 path()：根据文件名自动路由到正确的子目录
    /// - 配置文件 → conf/
    /// - 数据文件 → data/
    /// - logs → logs/（日志根目录）
    /// - 其他 → data/（默认）
    pub fn path(&self, name: &str) -> PathBuf {
        if CONF_FILES.contains(&name) {
            self.conf_path(name)
        } else if name == "logs" {
            // 日志根目录：base_dir/logs
            self.logs_dir()
        } else if name == "profiles" || name == "certs" {
            // 数据子目录
            let dir = self.data_path(name);
            let _ = std::fs::create_dir_all(&dir);
            dir
        } else {
            self.data_path(name)
        }
    }

    pub fn settings(&self) -> Settings {
        // SQLite 化（docs/sqllite-storage-plan.md P2）：kv 文档读取，
        // 缺失/为空/解析失败均回退默认（与原 fs_utils::read_json 语义一致）
        let db = crate::store::db(&self.data_dir);
        // 单次读取（审查 L）：settings() 是每 tick 多任务调用的热路径，此前
        // kv_get + kv_get_raw 对同一整文档 SELECT 两次纯属浪费——raw 只取一次，
        // Settings 反序列化与「键是否存在」判定共用同一次解析结果
        let raw = db.kv_get_raw("app_settings");
        let parsed = raw.as_deref().and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok());
        let mut s: Settings = parsed
            .clone()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        // Trae 每日签到开关（issue #255，默认开）：serde default_true 只覆盖
        // 「kv 存在但字段缺失」——kv 键整体缺失/解析失败走派生 Default（bool=false）
        // 会漏开。按 kv JSON 是否携带本键精确回填：显式 false 永不被此处复活，
        // 字段缺失或整键缺失回填默认开（对齐 buddy_ai_renew_enabled 既有定式）
        if !parsed
            .as_ref()
            .map(|v| v.get("trae_checkin_enabled").is_some())
            .unwrap_or(false)
        {
            s.trae_checkin_enabled = true;
        }
        // proxy_domains 为空时回填默认值，确保设置页始终展示默认解密白名单；
        // 仍为历届旧默认时也迁移到新默认（用户未自定义过才替换）。新默认移出
        // doubao.com 宽后缀：豆包客户端 ttnet 原生栈对其证书锁定，解密会被拒
        // （页面空白）；zijieapi.com 实测可正常 MITM，保留（Trae 抓包需要）
        if s.proxy_domains.trim().is_empty()
            || s.proxy_domains == crate::models::legacy_proxy_domains()
            || s.proxy_domains == crate::models::legacy_proxy_domains_with_doubao()
            || s.proxy_domains == crate::models::legacy_proxy_domains_narrow()
            // CodeArts（华为云码道）：API 走 snap-access/sts *.cn-north-4.myhuaweicloud.com，
            // OAuth 门户走 codearts.huaweicloud.com——未自定义过则从上一版默认迁移补上
            || s.proxy_domains == crate::models::legacy_proxy_domains_without_codearts()
        {
            s.proxy_domains = crate::models::default_proxy_domains();
        }
        // 豆包端点已实测固化，回填默认值；旧默认（doubao.com 首页）也迁移到新默认（用户未自定义才替换）
        if s.doubao_renew_url.clone().unwrap_or_default().trim().is_empty()
            || s.doubao_renew_url.clone().unwrap_or_default() == crate::models::legacy_doubao_renew_url()
        {
            s.doubao_renew_url = Some(crate::models::default_doubao_renew_url());
        }
        if s.doubao_quota_url.clone().unwrap_or_default().trim().is_empty() {
            s.doubao_quota_url = Some(crate::models::default_doubao_quota_url());
        }
        // buddy-ai 打卡时刻零值回填（Settings::default 路径 String=""；默认 09:20）
        if s.buddy_ai_checkin_hhmm.trim().is_empty() {
            s.buddy_ai_checkin_hhmm = "09:20".into();
        }
        // buddy-ai 续期/目录/积分同步默认开（kv 键整体缺失走派生 Default，serde
        // default_true 不生效；hhmm 空视为从未配置，回填默认开——对齐 jwt_renew/
        // wb_catalog 既有定式；用户显式关后 hhmm 保持非空不会被复活）。
        // 注意：credits_sync_enabled 回填须在下方 mode 空派生之前，派生才能得 "daily"
        if s.buddy_ai_renew_hhmm.trim().is_empty() {
            s.buddy_ai_renew_enabled = true;
            s.buddy_ai_renew_hhmm = "10:35".into();
        }
        if s.buddy_ai_catalog_sync_hhmm.trim().is_empty() {
            s.buddy_ai_catalog_sync_enabled = true;
            s.buddy_ai_catalog_sync_hhmm = "05:55".into();
        }
        if s.buddy_ai_credits_sync_hhmm.trim().is_empty() {
            s.buddy_ai_credits_sync_enabled = true;
            s.buddy_ai_credits_sync_hhmm = "23:45".into();
        }
        // buddy-ai 积分同步模式零值归一：空视为旧数据（只有 enabled 布尔），
        // 按旧开关派生保持语义：true→daily（原每日定时口径）、false→off
        if s.buddy_ai_credits_sync_mode.trim().is_empty() {
            s.buddy_ai_credits_sync_mode =
                if s.buddy_ai_credits_sync_enabled { "daily" } else { "off" }.into();
        }
        // buddy-ai 积分同步间隔小时数：非法回退 2，越界 clamp 到 1..=24
        {
            let v = s
                .buddy_ai_credits_sync_hours
                .trim()
                .parse::<i64>()
                .map(|h| h.clamp(1, 24))
                .unwrap_or(2);
            s.buddy_ai_credits_sync_hours = v.to_string();
        }
        // buddy-ai 积分同步 every_days 间隔天数：非法回退 1，越界 clamp 到 1..=30
        {
            let v = s
                .buddy_ai_credits_sync_days
                .trim()
                .parse::<i64>()
                .map(|d| d.clamp(1, 30))
                .unwrap_or(1);
            s.buddy_ai_credits_sync_days = v.to_string();
        }
        // 侧边栏应用显示：固定应用零值回填（kv 全缺失走 Settings::default() 时 String=""）；
        // buddy-ai（国际版）默认隐藏、不参与固定应用——脏值防御性回落 trae
        if s.pinned_app.trim().is_empty() || s.pinned_app == "buddy-ai" {
            s.pinned_app = "trae".into();
        }
        // 隐藏列表归一：丢弃非法 key、去重排序；固定应用强制可见（双保险，前端同样约束）。
        // buddy-ai 不进隐藏列表——其可见性走独立 opt-in 开关 buddy_ai_visible
        {
            let pinned = s.pinned_app.clone();
            s.hidden_apps.retain(|k| {
                matches!(k.as_str(), "trae" | "buddy" | "qoder") && k != &pinned
            });
            s.hidden_apps.sort_unstable();
            s.hidden_apps.dedup();
        }
        // codearts（华为云码道）：hidden_apps 不放行——其可见性走独立 opt-in 开关
        // codearts_visible（与 buddy-ai 同构），不进隐藏列表
        // 自定义图标归一：丢弃非法 key 与空图标名（等于未配置）；非法图标名不在此校验，
        // 前端 resolveAppIcon 未命中即回退默认图标（候选表只有前端持有，避免后端重复维护）。
        // buddy-ai（BuddyAI 国际版）：图标自定义放行（应用显示面板行首入口），
        // hidden_apps 不放行（可见性走独立 opt-in 开关）；
        // codearts（华为云码道）：同 buddy-ai 口径，图标放行、可见性走 codearts_visible opt-in
        s.app_icons
            .retain(|k, v| crate::models::is_valid_app_key(k) && !v.trim().is_empty());
        // 应用显示顺序归一：仅保留合法 key + 保序去重（HashSet 全量去重——
        // Vec::dedup 只去相邻重复，非相邻重复如 [trae,buddy,trae] 漏网；
        // 保持用户拖拽后的相对顺序，不排序）；未提及/空缺 = 前端按内置默认顺序补在末尾
        s.app_order.retain(|k| crate::models::is_valid_app_key(k));
        let mut seen_order = std::collections::HashSet::new();
        s.app_order.retain(|k| seen_order.insert(k.clone()));
        s
    }

    /// 发出后台事件（尽力而为）：name 如 "board-data-synced"，payload 为 JSON 对象。
    /// 通道未注入/无订阅者时静默丢弃（事件不参与业务正确性）
    pub fn emit_event(&self, name: &str, payload: serde_json::Value) {
        let guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send((name.to_string(), payload));
        }
    }
}

// （PS 桥 Rust 化后 resolve_ps_dir 与 tauri.conf.json resources 的 ps/ 资源一并移除——
// 切换/保存/备份/恢复/保活全链路由 switcher 模块进程内直调，无外部运行时依赖）
