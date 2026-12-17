use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::models::Settings;

/// 应用数据目录名（品牌 ai-work-assistant）
pub const DATA_DIR_NAME: &str = "AIWorkAssistant";
/// 旧版数据目录名（品牌迁移前为 Trae Work Assistant），启动时自动迁移到新版目录
pub const LEGACY_DATA_DIR_NAME: &str = "TraeWorkAssistant";
/// 旧版 bundle identifier（品牌迁移前），其 WebView2 数据目录同样需要迁移（仅 Windows）
#[cfg(windows)]
pub const LEGACY_IDENTIFIER: &str = "com.traework.assistant";
/// 新版 bundle identifier（与 LEGACY 同为 WebView2 目录迁移专用，仅 Windows 消费）
#[cfg(windows)]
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
pub fn migrate_legacy_dirs() -> Option<String> {
    let mut notes: Vec<String> = Vec::new();

    // 1) 数据目录迁移（复制语义；mac 无旧版数据，legacy.is_dir() 恒 false 天然跳过）
    if let Ok(appdata) = crate::platform::app_support_root() {
        let legacy = appdata.join(LEGACY_DATA_DIR_NAME);
        let new_dir = appdata.join(DATA_DIR_NAME);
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
    //    F-75 M0-0.3：mac 无 WebView2 用户数据目录概念（WKWebView 数据由系统按
    //    bundle identifier 管理随 app 删除清除），整段 cfg(windows) 门控
    #[cfg(windows)]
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
#[cfg(windows)]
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

/// 应用全局状态。base_dir 指向 %APPDATA%\AIWorkAssistant；
/// 子目录: conf/ (配置), data/ (数据), logs/ (日志)
/// Clone 支持把状态克隆进后台工作线程（签到/任务等直调场景）。
#[derive(Clone)]
pub struct AppState {
    pub data_dir: PathBuf,
    /// JWT 刷新锁：防止多个并发请求同时 ExchangeToken（Arc 共享跨线程）
    pub jwt_refresh_lock: Arc<Mutex<()>>,
    /// Qoder 账号池读-改-写互斥（F-80 I09）：OAuth/PAT/IDE 导入、改名/移除、
    /// 签到回写过期时间、指纹回填等路径并发时整池覆盖会丢更新，统一持锁执行
    pub qoder_pool_lock: Arc<Mutex<()>>,
    /// CodeArts（华为云码道）账号池读-改-写互斥：AK/SK 入池/改名/移除/
    /// 签到回写等路径并发时整池覆盖会丢更新，统一持锁执行
    pub codearts_pool_lock: Arc<Mutex<()>>,
    /// WorkBuddy 账号池读-改-写互斥：全部「load_pool→内存改→save_pool」写点
    /// （命令线程/后台刷新线程/调度器三方并发）持锁执行，防旧副本整文档覆盖
    /// 丢账号（lost-update）；长窗口网络调用（回填/续期）在锁外完成后短临界区写回
    pub wb_pool_lock: Arc<Mutex<()>>,
    /// Buddy 国际版（buddy-ai）账号池读-改-写互斥：与 wb_pool_lock 同语义、
    /// 独立实例（§3.4 隔离清单——失败域与锁域均不与国内池交织）
    pub buddy_ai_pool_lock: Arc<Mutex<()>>,
    /// Doubao 账号池读-改-写互斥：同 wb_pool_lock，罩住命令/巡检任务/保活线程
    /// 与 vault 启动迁移的全部写点
    pub doubao_pool_lock: Arc<Mutex<()>>,
    /// 组织定义（groups / tags 行文档表）读-改-写互斥：shared_groups 的
    /// create/update/delete、tags 的 create/update/delete、qoder 导入的 defs
    /// 合并、account_tags_set 的校验+写入全部持锁执行，杜绝并发「load→save」
    /// 互相覆盖（丢新分组/丢新标签/复活已删项）与「校验后删除」幽灵 TOCTOU。
    /// 锁序固定「池锁 → defs锁」：需要双锁的路径（qoder 导入、账号 move 复检）
    /// 先持池锁再持本锁；本锁之下只嵌套 store::docs 的 org_defs_lock（单向）
    pub group_defs_lock: Arc<Mutex<()>>,
}

/// 配置文件名列表（路由到 conf/ 目录）
const CONF_FILES: &[&str] = &["app_settings.json"];

/// 修复 3（issue #153）：canonicalize 解析 Junction/目录联接到真实路径。
/// APPDATA 下若存在联接链（如用户手工迁移目录），路径不解析会让 vault
/// 等组件踩 os error 448（ERROR_UNTRUSTED_MOUNT_POINT）；解析失败（理论上
/// 仅在极端 IO 环境发生）退回未解析路径，不阻塞启动。
/// macos_main 合并适配：Windows canonicalize 返回 verbatim 路径（\\?\C:\…），
/// strip 前缀还原普通形态（与 app_support_root 拼接口径一致，防日志/配置
/// 展示与路径等值比较出现两套写法；macOS canonicalize 无此前缀，无副作用）。
/// 提取为独立函数供测试同口径断言（审查修复：测试机 APPDATA 存在 Junction
/// 时，裸 expected 与解析后 data_dir 不等会误报）。
fn canonicalized_data_dir(path: std::path::PathBuf) -> std::path::PathBuf {
    match path.canonicalize() {
        Ok(c) => {
            let s = c.to_string_lossy().to_string();
            // Windows verbatim 还原：\\?\C:\… → C:\…；\\?\UNC\server\share → \\server\share
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                std::path::PathBuf::from(format!(r"\\{rest}"))
            } else {
                std::path::PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
            }
        }
        Err(_) => path,
    }
}

impl AppState {
    pub fn new() -> Result<Self, String> {
        // 数据目录：%APPDATA%\AIWorkAssistant（macOS: ~/Library/Application Support/AIWorkAssistant，
        // F-75 M0-0.3；Qoder 账号池 qoder_pool/token store/快照 profiles_qoder* 全部落在此目录下），
        // 不存在则创建。平台根收口 platform::app_support_root（Windows=APPDATA / mac=dirs::data_dir()）
        let data_dir = crate::platform::app_support_root()?.join(DATA_DIR_NAME);
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("创建数据目录失败: {e}"))?;

        let data_dir = canonicalized_data_dir(data_dir);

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
            doubao_pool_lock: Arc::new(Mutex::new(())),
            group_defs_lock: Arc::new(Mutex::new(())),
        })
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
        let mut s: Settings = crate::store::db(&self.data_dir).kv_get("app_settings");
        // proxy_domains 为空时回填默认值，确保设置页始终展示默认解密白名单；
        // 仍为历届旧默认时也迁移到新默认（用户未自定义过才替换）。新默认移出
        // doubao.com 宽后缀：豆包客户端 ttnet 原生栈对其证书锁定，解密会被拒
        // （页面空白）；zijieapi.com 实测可正常 MITM，保留（Trae 抓包需要）
        if s.proxy_domains.trim().is_empty()
            || s.proxy_domains == crate::models::legacy_proxy_domains()
            || s.proxy_domains == crate::models::legacy_proxy_domains_with_doubao()
            || s.proxy_domains == crate::models::legacy_proxy_domains_narrow()
            // F-80：Qoder 域追加前的历届默认（含上一版 9 域默认），未自定义过则补上 qoder.com.cn
            || s.proxy_domains == crate::models::legacy_proxy_domains_without_qoder()
            // p3-2：Qoder chat 抓包需要 qoder.sh/qoder.cn/qoder.ai（worker 模型端点
            // api2-v2.qoder.sh），未自定义过则从旧 10 域默认迁移到新默认
            || s.proxy_domains == crate::models::legacy_proxy_domains_with_qoder_cn()
            // p3-2e 遗漏版：三 Qoder 域默认（qoder.com.cn + qoder.cn + qoder.com，
            // F-80 扩展版），p3-2b 迁移列表漏了它，被误判为自定义导致 qoder.sh/
            // qoder.ai 始终未进解密白名单（运行时横幅实测确认），补上
            || s.proxy_domains == crate::models::legacy_proxy_domains_qoder_com()
            // CodeArts（华为云码道）：API 走 snap-access/sts *.cn-north-4.myhuaweicloud.com，
            // OAuth 门户走 codearts.huaweicloud.com——未自定义过则从上一版 13 域默认迁移补上
            || s.proxy_domains == crate::models::legacy_proxy_domains_without_codearts()
            // huaweicloud.com 宽后缀：覆盖华为云控制台/门户全部子域——未自定义过
            // 则从上一版 15 域默认（含 CodeArts 两域但无宽后缀）迁移补上
            || s.proxy_domains == crate::models::legacy_proxy_domains_without_huaweicloud()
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
        // 豆包调度开关（issue #147，默认开）：kv 完全缺失走 Settings::default()
        //（派生 Default bool=false）会漏开——kv 无 app_settings 键即「从未配置」，
        // 回填默认开；kv 存在时新增字段由 serde default_true 兜底，
        // 用户显式关闭后不会被此处重新打开。外层布尔守卫：默认开的常规路径
        // 不追加第二次 kv 查询（settings() 为高频调用）。
        // 「从未配置」判定（审查 M，kv_get_raw_checked 三态）：值存在但解析失败
        // 时同样视为从未配置；**读库失败（Err）保守跳过回填 fail-closed**——裸
        // kv_get_raw 的 .ok() 会把读失败与无键合并为 None，瞬时读库失败会把用户
        // 显式关闭的开关重新打开（重开用户配置）。同构 random_checkin 三态模式
        if !s.doubao_keepalive_enabled || !s.doubao_quota_enabled || !s.doubao_probe_auto_keepalive {
            // 「从未配置」判定：键缺失，或键存在但内容损坏——kv_get 对损坏内容
            // 回退 Settings::default()（双开关落 false）而 kv_get_raw 返回 Some，
            // 只判键缺失会漏掉损坏路径（3.8.5 审查 L1：kv 半写/手改后双开关恒关）。
            // 解析口径与 kv_get::<Settings> 一致（合法 JSON 但按 Settings 解析失败
            // 同样回退默认，Value 口径会漏判这类行）。
            // 严格版读取（第四轮审查修复，与下方 trae 判定同口径）：kv_get_raw 的
            // None 把「读库失败」与「无键」合并——读库瞬时失败（busy/锁超时）会误判
            // 从未配置，把用户显式关闭的三个豆包开关复活。fail-closed：Err 保守跳过
            // 回填（维持 s 现值，下次启动重试），None 才视为未配置
            let never_configured = match crate::store::db(&self.data_dir).kv_get_raw_checked("app_settings") {
                Err(_) => false,
                Ok(None) => true,
                Ok(Some(raw)) => serde_json::from_str::<Settings>(&raw).is_err(),
            };
            if never_configured {
                s.doubao_keepalive_enabled = true;
                s.doubao_quota_enabled = true;
                s.doubao_probe_auto_keepalive = true;
            }
        }
        // Trae JWT 续期调度（issue #27）：kv 完全缺失走 Settings::default()（bool=false/
        // String=""）会漏开——时刻为空视为从未配置，统一回填默认开 + 09:00；
        // 用户显式关闭后 hhmm 保持非空，不会被此处重新打开
        if s.jwt_renew_hhmm.trim().is_empty() {
            s.jwt_renew_enabled = true;
            s.jwt_renew_hhmm = "09:00".into();
        }
        // WorkBuddy 每日成长任务（任务配置页）：同款零值回填（默认开 + 09:00）
        if s.wb_growth_hhmm.trim().is_empty() {
            s.wb_growth_enabled = true;
            s.wb_growth_hhmm = "09:00".into();
        }
        // WorkBuddy 每日签到时刻零值回填（默认 09:10；开关 auto_checkin 在 workbuddy_settings 不动）
        if s.wb_checkin_hhmm.trim().is_empty() {
            s.wb_checkin_hhmm = "09:10".into();
        }
        // buddy-ai 打卡时刻零值回填（Settings::default 路径 String=""）
        if s.buddy_ai_checkin_hhmm.trim().is_empty() {
            s.buddy_ai_checkin_hhmm = "09:20".into();
        }
        // Trae 每日签到时刻零值回填（默认 09:00）：开关 trae_checkin_enabled
        //（issue #255，默认开）同款回填——kv 完全缺失走派生 Default（bool=false）
        // 会漏开。回填开前必须核实 kv 是否显式携带该键：用户显式关闭但从未配置
        // 时刻的场景（kv 有 trae_checkin_enabled=false、无 trae_checkin_hhmm），
        // hhmm 为空但开关必须保持关闭，不得被此处重新打开。
        // 审查 M（三态对齐）：读库失败（Err）保守视为「已配置」跳过开关回填
        // fail-closed——裸 kv_get_raw 的 .ok() 会把读失败折叠成「从未配置」，
        // 瞬时读库失败会重开用户显式关闭的开关
        if s.trae_checkin_hhmm.trim().is_empty() {
            let explicit_enabled_in_kv =
                match crate::store::db(&self.data_dir).kv_get_raw_checked("app_settings") {
                    Err(_) => true, // 读库失败：保守按「已配置」处理，不回填开关
                    Ok(None) => false,
                    Ok(Some(raw)) => serde_json::from_str::<serde_json::Value>(&raw)
                        .ok()
                        .and_then(|v| v.get("trae_checkin_enabled").cloned())
                        .is_some(),
                };
            if !explicit_enabled_in_kv {
                s.trae_checkin_enabled = true;
            }
            s.trae_checkin_hhmm = "09:00".into();
        }
        // Qoder 调度零值回填（F-80 §5.7）：时刻为空视为从未配置，回填默认开（教训对照 wb_growth_hhmm）
        if s.qoder_checkin_hhmm.trim().is_empty() {
            s.qoder_checkin_hhmm = "10:15".into();
        }
        // 注意：此处仅回填时刻，不改 enabled——开关的派生权威在下方 mode 归一
        //（若此处强行置 true，旧 kv 显式 enabled=false + 空 hhmm 会被错误拉起为 every_hours）
        if s.qoder_credits_sync_hhmm.trim().is_empty() {
            s.qoder_credits_sync_hhmm = "23:40".into();
        }
        // Qoder Token 续期间隔：零值回填默认 6 + 域钳制 1~24（serde default 已给 6，
        // 此处兜底旧数据/手改配置越界值；调度器侧另有 max(1) 防线）
        if s.qoder_token_renew_interval_hours == 0 {
            s.qoder_token_renew_interval_hours = 6;
        }
        s.qoder_token_renew_interval_hours = s.qoder_token_renew_interval_hours.min(24);
        // Qoder 会话流水定时合并（qoder-sessions-compact）：同款零值回填
        //（kv 完全缺失走派生 Default bool=false 会漏开；时刻为空视为从未配置，回填默认开）
        if s.qoder_sessions_compact_hhmm.trim().is_empty() {
            s.qoder_sessions_compact_enabled = true;
            s.qoder_sessions_compact_hhmm = "04:30".into();
        }
        // Qoder 积分数据同步模式零值归一：mode 为空视为旧数据（只有 enabled 布尔），
        // 按旧开关派生保持语义：true→every_hours（对齐 Buddy/Trae 默认）、false→off；
        // 间隔小时数并入下方 clamp 循环
        if s.qoder_credits_sync_mode.trim().is_empty() {
            s.qoder_credits_sync_mode =
                if s.qoder_credits_sync_enabled { "every_hours" } else { "off" }.into();
        }
        // buddy-ai 积分同步模式零值归一：空视为旧数据（只有 enabled 布尔），
        // 按旧开关派生保持语义：true→daily（原每日定时口径）、false→off
        if s.buddy_ai_credits_sync_mode.trim().is_empty() {
            s.buddy_ai_credits_sync_mode =
                if s.buddy_ai_credits_sync_enabled { "daily" } else { "off" }.into();
        }
        // 模型目录每日同步（Buddy/Trae）：同款零值回填（默认开）；同步幂等且不消耗积分，
        // 无账号时调度器静默跳过，默认开安全
        if s.wb_catalog_sync_hhmm.trim().is_empty() {
            s.wb_catalog_sync_enabled = true;
            s.wb_catalog_sync_hhmm = "05:45".into();
        }
        if s.trae_models_sync_hhmm.trim().is_empty() {
            s.trae_models_sync_enabled = true;
            s.trae_models_sync_hhmm = "05:40".into();
        }
        // 看板数据同步模式零值归一：空值视为各平台默认（every_hours 每2小时，
        // issue #82 会话明细定时落盘），时刻由调度器回退内置默认；
        // 显式 "off"/"hourly"/"daily"/"every_hours" 原样生效；
        // 间隔小时数：非法解析回退 2，越界 clamp 到 1..=24
        if s.wb_credits_sync_mode.trim().is_empty() {
            s.wb_credits_sync_mode = "every_hours".into();
        }
        if s.trae_credits_sync_mode.trim().is_empty() {
            s.trae_credits_sync_mode = "every_hours".into();
        }
        if s.doubao_sync_mode.trim().is_empty() {
            s.doubao_sync_mode = "every_hours".into();
        }
        for field in [
            &mut s.wb_credits_sync_hours,
            &mut s.trae_credits_sync_hours,
            &mut s.qoder_credits_sync_hours,
            &mut s.buddy_ai_credits_sync_hours,
            &mut s.doubao_sync_hours,
        ] {
            let v = field.trim().parse::<i64>().map(|h| h.clamp(1, 24)).unwrap_or(2);
            *field = v.to_string();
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
        // 侧边栏应用显示：固定应用零值回填（kv 全缺失走 Settings::default() 时 String=""）
        if s.pinned_app.trim().is_empty() || s.pinned_app == "buddy-ai" {
            // buddy-ai（国际版）默认隐藏、不参与固定应用（GeneralSettingsPanel 同口径）；
            // 脏值防御性回落 trae
            s.pinned_app = "trae".into();
        }
        // 隐藏列表归一：丢弃非法 key、去重排序；固定应用强制可见（双保险，前端同样约束）
        {
            let pinned = s.pinned_app.clone();
            s.hidden_apps.retain(|k| {
                matches!(k.as_str(), "trae" | "buddy" | "qoder" | "doubao") && k != &pinned
            });
            s.hidden_apps.sort_unstable();
            s.hidden_apps.dedup();
        }
        // codearts（华为云码道）：hidden_apps 不放行——其可见性走独立 opt-in 开关
        // codearts_visible（与 buddy-ai 同构），不进隐藏列表
        // 自定义图标归一：丢弃非法 key 与空图标名（等于未配置）；非法图标名不在此校验，
        // 前端 resolveAppIcon 未命中即回退默认图标（候选表只有前端持有，避免后端重复维护）
        // buddy-ai（BuddyAI 国际版）：图标自定义放行（应用显示面板行首入口），hidden_apps 不放行——
        // 其可见性走独立 opt-in 开关 buddy_ai_visible，不进隐藏列表
        // codearts（华为云码道）：同 buddy-ai 口径，图标放行、可见性走 codearts_visible opt-in
        s.app_icons
            .retain(|k, v| crate::models::is_valid_app_key(k) && !v.trim().is_empty());
        // 应用显示顺序归一：仅保留合法 key + 保序去重（HashSet 全量去重——
        // Vec::dedup 只去相邻重复，非相邻重复如 [trae,buddy,trae] 漏网；
        // 保持用户拖拽后的相对顺序，不排序）；未提及/空缺 = 前端按内置默认顺序补在末尾
        s.app_order.retain(|k| crate::models::is_valid_app_key(k));
        let mut seen_order = std::collections::HashSet::new();
        s.app_order.retain(|k| seen_order.insert(k.clone()));
        // 通知渠道迁移（F-19 → 系统设置页通知渠道面板，全部应用共用）：
        // app_settings 渠道字段双 None 时从旧 workbuddy_settings 一次性搬运。
        // 命中即 kv_set 回写持久化——push_notify 裸读 kv 不经过本函数，仅内存视图会让
        // 推送链路读不到迁移值（老用户通知静默失效）；同时移除旧 kv 的通知键，
        // 区分「从未配置」与「用户显式清空」，防止清空后被迁移逻辑复活。
        if s.notify_webhook_url.is_none() && s.notify_serverchan_sendkey.is_none() {
            let db = crate::store::db(&self.data_dir);
            let raw = db.kv_get_raw("workbuddy_settings");
            let wb: serde_json::Value = raw
                .as_deref()
                .and_then(|r| serde_json::from_str(r).ok())
                .unwrap_or(serde_json::Value::Null);
            let legacy = |key: &str| {
                wb.get(key)
                    .and_then(|x| x.as_str())
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
            };
            let migrated_webhook = legacy("notify_wechat_webhook");
            let migrated_sendkey = legacy("notify_serverchan_sendkey");
            if migrated_webhook.is_some() || migrated_sendkey.is_some() {
                s.notify_webhook_url = migrated_webhook.clone();
                s.notify_serverchan_sendkey = migrated_sendkey.clone();
                // kv_update 打点写入（审查修复）：原整文档 kv_set(&s) 基于函数开头的
                // 读快照，并发 settings_set（kv_update 事务化 patch）落在两读之间会被
                // 整文档覆盖丢更新——改为锁内读当前文档、仅 patch 两个通知键。
                // 恒 Ok(true)：kv_update 已把缺失/非对象存量归一为 {}（app_settings
                // 缺失时会创建仅含两通知键的文档，其余字段走 serde default 兜底），
                // 若返回 Ok(false) 会被下方 is_ok() 误判成功并清掉旧键致迁移值丢失
                let patch_ok = db
                    .kv_update::<String>("app_settings", |cur| {
                        if let Some(obj) = cur.as_object_mut() {
                            if let Some(w) = &migrated_webhook {
                                obj.insert("notify_webhook_url".into(), serde_json::json!(w));
                            }
                            if let Some(k) = &migrated_sendkey {
                                obj.insert("notify_serverchan_sendkey".into(), serde_json::json!(k));
                            }
                        }
                        Ok(true)
                    })
                    .is_ok();
                // 写失败下次重试（与 load_models 回填同策略）；写成功后清掉旧键，迁移不可逆
                if patch_ok {
                    if let Some(obj) = wb.as_object() {
                        let mut cleaned = obj.clone();
                        cleaned.remove("notify_wechat_webhook");
                        cleaned.remove("notify_serverchan_sendkey");
                        let _ = db.kv_set_raw("workbuddy_settings", &serde_json::to_string(&cleaned).unwrap_or_default());
                    }
                }
            }
        }
        s
    }
}

// （PS 桥 Rust 化后 resolve_ps_dir 与 tauri.conf.json resources 的 ps/ 资源一并移除——
// 切换/保存/备份/恢复/保活全链路由 switcher 模块进程内直调，无外部运行时依赖）

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 数据目录落app_support_root() {
        // F-75 M0-0.3：数据根目录不再直读 APPDATA 环境变量，锁定与 platform 基根一致
        let s = AppState::new().expect("AppState::new");
        let expected = crate::platform::app_support_root()
            .expect("app_support_root")
            .join(DATA_DIR_NAME);
        // 同口径 canonicalize（审查修复：测试机 APPDATA 为 Junction 时裸路径
        // 与解析后 data_dir 不等——正是 canonicalized_data_dir 修复的目标场景）
        let expected = canonicalized_data_dir(expected);
        assert_eq!(s.data_dir, expected);
        // 子目录结构（conf/data/logs）在 new() 内已创建
        assert!(s.data_dir.join("conf").is_dir());
        assert!(s.data_dir.join("data").is_dir());
        assert!(s.data_dir.join("logs").is_dir());
    }

    fn tmp_state(tag: &str) -> AppState {
        let d = std::env::temp_dir().join(format!("twa_state_notify_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        AppState {
            data_dir: d,
            jwt_refresh_lock: Arc::new(Mutex::new(())),
            qoder_pool_lock: Arc::new(Mutex::new(())),
            codearts_pool_lock: Arc::new(Mutex::new(())),
            wb_pool_lock: Arc::new(Mutex::new(())),
            buddy_ai_pool_lock: Arc::new(Mutex::new(())),
            doubao_pool_lock: Arc::new(Mutex::new(())),
            group_defs_lock: Arc::new(Mutex::new(())),
        }
    }

    /// 3.8.5 审查修复（L1）：kv 半写/损坏（键存在但内容非法）→ 双开关回填默认开；
    /// 显式关闭（合法 kv）不被回填复活
    #[test]
    fn settings_corrupt_kv_backfills_doubao_switches() {
        let st = tmp_state("corrupt_kv");
        crate::store::db(&st.data_dir)
            .kv_set_raw("app_settings", "{invalid json")
            .unwrap();
        let s = st.settings();
        assert!(
            s.doubao_keepalive_enabled && s.doubao_quota_enabled,
            "损坏 kv 路径必须回填默认开"
        );
        crate::store::db(&st.data_dir)
            .kv_set(
                "app_settings",
                &serde_json::json!({
                    "doubao_keepalive_enabled": false,
                    "doubao_quota_enabled": false
                }),
            )
            .unwrap();
        let s2 = st.settings();
        assert!(
            !s2.doubao_keepalive_enabled && !s2.doubao_quota_enabled,
            "显式关闭不被回填复活"
        );
    }

    /// 旧 workbuddy_settings 通知字段 → app Settings 一次性搬运：回写 app_settings 持久化 +
    /// 移除旧 kv 通知键（push_notify 裸读 kv，必须落盘才能读到迁移值）
    #[test]
    fn settings_migrates_notify_from_workbuddy_kv() {
        let st = tmp_state("migrate");
        crate::store::db(&st.data_dir)
            .kv_set_raw(
                "workbuddy_settings",
                r#"{"notify_wechat_webhook":"https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abc","notify_serverchan_sendkey":"SCT123","other_field":1}"#,
            )
            .unwrap();
        let s = st.settings();
        assert_eq!(
            s.notify_webhook_url.as_deref(),
            Some("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abc")
        );
        assert_eq!(s.notify_serverchan_sendkey.as_deref(), Some("SCT123"));
        // 落盘验证：kv app_settings 已含迁移值；旧 kv 通知键已移除（其余字段保留）
        let persisted: crate::models::Settings = crate::store::db(&st.data_dir).kv_get("app_settings");
        assert_eq!(persisted.notify_serverchan_sendkey.as_deref(), Some("SCT123"));
        let wb_raw = crate::store::db(&st.data_dir).kv_get_raw("workbuddy_settings").unwrap();
        assert!(!wb_raw.contains("notify_wechat_webhook"), "旧通知键应被移除: {wb_raw}");
        assert!(wb_raw.contains("other_field"), "其余字段保留: {wb_raw}");
        // 幂等：再次读取结果一致（迁移已持久化，不再重复触发）
        let s2 = st.settings();
        assert_eq!(s2.notify_webhook_url, s.notify_webhook_url);
        assert_eq!(s2.notify_serverchan_sendkey, s.notify_serverchan_sendkey);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 用户显式清空渠道（存 null → None）后不再被迁移复活（旧键已在迁移时移除）
    #[test]
    fn settings_notify_not_revived_after_explicit_clear() {
        let st = tmp_state("no_revive");
        let db = crate::store::db(&st.data_dir);
        db.kv_set_raw("workbuddy_settings", r#"{"notify_wechat_webhook":"https://old.example.com/hook"}"#).unwrap();
        let s = st.settings();
        assert_eq!(s.notify_webhook_url.as_deref(), Some("https://old.example.com/hook"), "首启迁移生效");
        // 模拟用户在面板清空渠道：app_settings 存 null（前端 `|| null` 语义）
        db.kv_set_raw(
            "app_settings",
            r#"{"notify_enabled":true,"notify_webhook_url":null,"notify_serverchan_sendkey":null}"#,
        )
        .unwrap();
        let s2 = st.settings();
        assert_eq!(s2.notify_webhook_url, None, "显式清空后不得复活");
        assert_eq!(s2.notify_serverchan_sendkey, None);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 面板已显式配置（非 None）时不被旧值覆盖
    #[test]
    fn settings_migration_skipped_when_panel_already_set() {
        let st = tmp_state("no_overwrite");
        let db = crate::store::db(&st.data_dir);
        db.kv_set_raw("app_settings", r#"{"notify_webhook_url":"https://new.example.com/hook"}"#).unwrap();
        db.kv_set_raw("workbuddy_settings", r#"{"notify_wechat_webhook":"https://old.example.com/hook"}"#).unwrap();
        let s = st.settings();
        assert_eq!(s.notify_webhook_url.as_deref(), Some("https://new.example.com/hook"));
        assert_eq!(s.notify_serverchan_sendkey, None, "webhook 已配置时整体跳过搬运");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 旧值为空白串视为未配置：不搬运，保持 None
    #[test]
    fn settings_migration_ignores_blank_legacy_values() {
        let st = tmp_state("blank");
        crate::store::db(&st.data_dir)
            .kv_set_raw("workbuddy_settings", r#"{"notify_wechat_webhook":"  ","notify_serverchan_sendkey":""}"#)
            .unwrap();
        let s = st.settings();
        assert_eq!(s.notify_webhook_url, None);
        assert_eq!(s.notify_serverchan_sendkey, None);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// proxy_domains 历届旧默认无缝迁移（CodeArts 域 + huaweicloud.com 宽后缀补齐）：
    /// 持久化为历届旧默认（未含 myhuaweicloud.com / codearts.huaweicloud.com /
    /// huaweicloud.com）时，读取侧自动迁移到新默认；用户自定义过的列表（任意非
    /// 历届默认值）保持不动
    #[test]
    fn settings_migrates_legacy_proxy_domains_to_codearts_default() {
        let st = tmp_state("proxy_domains");
        let db = crate::store::db(&st.data_dir);
        // 上一版默认（15 域，未含 huaweicloud.com 宽后缀）→ 读取时迁移到新默认
        db.kv_set_raw(
            "app_settings",
            r#"{"proxy_domains":"trae.cn,trae.com.cn,mchost.guru,zijieapi.com,bytedance.com,volcengine.com,volces.com,treecode.com,doubao.com,qoder.com.cn,qoder.sh,qoder.cn,qoder.ai,myhuaweicloud.com,codearts.huaweicloud.com"}"#,
        )
        .unwrap();
        let s = st.settings();
        assert!(
            s.proxy_domains.contains("myhuaweicloud.com")
                && s.proxy_domains.contains("codearts.huaweicloud.com")
                && s.proxy_domains.contains("huaweicloud.com"),
            "旧默认应迁移补上 huaweicloud.com 宽后缀: {}",
            s.proxy_domains
        );
        // 更早的 13 域默认（未含 CodeArts 两域）同样迁移补齐
        db.kv_set_raw(
            "app_settings",
            r#"{"proxy_domains":"trae.cn,trae.com.cn,mchost.guru,zijieapi.com,bytedance.com,volcengine.com,volces.com,treecode.com,doubao.com,qoder.com.cn,qoder.sh,qoder.cn,qoder.ai"}"#,
        )
        .unwrap();
        let s1 = st.settings();
        assert!(
            s1.proxy_domains.contains("myhuaweicloud.com") && s1.proxy_domains.contains("huaweicloud.com"),
            "13 域旧默认应迁移补上 CodeArts 两域与宽后缀: {}",
            s1.proxy_domains
        );
        // 用户自定义过的列表不被覆盖
        db.kv_set_raw("app_settings", r#"{"proxy_domains":"example.com,custom.org"}"#).unwrap();
        let s2 = st.settings();
        assert_eq!(s2.proxy_domains, "example.com,custom.org");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// kv_get_raw_checked 三态回填方向（审查 M3 回归）：①损坏行 =「从未配置」
    /// 语义（豆包默认开回填走 true 分支、trae 开关回填放行）；②读库失败无法在
    /// 临时库注入，方向已由 Err 分支注释锁定（豆包 Err=>false 不回填防误开、
    /// trae Err=>true 不回填防误关）——本测试覆盖可注入的两态
    #[test]
    fn settings_backfill_tri_state_on_corrupted_kv() {
        let st = tmp_state("backfill_tristate");
        let db = crate::store::db(&st.data_dir);
        // ① 无键 = 从未配置：豆包三开关回填默认开
        let s = st.settings();
        assert!(s.doubao_keepalive_enabled && s.doubao_quota_enabled, "无键应回填默认开");
        // ② 损坏行（非合法 JSON）= 值不可解析，同样视为「从未配置」回填
        db.kv_set_raw("app_settings", "{corrupted").unwrap();
        let s2 = st.settings();
        assert!(s2.doubao_keepalive_enabled, "损坏行应按从未配置回填默认开");
        // ③ 显式关闭不被回填覆盖（回归防误开）
        db.kv_set_raw("app_settings", r#"{"doubao_keepalive_enabled":false}"#).unwrap();
        let s3 = st.settings();
        assert!(!s3.doubao_keepalive_enabled, "显式关闭不得被回填重开");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }
}
