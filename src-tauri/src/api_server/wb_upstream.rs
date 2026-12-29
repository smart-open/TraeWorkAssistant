//! WorkBuddy 上游请求层（T2.1/F-28 + T2.6 双源保活）
//!
//! headers 三铁律（§3.9 ①；PR #279 后 CN/Global 形态分叉）：
//! 1. `Origin` + `Referer` 必带——仅 **Global 区**（buddy-ai，workbuddy.ai 网关
//!    硬校验）。CN 区对齐官方 WorkBuddy 桌面端（5.8.3 日志实证）：不发
//!    Origin/Referer 及任何指纹头，头集合仅 authorization/user-agent/x-domain/
//!    x-product/x-request-id/x-user-id，多带官方不发的头会被判「非真实客户端」
//!    → 会话吊销（#278）；
//! 2. 缺省字段显式 `X-No-*: 1` 占位（User-Id/Enterprise-Id/Department-Info，
//!    仅 Global 区；CN 区缺 x-user-id 时不占位直接不发，对齐官方形态）；
//! 3. **红线：chat 请求绝不携带 `X-Refresh-Token`**——该头只允许出现在
//!    refresh 端点（配 `X-Auth-Refresh-Source: workbuddy`），带此头触发安全拦截。
//!
//! 上游只回 SSE：非流式由 wb_sse::aggregate 本地聚合（payload 层强制 stream:true）。

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::fs_utils;
use crate::tasks::wb_common;

/// 对话上游 base（按区域）
pub const WB_CHAT_HOST_CN: &str = "https://www.workbuddy.cn";
pub const WB_CHAT_HOST_GLOBAL: &str = "https://www.workbuddy.ai";
pub const WB_CHAT_PATH: &str = "/v2/chat/completions";
/// UA 伪装（F-28）
pub const WB_UA: &str = "WorkBuddy/5.8.3 WorkBuddy/5.8.3 CLI/2.161.0";
/// CLI 客户端版本（与 WB_UA 版本一致；X-IDE-Version 指纹头用，issue #48）
pub const WB_CLI_VERSION: &str = "5.8.3";
/// UA 第三段 `CLI/<v>` 的编译期兜底（issue #312 P1-2）：本机客户端 bundle 解析
/// 失败时使用的旧形态实证值——不得回落 WB_CLI_VERSION（5.8.3，X-IDE-Version 口径）
pub const WB_CLI_FALLBACK: &str = "2.161.0";
/// 刷新端点（红线：唯一允许携带 X-Refresh-Token 的地方）
pub const WB_REFRESH_URL: &str = "https://www.workbuddy.cn/v2/plugin/auth/token/refresh";
/// 首字超时（F-34）：上游建连后 10s 内未产出任何字节 → 故障转移
pub const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(10);

/// 动态客户端指纹（issue #123）：UA/X-IDE-Version 从本机已安装客户端解析，
/// 解析失败回落编译期常量（零行为变化）。每进程每区域仅解析一次。
pub struct WbClientFingerprint {
    pub ua: String,
    pub version: String,
}

static FP_CN: OnceLock<WbClientFingerprint> = OnceLock::new();
static FP_INTL: OnceLock<WbClientFingerprint> = OnceLock::new();
/// 指纹解析用 data_dir（settings 自定义路径读取需要；api_server 启动时注册）
static FP_DATA_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

pub fn set_fingerprint_data_dir(dir: &std::path::Path) {
    let _ = FP_DATA_DIR.set(dir.to_path_buf());
}

/// 指纹/设备令牌模块共用的 app_log 落盘目录（api_server 启动时注册；未注册返回 None）
pub(crate) fn fp_data_dir() -> Option<&'static std::path::Path> {
    fingerprint_data_dir()
}

fn fingerprint_data_dir() -> Option<&'static std::path::Path> {
    FP_DATA_DIR.get().map(|p| p.as_path())
}

pub fn wb_client_fingerprint(global_region: bool) -> &'static WbClientFingerprint {
    let cell = if global_region { &FP_INTL } else { &FP_CN };
    cell.get_or_init(|| resolve_client_fingerprint(global_region))
}

/// 客户端版本串归一（4 段式去末尾冗余 `.0`，对齐官方 UA 的 `WorkBuddy/5.13.2` 形态；
/// PE ProductVersion 常带四段 `5.13.2.0`，直接塞进 UA 会与官方不一致）
fn normalize_client_version(v: String) -> String {
    let s = v.trim().to_string();
    if s.matches('.').count() == 3 && s.ends_with(".0") {
        s[..s.len() - 2].to_string()
    } else {
        s
    }
}

fn resolve_client_fingerprint(global_region: bool) -> WbClientFingerprint {
    let resolved = locate_client_exe(global_region)
        .and_then(|exe| crate::pe_version::product_or_file_version(&exe))
        .map(normalize_client_version);
    // UA 第三段 CLI/<v>（issue #312 P1-2）：从本机客户端 bundle 的
    // cli/package.json 解析实际内置 CLI 版本（官方 5.13.2 实发 CLI/2.185.0，
    // 旧硬编码 CLI/2.161.0 是可识别指纹差）；解析失败回落编译期常量。
    // Intl 模板无 CLI 段，同样传值由模板忽略
    let cli = crate::api_server::wb_device_token::resolve_cli_version()
        .unwrap_or_else(|| WB_CLI_FALLBACK.to_string());
    match resolved {
        Some(v) if !v.is_empty() => WbClientFingerprint {
            ua: ua_template(global_region, &v, &cli),
            version: v,
        },
        _ => WbClientFingerprint {
            ua: ua_template(global_region, WB_CLI_VERSION, &cli),
            version: WB_CLI_VERSION.into(),
        },
    }
}

/// 区域 UA 模板（纯函数，测试用独立字面量锁定格式，防 Intl/CN 模板拼错）。
/// `cli` 为客户端内置 agent CLI 版本（仅 CN 模板使用第三段）
fn ua_template(global_region: bool, v: &str, cli: &str) -> String {
    if global_region {
        format!("WorkBuddy/{v} WorkBuddy AI/{v}", v = v)
    } else {
        // 官方桌面端三段式（2026-11 WorkBuddy 5.8.3 日志实证）：
        //   user-agent: WorkBuddy/{v} WorkBuddy/{v} CLI/{cli}
        // CLI 段自 issue #312 起跟随客户端 bundle 实际版本（不再硬编码）
        format!("WorkBuddy/{v} WorkBuddy/{v} CLI/{cli}", v = v, cli = cli)
    }
}

/// 定位本机客户端 exe（口径同 commands::env app_locate：settings 自定义路径
/// → 默认路径候选 → 注册表卸载键兜底；process 探测对指纹场景无意义不复制）
fn locate_client_exe(global_region: bool) -> Option<String> {
    let app = if global_region { "workbuddy_ai" } else { "workbuddy" };
    let exe_names = versioned_exe_names(global_region);
    // 1) settings 自定义路径（用户在设置页手动指定的 exe）
    if let Some(dir) = fingerprint_data_dir() {
        if let Some(p) = crate::commands::env::custom_path_kv(dir, app) {
            // 自定义路径常指向根目录 stub 启动器：优先同安装根 versions\<版本>\ 真实主进程
            return Some(prefer_versioned_exe(p, exe_names));
        }
    }
    // 2) 默认路径候选（版本化布局优先，旧 root 布局兜底）
    if let Some(p) = default_exe_candidates(global_region) {
        return Some(p);
    }
    // 3) 注册表卸载键兜底（同样反推版本化目录，避免拿到根目录 stub）
    crate::commands::env::registry_app_path_for(app)
        .map(|p| prefer_versioned_exe(p, exe_names))
}

/// 版本化布局（stub 启动器 + `versions\<版本>\` 真实主进程）的 exe 名候选
fn versioned_exe_names(global_region: bool) -> &'static [&'static str] {
    if global_region {
        &["WorkBuddyAI-app.exe", "WorkBuddyAI.exe", "WorkBuddy AI.exe"]
    } else {
        &["WorkBuddy-app.exe", "WorkBuddy.exe"]
    }
}

/// 候选 exe → 安装根目录：兼容根目录布局（`<root>\WorkBuddy.exe`）与版本化布局
/// （`<root>\versions\<版本>\WorkBuddy-app.exe` → 上推两级到 `<root>`）。自定义
/// 路径与注册表卸载键通常只给出根目录 stub 启动器，必须反推才能看到版本目录。
fn install_root_of_exe(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    if dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().eq_ignore_ascii_case("versions"))
        .unwrap_or(false)
    {
        return dir.parent().and_then(|p| p.parent()).map(Path::to_path_buf);
    }
    Some(dir.to_path_buf())
}

/// 从单个候选 exe 补全其安装根下 `versions\<版本>\` 的主进程候选（版本降序）。
/// 空列表 = 该安装根无版本化目录（旧版 root 布局或目录不存在），调用方回落原 exe。
fn versioned_siblings_of_exe(exe: &str, exe_names: &[&str]) -> Vec<String> {
    let Some(root) = install_root_of_exe(Path::new(exe)) else {
        return Vec::new();
    };
    versioned_layout_candidates(&[root], exe_names)
}

/// 优先返回同安装根下版本化目录的最新主进程，找不到回退原 exe
fn prefer_versioned_exe(exe: String, exe_names: &[&str]) -> String {
    versioned_siblings_of_exe(&exe, exe_names)
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .unwrap_or(exe)
}

/// 版本化目录主进程枚举（审查修复）：新安装布局（stub 启动器 + versions\<版本>\
/// 主进程）下根目录基座 exe 恒为首装旧版、不被增量更新替换（issue #276 同族
/// 实证）——UA 指纹若仍取根目录基座会持续上报陈旧版本。枚举各安装根 versions\
/// 目录，按版本数字段降序（version_sort_key，0.6.11 > 0.6.9 口径）返回候选。
fn versioned_layout_candidates(install_roots: &[std::path::PathBuf], exe_names: &[&str]) -> Vec<String> {
    let mut out: Vec<(Vec<(u64, u8, String)>, String)> = Vec::new();
    for root in install_roots {
        let Ok(entries) = std::fs::read_dir(root.join("versions")) else {
            continue;
        };
        for v in entries.flatten() {
            let name = v.file_name().to_string_lossy().to_string();
            for exe in exe_names {
                let p = v.path().join(exe);
                if p.is_file() {
                    out.push((
                        crate::switcher::profile::version_sort_key(&name),
                        p.to_string_lossy().to_string(),
                    ));
                }
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.into_iter().map(|(_, p)| p).collect()
}

/// 默认路径候选全量列表（LOCALAPPDATA Programs 布局 + Program Files 系统级安装
/// 兜底）。本机可并存 WorkBuddy/WorkBuddyCN 双安装根，SDK 搜索经
/// [`exe_candidates_all`] 遍历全部候选，不得只试首个命中
fn default_exe_candidates_all(global_region: bool) -> Vec<String> {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    // 新安装布局 versions\<版本>\ 主进程优先（审查修复，防 stub 基座陈旧版本），
    // 根目录基座/stub 依次兜底。安装根覆盖 LOCALAPPDATA 与 Program Files（系统级
    // 安装同样可能是 stub + versions\<版本>\ 布局，不能只扫 LOCALAPPDATA）
    let pf_roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .collect();
    let mut install_roots: Vec<PathBuf> = Vec::new();
    if global_region {
        install_roots.push(PathBuf::from(format!(r"{local}\Programs\WorkBuddyAI")));
        install_roots.push(PathBuf::from(format!(r"{local}\Programs\WorkBuddy")));
        for pf in &pf_roots {
            install_roots.push(pf.join("WorkBuddyAI"));
        }
    } else {
        install_roots.push(PathBuf::from(format!(r"{local}\Programs\WorkBuddy")));
        install_roots.push(PathBuf::from(format!(r"{local}\Programs\WorkBuddyCN")));
        for pf in &pf_roots {
            install_roots.push(pf.join("WorkBuddy"));
        }
    }
    let mut cands = versioned_layout_candidates(&install_roots, versioned_exe_names(global_region));
    if global_region {
        cands.extend([
            format!(r"{}\Programs\WorkBuddyAI\WorkBuddyAI.exe", local),
            format!(r"{}\Programs\WorkBuddyAI\WorkBuddy AI.exe", local),
            format!(r"{}\Programs\WorkBuddy\WorkBuddyAI.exe", local),
        ]);
    } else {
        cands.extend([
            format!(r"{}\Programs\WorkBuddy\WorkBuddy.exe", local),
            // issue #310（2026-12-25 实测 5.13.2）：新安装目录 WorkBuddyCN
            //（stub 启动器 + versions\<版本>\WorkBuddy-app.exe 布局）
            format!(r"{}\Programs\WorkBuddyCN\WorkBuddy.exe", local),
        ]);
    }
    // Program Files 系统级安装兜底
    for pf in ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
    {
        if global_region {
            cands.push(format!(r"{}\WorkBuddyAI\WorkBuddyAI.exe", pf));
        } else {
            cands.push(format!(r"{}\WorkBuddy\WorkBuddy.exe", pf));
        }
    }
    cands
}

/// 全量 exe 候选链（issue #312 批 R12）：settings 自定义路径 → 默认路径候选 →
/// 注册表卸载键兜底——与 [`locate_client_exe`] 同口径。wb_device_token 定位
/// 客户端 bundle（turing-sdk / CLI 版本）必须走此全链：自定义安装与注册表安装
/// 的用户同样需要能取设备令牌，只扫默认路径会让该人群永远回落「缺头」形态
pub(crate) fn exe_candidates_all(global_region: bool) -> Vec<String> {
    let app = if global_region { "workbuddy_ai" } else { "workbuddy" };
    let exe_names = versioned_exe_names(global_region);
    let mut out = Vec::new();
    if let Some(dir) = fingerprint_data_dir() {
        if let Some(p) = crate::commands::env::custom_path_kv(dir, app) {
            out.push(p.clone());
            // 自定义路径若为根目录 stub，补全同安装根 versions\<版本>\ 主进程候选
            out.extend(versioned_siblings_of_exe(&p, exe_names));
        }
    }
    out.extend(default_exe_candidates_all(global_region));
    if let Some(p) = crate::commands::env::registry_app_path_for(app) {
        out.push(p.clone());
        // 注册表 DisplayIcon 同样常指向根目录 stub：补全版本化主进程候选
        out.extend(versioned_siblings_of_exe(&p, exe_names));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

/// 默认路径候选（跨 LOCALAPPDATA / ProgramFiles / 注册表全部命中中，按 PE 版本号最高者
/// 选真实客户端 exe；同版本优先 `versions\<v>\` 主进程而非根目录 stub）。
///
/// 不能按目录顺序取「首个存在」：用户机器可能残留 `LOCALAPPDATA\Programs\WorkBuddy\WorkBuddy.exe`
/// 旧版（如 4.22.16），而新版装在非系统盘（如 `D:\Program Files\WorkBuddy\versions\5.13.2`），
/// 若只扫默认根取首个，会把淘汰旧版版本号写进 UA / X-Client-Version 造成自相矛盾指纹。
fn default_exe_candidates(global_region: bool) -> Option<String> {
    let mut paths = default_exe_candidates_all(global_region);
    let app = if global_region { "workbuddy_ai" } else { "workbuddy" };
    if let Some(reg) = crate::commands::env::registry_app_path_for(app) {
        paths.push(reg);
    }
    // 根目录 stub 全部展开其 versions\<v>\ 主进程加入竞争（覆盖非系统盘安装）
    let stubs: Vec<String> = paths.clone();
    for s in &stubs {
        paths.extend(versioned_siblings_of_exe(s, versioned_exe_names(global_region)));
    }
    let mut seen = std::collections::HashSet::new();
    let entries: Vec<(String, Option<String>)> = paths
        .into_iter()
        .filter(|p| Path::new(p).is_file() && seen.insert(p.clone()))
        .map(|p| {
            let v = crate::pe_version::product_or_file_version(&p);
            (p, v)
        })
        .collect();
    choose_newest_versioned_entry(&entries)
}

/// 纯函数：从 `(exe 路径, PE 版本)` 列表选版本最高项（版本不可读的排最后；同版本优先
/// `versions` 版本目录下的主进程而非根目录 stub）
fn choose_newest_versioned_entry(entries: &[(String, Option<String>)]) -> Option<String> {
    entries
        .iter()
        .max_by_key(|(p, v)| {
            let key = crate::switcher::profile::version_sort_key(
                v.as_deref().unwrap_or("0.0.0"),
            );
            let norm = p.replace('/', "\\").to_ascii_lowercase();
            let in_versions_dir = norm.contains("\\versions\\");
            (key, in_versions_dir)
        })
        .map(|(p, _)| p.clone())
}

#[derive(Debug, Clone, Default)]
pub struct WbCreds {
    /// 工具侧账号 id（wb-xxx，token store 键；预留日志/刷新定位用）
    #[allow(dead_code)]
    pub id: String,
    #[allow(dead_code)]
    pub name: String,
    pub uid: String,
    pub token: String,
    /// token domain 字段（决定区域与 X-Domain）
    pub domain: String,
    /// 企业 id（可空 → X-No-Enterprise-Id: 1）
    pub enterprise_id: String,
    /// Global 区：domain 含 `.workbuddy.ai`（F-36 域名路由 §5.2）
    pub global_region: bool,
    /// 账号级独立出口代理（P4 防风控，11140 事故批）：None/空 = 直连。
    /// 对话/生图/刷 RT 全部走同一出口——「号的全部请求同出口」纪律，防同
    /// 服务器出口多账号被成批风控（workbuddy2api-panel 按号固定出口同款语义）
    pub proxy_url: Option<String>,
}

impl WbCreds {
    pub fn chat_base(&self) -> &'static str {
        if self.global_region {
            WB_CHAT_HOST_GLOBAL
        } else {
            WB_CHAT_HOST_CN
        }
    }
}

/// WB SSE Agent：连接 10s / 写 30s / 空闲读 300s
/// （ureq 2.12 未启用 proxy-from-env，直连，不会回环到本网关端口）
pub fn wb_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_read(Duration::from_secs(300))
        .timeout_write(Duration::from_secs(30))
        .timeout_connect(Duration::from_secs(10))
        .max_idle_connections(20)
        .max_idle_connections_per_host(20)
        .build()
}

/// 账号级出站代理错误标记（11140 事故批 P1「代理失败不罚号」）：分类侧
/// （mod.rs classify_error）按此标记判 ErrKind::None——出口传输问题非账号
/// 质量问题，换号不冷却不计失败（对齐 workbuddy2api-panel BlockedError 语义）
pub const EGRESS_PROXY_FAIL_TAG: &str = "出站代理不可用";

/// WB SSE Agent（按账号出站代理，11140 事故批 P0）：超时参数与 [`wb_agent`]
/// 完全一致；proxy_url None/空 = 直连。代理 URL 解析失败返回 Err（调用方按
/// 出站代理错误上抛，不静默回退直连——回退直连会让「配了代理的账号」突然
/// 换出口，正是要避免的风控面）。
pub fn wb_agent_with_proxy(proxy_url: Option<&str>) -> Result<ureq::Agent, String> {
    let builder = ureq::AgentBuilder::new()
        .timeout_read(Duration::from_secs(300))
        .timeout_write(Duration::from_secs(30))
        .timeout_connect(Duration::from_secs(10))
        .max_idle_connections(20)
        .max_idle_connections_per_host(20);
    let p = proxy_url.map(str::trim).filter(|s| !s.is_empty());
    match p {
        None => Ok(builder.build()),
        Some(url) => {
            let proxy = ureq::Proxy::new(url).map_err(|e| {
                format!(
                    "{EGRESS_PROXY_FAIL_TAG}（配置无效 {}）: {e}",
                    crate::tasks::sanitize_proxy_url_for_log(url)
                )
            })?;
            Ok(builder.proxy(proxy).build())
        }
    }
}

/// 构建对话请求头（返回 (header, value) 列表便于断言与复用）
///
/// 两个区域的请求形态不同，必须分开处理（2026-12 实测）：
/// - **CN 区**：对齐官方 WorkBuddy 桌面端 chat 请求形态——
///   host `https://www.workbuddy.cn/v2/chat/completions`，UA
///   `WorkBuddy/{ver} WorkBuddy/{ver} CLI/{cli}`（CLI 段自 issue #312 起从客户端
///   bundle 解析实际版本），头集合
///   `authorization / user-agent / x-domain / x-product / x-request-id / x-user-id`
///   （外加 content-type/accept），以及 `x-device-token`（官方 5.13.2 起必发，
///   仅在本机客户端 turing-sdk 取得真实令牌时附带，见 [`wb_device_token`]）。
///   仍不得多带官方不发的 `X-IDE-*`/`X-Machine-ID`/`X-Session-ID`/`Origin`/
///   `Referer` 等头——旧注释「CN 绝不发 X-Device-Token」基于 5.8.3 形态，已被
///   2026-12 的 5.13.2 抓包推翻（workbuddy-to-dsh Discussions #42）：缺失该头
///   恰是「先放行一次、随后整条会话吊销（401/12153 revoked）」的风控面（issue #312）。
/// - **Global 区（buddy-ai）**：沿用既有头集合（`workbuddy.ai` 网关另有一套校验，
///   如 `X-Conversation-*` 三头、`X-IDE-*` 身份头等）。
pub fn build_chat_headers(c: &WbCreds) -> Vec<(&'static str, String)> {
    // CN 区设备令牌：官方 5.13.2 起必发；获取失败回落 None = 不附带（既有形态，
    // 零行为回归）。仅 CN 区取数——Global 区头集合不消费该令牌，避免无谓触发
    // Node 子进程取数（同步取数首请求最长约 19s：15s 看门狗 + 2×2s 汇合窗口）。
    // 测试经 build_chat_headers_with 注入确定值断言
    let device_token = (!c.global_region)
        .then(crate::api_server::wb_device_token::current_token)
        .flatten();
    build_chat_headers_with(c, device_token.as_deref())
}

/// 可注入设备令牌的构建主体（测试用）；`device_token` 仅 CN 区消费
pub(crate) fn build_chat_headers_with(
    c: &WbCreds,
    device_token: Option<&str>,
) -> Vec<(&'static str, String)> {
    let fp = wb_client_fingerprint(c.global_region);
    let mut h: Vec<(&'static str, String)> = Vec::new();

    if !c.global_region {
        // ===== CN 区：对齐官方 WorkBuddy 桌面端 5.13.2 真机 chat（47 头夹具口径）=====
        // 真机 chat 走 openai-node SDK（axios）+ ModelProvider，**不发** X-Requested-With
        // （5.9.x 曾发，5.13.x 已移除）、Origin/Referer、X-Machine-ID；accept 为
        // `application/json` 而非 `text/event-stream`。
        h.push(("content-type", "application/json".into()));
        h.push(("accept", "application/json".into()));
        h.push(("user-agent", fp.ua.clone()));
        h.push(("authorization", format!("Bearer {}", c.token)));
        h.push(("x-domain", "www.workbuddy.cn".into()));
        h.push(("x-product", "SaaS".into()));
        if !c.uid.is_empty() {
            h.push(("x-user-id", c.uid.clone()));
        }
        h.push(("x-ide-type", "WorkBuddy".into()));
        h.push(("x-ide-name", "WorkBuddy".into()));
        h.push(("x-ide-version", fp.version.clone()));
        h.push(("x-client-version", fp.version.clone()));
        h.push(("x-client-platform", "windows".into()));
        h.push(("x-client-product", "WorkBuddy".into()));
        h.push(("x-private-data", "false".into()));
        if !c.uid.is_empty() {
            use base64::Engine;
            let uin = serde_json::json!({"uin": c.uid, "token_source": "bearer"}).to_string();
            h.push(("x-auth-method", "bearer".into()));
            h.push((
                "x-userinfo",
                base64::engine::general_purpose::STANDARD.encode(uin.as_bytes()),
            ));
        }
        h.push(("x-agent-purpose", "conversation".into()));
        h.push(("x-agent-intent", "craft".into()));
        h.push(("x-agent-runtime", "local-agent".into()));
        h.push(("x-agent-type", "main".into()));
        h.push(("x-agent-core", "agent-cli".into()));
        h.push(("x-feature-module", "local-task".into()));
        // openai-node SDK 自报的 stainless 运行时指纹（5.13.2 真机值）
        h.push(("x-stainless-arch", "x64".into()));
        h.push(("x-stainless-lang", "js".into()));
        h.push(("x-stainless-os", "Windows".into()));
        h.push(("x-stainless-package-version", "7.39.0".into()));
        h.push(("x-stainless-retry-count", "0".into()));
        h.push(("x-stainless-runtime", "node".into()));
        h.push(("x-stainless-runtime-version", "v22.21.1".into()));
        if let Some(tok) = device_token {
            h.push(("x-device-token", tok.to_string()));
        }
        debug_assert!(
            !h.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-refresh-token")),
            "红线：chat 请求禁止携带 X-Refresh-Token"
        );
        return h;
    }

    // ===== Global 区（buddy-ai）：既有头集合 =====
    let base = c.chat_base();
    let referer = format!("{}{}", base, WB_CHAT_PATH);
    h.extend([
        ("content-type", "application/json".to_string()),
        ("accept", "text/event-stream".to_string()),
        ("user-agent", fp.ua.clone()),
        ("origin", base.to_string()),
        ("referer", referer),
        ("X-Requested-With", "XMLHttpRequest".to_string()),
        ("Authorization", format!("Bearer {}", c.token)),
        (
            if c.uid.is_empty() { "X-No-User-Id" } else { "X-User-Id" },
            if c.uid.is_empty() { "1".to_string() } else { c.uid.clone() },
        ),
        (
            if c.enterprise_id.is_empty() { "X-No-Enterprise-Id" } else { "X-Enterprise-Id" },
            if c.enterprise_id.is_empty() { "1".to_string() } else { c.enterprise_id.clone() },
        ),
        (
            if c.domain.is_empty() { "X-No-Department-Info" } else { "X-Domain" },
            if c.domain.is_empty() { "1".to_string() } else { c.domain.clone() },
        ),
        ("X-Product", "SaaS".to_string()),
        ("X-IDE-Type", "CLI".to_string()),
        ("X-IDE-Name", "CLI".to_string()),
        ("X-IDE-Version", fp.version.clone()),
        ("X-Request-ID", uuid::Uuid::new_v4().simple().to_string()),
    ]);
    if let (Some(mid), Some(sid)) = (
        wb_common::derive_device_fingerprint(&c.uid, "machine"),
        wb_common::derive_device_fingerprint(&c.uid, "session"),
    ) {
        h.push(("X-Machine-ID", mid));
        h.push(("X-Session-ID", sid));
    }
    debug_assert!(
        !h.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-refresh-token")),
        "红线：chat 请求禁止携带 X-Refresh-Token"
    );
    h
}

/// 会话头三件套（dsh-xdpool#58 实证 2026-10-19：国际版网关硬校验，缺任一即
/// 400 11128 "request illegal"；值不校验仅查存在性，官方客户端每个 chat 请求
/// 都带）。X-Conversation-ID 取调用方传入的 conv_id——make_wb_request 收到
/// 的与 prepare 注入请求体的是同一份（调用方作用域现成有，免得此处再全量
/// 反序列化一遍 body），同会话稳定，上游前缀缓存不被打散；空串兜底随机
/// uuid。仅国际版 chat 路径附带（CN 区官方桌面端不发这些头，见 make_wb_request
/// 注释；生图/目录 wb_images/wb_catalog 复用 build_chat_headers，非 chat
/// 网关不校验，不扩散）。
fn conversation_headers(conv_id: &str) -> Vec<(&'static str, String)> {
    let cid = if conv_id.is_empty() {
        uuid::Uuid::new_v4().simple().to_string()
    } else {
        conv_id.to_string()
    };
    vec![
        ("X-Conversation-ID", cid),
        (
            "X-Conversation-Request-ID",
            uuid::Uuid::new_v4().simple().to_string(),
        ),
        (
            "X-Conversation-Message-ID",
            uuid::Uuid::new_v4().simple().to_string(),
        ),
    ]
}

/// 生成 UUIDv7 的 16 字节（前 6 字节 epoch 毫秒，版本 7 + RFC 变体位）：
/// 官方会话/消息 ID 为时间有序 UUID（hex 或连字符形态均以 `01a…` 时间前缀开头）
fn uuid_v7_bytes() -> [u8; 16] {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut b: [u8; 16] = uuid::Uuid::new_v4().into_bytes();
    b[0] = ((ms >> 40) & 0xff) as u8;
    b[1] = ((ms >> 32) & 0xff) as u8;
    b[2] = ((ms >> 24) & 0xff) as u8;
    b[3] = ((ms >> 16) & 0xff) as u8;
    b[4] = ((ms >> 8) & 0xff) as u8;
    b[5] = (ms & 0xff) as u8;
    b[6] = (b[6] & 0x0f) | 0x70;
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 由会话键派生稳定 UUIDv7 形态的 X-Conversation-ID（同 conv_id 恒定、36 字符带横线）
fn cn_conversation_id(conv_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let seed = if conv_id.trim().is_empty() {
        hex_lower(&uuid_v7_bytes())
    } else {
        conv_id.trim().to_string()
    };
    let mut b: [u8; 16] = Sha256::digest(format!("wb-cn-conv7:{seed}").as_bytes())[..16]
        .try_into()
        .unwrap_or([0u8; 16]);
    b[6] = (b[6] & 0x0f) | 0x70;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        hex_lower(&b[0..4]),
        hex_lower(&b[4..6]),
        hex_lower(&b[6..8]),
        hex_lower(&b[8..10]),
        hex_lower(&b[10..16])
    )
}

/// CN 5.13.2 真机 chat 会话/链路/追踪头族（official_chat_head.txt 口径）：
/// - X-Request-ID == X-Conversation-Message-ID（32 hex 时间有序，每次调用新值）；
/// - X-Conversation-Request-ID == X-Root-Request-ID（轮级主键）；
/// - X-Trace-ID == X-B3-TraceId，且 ParentSpanId 按会话稳定、SpanId 每请求新值；
/// - baggage 8 成员与上述头值一致（自造不一致或随机拆链属可判别特征）。
fn cn_chat_session_headers(conv_id: &str) -> Vec<(&'static str, String)> {
    use sha2::{Digest, Sha256};
    let cid = cn_conversation_id(conv_id);
    let msg_id = hex_lower(&uuid_v7_bytes());
    let conv_req_id = hex_lower(&uuid_v7_bytes());
    let seed = if conv_id.trim().is_empty() {
        hex_lower(&uuid_v7_bytes())
    } else {
        conv_id.trim().to_string()
    };
    let trace_bytes: [u8; 16] = Sha256::digest(format!("wb-cn-trace:{seed}").as_bytes())[..16]
        .try_into()
        .unwrap_or([1u8; 16]);
    let trace_id = hex_lower(&trace_bytes);
    let span_id = hex_lower(&uuid_v7_bytes()[0..8]);
    let parent_span: [u8; 8] = Sha256::digest(format!("wb-cn-pspan:{seed}").as_bytes())[..8]
        .try_into()
        .unwrap_or([2u8; 8]);
    let parent_span_hex = hex_lower(&parent_span);
    let now_ms = chrono::Local::now().timestamp_millis();
    let baggage = format!(
        "buddyId=,buddyName=,workbuddy.prompt_request_id={trace_id},workbuddy.client_send_time={now_ms},codebuddy.session_id={cid},workbuddy.client_platform=pc,codebuddy.conversation_request_id={conv_req_id},x-agent-intent=craft"
    );
    vec![
        ("X-Conversation-ID", cid),
        ("X-Request-ID", msg_id.clone()),
        ("X-Conversation-Message-ID", msg_id),
        ("X-Conversation-Request-ID", conv_req_id.clone()),
        ("X-Root-Request-ID", conv_req_id),
        ("X-Trace-ID", trace_id.clone()),
        ("X-B3-TraceId", trace_id.clone()),
        ("X-B3-ParentSpanId", parent_span_hex.clone()),
        ("X-B3-SpanId", span_id.clone()),
        ("X-B3-Sampled", "1".into()),
        ("b3", format!("{trace_id}-{span_id}-1-{parent_span_hex}")),
        ("traceparent", format!("00-{trace_id}-{span_id}-01")),
        ("baggage", baggage),
    ]
}

/// chat body ≥1KB 时 gzip 压缩（官方真机 chat body 走 Content-Encoding: gzip）
fn maybe_gzip_cn_body(body: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    if body.len() < 1024 {
        return None;
    }
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(body).ok()?;
    enc.finish().ok()
}

/// 上游请求错误：(HTTP 状态 | 502 传输错误, body 摘要, Retry-After 秒)
pub type UpstreamErr = (u16, String, Option<u64>);

/// 发起 WB 对话请求，返回 SSE 流 reader。conv_id 为调用方 prepare 时注入
/// 请求体的同一份会话 id
pub fn make_wb_request(
    c: &WbCreds,
    conv_id: &str,
    body: &[u8],
) -> Result<Box<dyn Read + Send>, UpstreamErr> {
    let url = format!("{}{}", c.chat_base(), WB_CHAT_PATH);
    // P0（11140 事故批）：按账号出站代理构建 agent——配置无效直接上抛
    // 出站代理错误（不静默回退直连，防出口漂移）
    let agent = wb_agent_with_proxy(c.proxy_url.as_deref())
        .map_err(|e| {
            crate::fs_utils::log_upstream_response_detail("wb_chat", 502, &e);
            (502u16, e, None)
        })?;
    let mut req = agent.post(&url);
    let headers = build_chat_headers(c);
    // 诊断摘要（不含敏感值）：失败路径落 app.log，用于核对设备令牌/UA/代理态头
    // 是否实际送达，以及上游 www-authenticate 给出的吊销原因。
    let header_diag = headers
        .iter()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            if lower == "authorization" {
                "authorization=<redacted>".to_string()
            } else if lower == "x-device-token" {
                format!("x-device-token=<len {}>", v.len())
            } else if lower == "user-agent" {
                format!("user-agent={v}")
            } else {
                format!("{k}=<len {}>", v.len())
            }
        })
        .collect::<Vec<_>>()
        .join("; ");
    for (k, v) in &headers {
        req = req.set(*k, v);
    }
    // CN 区追加完整会话/trace/baggage 头族；Global 区维持既有会话三头
    let session_headers = if c.global_region {
        conversation_headers(conv_id)
    } else {
        cn_chat_session_headers(conv_id)
    };
    for (k, v) in session_headers {
        req = req.set(k, &v);
    }
    if !c.global_region {
        if let Some(gz) = maybe_gzip_cn_body(body) {
            req = req.set("Content-Encoding", "gzip");
            return send_chat_body(req, &gz, &header_diag, c.chat_base(), c.proxy_url.as_deref());
        }
    }
    send_chat_body(req, body, &header_diag, c.chat_base(), c.proxy_url.as_deref())
}

fn send_chat_body(
    req: ureq::Request,
    body: &[u8],
    header_diag: &str,
    chat_base: &str,
    proxy_url: Option<&str>,
) -> Result<Box<dyn Read + Send>, UpstreamErr> {
    match req.send_bytes(body) {
        Ok(r) => Ok(Box::new(r.into_reader())),
        Err(ureq::Error::Status(code, resp)) => {
            let retry_after = resp
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok());
            let www_auth = resp
                .header("www-authenticate")
                .map(str::to_string)
                .unwrap_or_default();
            if let Some(dir) = fp_data_dir() {
                fs_utils::app_log(
                    dir,
                    &format!(
                        "[wb_chat-diag] HTTP {code} www-authenticate=[{}] headers=[{header_diag}]",
                        fs_utils::sanitize_upstream_body_for_log(&www_auth)
                    ),
                );
            }
            // 响应体读取失败须带错误标记（对齐 qoder_upstream 红线#7 同款修复）：
            // 吞为空串会让错误分类无特征可判，排障信息全失
            let body_text = resp
                .into_string()
                .unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            // 需求（2026-12-24）：非正确处理返回的响应详细信息落 app.log
            crate::fs_utils::log_upstream_response_detail("wb_chat", code, &body_text);
            Err((code, body_text, retry_after))
        }
        Err(e) => {
            let s = format!("{}", e);
            // P1（11140 事故批）：账号配置了出站代理时，连接期失败优先按
            // 「代理不可用」归因（带 EGRESS_PROXY_FAIL_TAG 标记，分类侧据此
            // 判 ErrKind::None 换号不罚号）；DNS/TLS 文案仍在代理不可达形态下
            // 保留原语义（代理返回什么就报什么）
            let detail = if proxy_url.is_some() {
                format!(
                    "{EGRESS_PROXY_FAIL_TAG}（{}）: {e}",
                    crate::tasks::sanitize_proxy_url_for_log(proxy_url.unwrap_or_default())
                )
            } else if s.contains("dns") || s.contains("resolve") || s.contains("name resolution") {
                format!("DNS解析失败（{}），请检查网络: {}", chat_base, e)
            } else if s.contains("timed out") || s.contains("timeout") {
                format!("连接超时（{} 10秒内未响应）: {}", chat_base, e)
            } else if s.contains("tls") || s.contains("certificate") || s.contains("ssl") {
                format!("TLS证书验证失败: {}", e)
            } else {
                format!("传输错误: {}", e)
            };
            crate::fs_utils::log_upstream_response_detail("wb_chat", 502, &detail);
            Err((502, detail, None))
        }
    }
}

/// 可中断行源：基于转发线程 + channel receiver 的行迭代器，额外提供带超时的
/// 取行（next_timeout）。供 sse.rs 流式转换循环在「上游停滞」期间周期性醒来
/// 检查客户端断连（sender.is_closed()），避免僵尸流死等上游下一行
/// （最长 300s 读超时）才退出、期间一直占用账号并发槽。
pub struct InterruptibleLines {
    rx: std::sync::mpsc::Receiver<std::io::Result<String>>,
    /// 首行（from_reader 首字窗口内产出；Iterator/next_timeout 下优先取出）
    pending: Option<String>,
    /// 首个读错误（issue #158 报错A，P2-1）：转发线程上抛的 io::Error 此前
    /// 被 next_timeout/Iterator::next 折叠为 EOF，长流被上游 h2 RST_STREAM
    /// 掐断时静默伪装成正常完成、完全不可观测。此处留存错误本体供 sse 层
    /// 经 take_read_error 取出识别（行为不变：对外仍折叠为 EOF）
    last_read_error: Option<std::io::Error>,
}

impl InterruptibleLines {
    /// reader → 可中断行源：首行以 FIRST_BYTE_TIMEOUT 超时等待（F-34 首字
    /// 超时 → 故障转移），Err(()) = 首字超时/首行前出错。后续行无超时
    /// （正常流式出包不受限）；转发线程 detach（受 Agent 300s 读超时兜底
    /// 自然退出，不无限泄漏）。
    pub fn from_reader<R: Read + Send + 'static>(reader: R) -> Result<Self, ()> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(RELAY_CHANNEL_CAP);
        relay_lines(reader, tx);
        // 首字（可为空行/注释行，均视为"已开始产出"）
        match rx.recv_timeout(FIRST_BYTE_TIMEOUT) {
            Ok(Ok(first)) => Ok(Self {
                rx,
                pending: Some(first),
                last_read_error: None,
            }),
            _ => Err(()),
        }
    }

    /// 任意行迭代器 → 可中断行源（转发线程桥接；测试与内存切分形态复用）
    pub fn from_iterator(inner: Box<dyn Iterator<Item = String> + Send>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        std::thread::spawn(move || {
            for line in inner {
                if tx.send(Ok(line)).is_err() {
                    break;
                }
            }
        });
        Self { rx, pending: None, last_read_error: None }
    }

    /// 取出留存的首个读错误（issue #158 报错A，P2-1）：仅捕获一次，取出后
    /// 置 None。sse 层在 EOF 兜底处调用，按传输掐断特征识别上抛哨兵
    pub fn take_read_error(&mut self) -> Option<std::io::Error> {
        self.last_read_error.take()
    }

    /// 带超时取行：
    /// - Ok(Some(line))：取到一行
    /// - Ok(None)：流结束（读错误折叠为 EOF；转发线程退出等同 EOF，与既有语义一致）
    /// - Err(())：dur 窗口内无行（上游停滞，非 EOF）。调用方可借此检查
    ///   客户端断连（sender.is_closed()）后继续等待
    pub fn next_timeout(&mut self, dur: Duration) -> Result<Option<String>, ()> {
        if let Some(line) = self.pending.take() {
            return Ok(Some(line));
        }
        match self.rx.recv_timeout(dur) {
            Ok(Ok(line)) => Ok(Some(line)),
            Ok(Err(e)) => {
                // 读错误留存供 take_read_error 取出（issue #158 报错A），
                // 对外语义不变：仍折叠为 EOF
                if self.last_read_error.is_none() {
                    self.last_read_error = Some(e);
                }
                Ok(None)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(None),
        }
    }
}

impl Iterator for InterruptibleLines {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        if let Some(line) = self.pending.take() {
            return Some(line);
        }
        match self.rx.recv() {
            Ok(Ok(line)) => Some(line),
            Ok(Err(e)) => {
                // 读错误留存供 take_read_error 取出（issue #158 报错A），
                // 对外语义不变：仍折叠为 EOF
                if self.last_read_error.is_none() {
                    self.last_read_error = Some(e);
                }
                None
            }
            Err(_) => None, // 转发线程退出 = EOF
        }
    }
}

/// 行迭代封装：首行以 FIRST_BYTE_TIMEOUT 超时等待（F-34 首字超时 → 故障转移），
/// 后续行无超时（正常流式出包不受限）。
///
/// 实现：转发线程 + channel。首字超时返回 Err；转发线程 detach（受 Agent
/// 300s 读超时兜底自然退出，不无限泄漏）。
pub fn lines_with_first_byte_timeout<R: Read + Send + 'static>(
    reader: R,
) -> Result<Box<dyn Iterator<Item = String> + Send>, ()> {
    Ok(Box::new(InterruptibleLines::from_reader(reader)?))
}

// ==================== 读错误共享槽（issue #158 P2-2）====================

/// 读错误共享槽：relay 线程的 io::Error 需要跨所有权边界读取时使用——
/// 行源被再包裹（竞速 `chain_rest` 的 `filter_map(.ok())` 折叠 /
/// `Box<dyn Iterator>` 擦拭 `InterruptibleLines` 类型 / QoderTranslate 桥接）
/// 后，`InterruptibleLines::last_read_error` 随所有权下沉不可达。共享槽让
/// 错误在折叠点留存，最终消费方（wb_sse / 路由层）在 EOF 兜底处取出上抛
/// 传输掐断哨兵。槽存 Display 文本（io::Error 不可 Clone，消费方只做特征
/// 识别与日志，不需要错误本体）。
pub type ReadErrSlot = std::sync::Arc<std::sync::Mutex<Option<String>>>;

/// 新建空读错误槽
pub fn new_read_err_slot() -> ReadErrSlot {
    std::sync::Arc::new(std::sync::Mutex::new(None))
}

/// 取出留存的首个读错误文本（仅捕获一次，取出后置 None）
pub fn take_read_error_slot(slot: &ReadErrSlot) -> Option<String> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// 首字失败分类（issue #213 P3-3 审查修复）：
/// - `Timeout` = 首字窗口（FIRST_BYTE_TIMEOUT）耗尽、上游零字节——慢通道/慢请求
///   形态，非账号侧故障（wb 流式 TTFT 降级只认此形态）；
/// - `Dead` = 首行前 IO 错误 / EOF（连接即败）——账号侧故障信号，调用方应按
///   Server 错误冷却。
///
/// 语义基线：改动前所有 Err(()) 形态一律被调用方按故障冷却；本分类只把
/// 「真超时」从故障桶里拆出来供降级分流，Dead 形态保持原冷却行为不变。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstByteFail {
    /// 首字窗口耗尽（上游零字节）：慢，但不是坏
    Timeout,
    /// 首行前 IO 错误 / EOF：连接即败，账号侧故障
    Dead,
}

/// 带 读错误槽 的首字超时行封装：与 `lines_with_first_byte_timeout` 等价，
/// 额外把后续行的读错误写入共享槽（供被 Box 擦拭类型的行源跨层读取）。
/// 首字窗口内的读错误/EOF 返回 [`FirstByteFail::Dead`]，窗口耗尽返回
/// [`FirstByteFail::Timeout`]（故障转移语义与 from_reader 一致）
pub fn lines_with_first_byte_timeout_tracked<R: Read + Send + 'static>(
    reader: R,
    read_slot: ReadErrSlot,
) -> Result<Box<dyn Iterator<Item = String> + Send>, FirstByteFail> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(RELAY_CHANNEL_CAP);
    relay_lines(reader, tx);
    match rx.recv_timeout(FIRST_BYTE_TIMEOUT) {
        Ok(Ok(first)) => Ok(chain_rest(first, rx, read_slot)),
        Ok(Err(_)) => Err(FirstByteFail::Dead),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(FirstByteFail::Timeout),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(FirstByteFail::Dead),
    }
}

/// 同 lines_with_first_byte_timeout，但返回可中断行源：sse.rs 流式转换
/// 需要在上游停滞期间周期性检查客户端断连（next_timeout + sender.is_closed）
pub fn lines_with_first_byte_timeout_interruptible<R: Read + Send + 'static>(
    reader: R,
) -> Result<InterruptibleLines, ()> {
    InterruptibleLines::from_reader(reader)
}

/// relay 行通道容量（2026-12 审查 B1）：有界 sync_channel 让转发线程在上游
/// TCP 读上自然背压——此前无界 channel 在客户端停滞消费时可把整条响应缓冲
/// 进内存（上界=单响应字节数，EOF 自退非无限泄漏）；接收端 Drop 后 send 返回
/// Err，「send 失败即退」处理不变
const RELAY_CHANNEL_CAP: usize = 64;

/// reader → channel 行转发线程（首字超时/竞速共用）。通道有界（容量
/// RELAY_CHANNEL_CAP），客户端停滞消费时在上游 TCP 读上自然背压
///
/// 读错误（对端 FIN 后 read 恒 Err、h2 RST_STREAM 等）转发一次后立即退出：
/// 不 break 则对恒错误 reader 全速空转（Err → send → Err → …），若下游
/// 消费者吞掉 Err（如 `filter_map(.ok())`）即形成双线程死循环、CPU 恒烧
/// 不自愈（issue #164）。转发一次保证错误仍达折叠点（read_slot /
/// last_read_error），随后 reader 随线程退出 Drop——CLOSE-WAIT fd 同步关闭。
/// 消费者侧（InterruptibleLines / chain_rest）本就把 Err 折叠为 EOF，
/// 转发线程退出 → Disconnected → 消费者自然收尾，语义不变。
fn relay_lines<R: Read + Send + 'static>(
    reader: R,
    tx: std::sync::mpsc::SyncSender<std::io::Result<String>>,
) {
    std::thread::spawn(move || {
        let br = BufReader::new(reader);
        for line in br.lines() {
            let midstream_err = line.is_err();
            if tx.send(line).is_err() {
                break;
            }
            if midstream_err {
                break;
            }
        }
    });
}

/// 首行 + 剩余行组装为行迭代器（竞速对冲路径使用：胜者 receiver 直接折叠）。
/// 胜者行源后续行携带的读错误（h2 RST_STREAM 等传输层掐断）写入共享槽——
/// `filter_map(.ok())` 折叠处是错误本体的最后可见点，此处不留存则彻底丢失、
/// 掐断长流被伪装成正常完成（issue #158 P2-2）
fn chain_rest(
    first: String,
    rx: std::sync::mpsc::Receiver<std::io::Result<String>>,
    read_slot: ReadErrSlot,
) -> Box<dyn Iterator<Item = String> + Send> {
    Box::new(std::iter::once(first).chain(rx.into_iter().scan(
        false,
        move |ended, r| {
            if *ended {
                return None; // 已 EOF：不再拉取底层（rx 随链 Drop → relay 退出）
            }
            match r {
                Ok(line) => Some(line),
                Err(e) => {
                    {
                        let mut slot = read_slot.lock().unwrap_or_else(|p| p.into_inner());
                        if slot.is_none() {
                            *slot = Some(e.to_string());
                        }
                    }
                    *ended = true; // 对外语义不变：读错误折叠为 EOF，且立即终止拉取
                    None
                }
            }
        },
    ))) as Box<dyn Iterator<Item = String> + Send>
}

// ==================== F-76③ 慢请求竞速对冲 ====================

/// 首字竞速结果（F-76③）。泛型 `T` 为对冲侧上下文（wb_route 传入计数租约
/// HedgeLease）：未触发/双败路径在本函数内 Drop（计数自动释放，无泄漏），
/// Ok 路径随结果移交调用方，由调用方在竞速结束后释放（settle_hedge）
pub struct RaceOutcome<T> {
    /// 竞速胜者的行迭代器（含首行）
    pub lines: Box<dyn Iterator<Item = String> + Send>,
    /// 对冲是否接管（true = lines 来自对冲请求；false = 主请求胜出或未触发）
    pub takeover: bool,
    /// 对冲侧上下文：触发过对冲时 Some，未触发为 None
    pub hedge: Option<T>,
    /// 审查修复（L2）：主请求侧已死（EOF/IO 错误/超窗，败于竞速）——接管成功
    /// 时主侧败者无失败痕迹，调用方据此补记错误/冷却，账单可解释
    pub primary_failed: bool,
    /// 审查修复（L2）：对冲请求侧已死（EOF/IO 错误/超窗，败于竞速）——
    /// 主胜成功时对冲侧败者同理补记
    pub hedge_failed: bool,
    /// 胜者行源的读错误共享槽（issue #158 P2-2）：胜者流中途被掐断（h2 RST
    /// 等）时错误本体留存于此，调用方在 EOF 兜底处取出上抛传输掐断哨兵；
    /// 败者侧槽随竞速 Drop（败者死亡已由 primary_failed/hedge_failed 记账）
    pub read_slot: ReadErrSlot,
}

/// 慢请求竞速对冲（F-76③，P2C 调度理念的请求级延伸）：
///
/// 主请求首字节超过 `hedge_delay_ms` 未到 → 调 `spawn_backup` 取第二账号发起对冲
/// 请求，先出首字者胜、另一侧 reader 被 Drop（连接关闭，被取消一侧不计 usage）。
/// 主请求仍受原 FIRST_BYTE_TIMEOUT 约束（从发起计），对冲请求自带完整首字窗口。
///
/// `hedge_delay_ms` 收敛到 [1s, 8s]：保证首字超时（10s）前留出竞速窗口，
/// 过小会对亚秒抖动误触发，过大则永远轮不到对冲。
///
/// 计数配对保证（F-77）：`spawn_backup` 返回的 `T`（计数租约）在所有退出路径
/// 恰好释放一次——未触发/无对冲账号（闭包返回 None，租约由闭包自释放）、
/// 双败 Err（本函数 Drop）、竞速胜出（移交调用方）
pub fn lines_with_first_byte_hedged<T>(
    primary: Box<dyn Read + Send>,
    hedge_delay_ms: u64,
    mut spawn_backup: impl FnMut() -> Option<(Box<dyn Read + Send>, T)>,
) -> Result<RaceOutcome<T>, FirstByteFail> {
    use std::sync::mpsc::{Receiver, TryRecvError};
    use std::time::Instant;

    const POLL: Duration = Duration::from_millis(20);
    let hedge_delay = Duration::from_millis(hedge_delay_ms.clamp(1000, 8000));
    let started = Instant::now();
    let (tx1, rx1) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(RELAY_CHANNEL_CAP);
    relay_lines(primary, tx1);
    // 主/对冲两侧各自持一个读错误槽：胜者槽随 RaceOutcome 带出，败者槽
    // 随竞速 Drop（败者死亡已由 primary_failed/hedge_failed 记账，不缺观测）
    let slot1 = new_read_err_slot();
    let slot2 = new_read_err_slot();

    // 主侧失败模式留痕（issue #213 P3-3 审查修复）：Err 分类按主侧失败形态——
    // IO/EOF（连接即败）= Dead，首字窗口耗尽 = Timeout。对冲侧形态不参与分类
    //（对冲败者已由 primary_failed/hedge_failed 标记，调用方 settlement 补记）
    let mut primary_dead_by_io = false;
    // 阶段一：对冲窗口内主请求先出首字 → 未触发对冲，与原首字超时语义一致
    match rx1.recv_timeout(hedge_delay) {
        Ok(Ok(first)) => {
            return Ok(RaceOutcome {
                lines: chain_rest(first, rx1, slot1.clone()),
                takeover: false,
                hedge: None,
                primary_failed: false,
                hedge_failed: false,
                read_slot: slot1,
            })
        }
        // 主请求窗口内即失败（EOF/IO 错误）或窗口耗尽 → 进入对冲路径
        Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            primary_dead_by_io = true;
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
    }

    let Some((backup, hedge)) = spawn_backup() else {
        // 无可用对冲账号（含对冲建连失败，租约已由闭包 Drop 释放）：
        // 退回纯首字超时（剩余窗口）
        let deadline = started + FIRST_BYTE_TIMEOUT;
        return match rx1.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(first)) => Ok(RaceOutcome {
                lines: chain_rest(first, rx1, slot1.clone()),
                takeover: false,
                hedge: None,
                primary_failed: false,
                hedge_failed: false,
                read_slot: slot1,
            }),
            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(FirstByteFail::Dead)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(FirstByteFail::Timeout),
        };
    };
    let (tx2, rx2) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(RELAY_CHANNEL_CAP);
    relay_lines(backup, tx2);

    // 阶段二：竞速。主请求维持原 10s 上限（started+FIRST_BYTE_TIMEOUT），
    // 对冲请求自带完整 10s 首字窗口；20ms 轮询合并两个 std channel（无 select
    // 原语，轮询开销可忽略）。任一侧 EOF/出错标记 dead；双 dead → Err
    //（hedge 租约随局部变量 Drop 释放——修复双败路径计数泄漏）。
    let primary_deadline = started + FIRST_BYTE_TIMEOUT;
    let hedge_deadline = Instant::now() + FIRST_BYTE_TIMEOUT;
    let mut primary_dead = false;
    let mut hedge_dead = false;
    loop {
        let now = Instant::now();
        if !primary_dead {
            if now >= primary_deadline {
                primary_dead = true; // 超原首字上限：不再考虑主请求
            } else {
                match rx1.try_recv() {
                    Ok(Ok(line)) => {
                        return Ok(RaceOutcome {
                            lines: chain_rest(line, rx1, slot1.clone()),
                            takeover: false,
                            hedge: Some(hedge),
                            primary_failed: false,
                            // 审查修复（L2）：对冲侧已死（EOF/IO/超窗）而主胜出——
                            // 对冲败者带标记返回，由 settle_hedge 补记错误
                            hedge_failed: hedge_dead,
                            read_slot: slot1,
                        })
                    }
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                        primary_dead = true;
                        primary_dead_by_io = true;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
        }
        if !hedge_dead {
            if now >= hedge_deadline {
                hedge_dead = true;
            } else {
                match rx2.try_recv() {
                    Ok(Ok(line)) => {
                        return Ok(RaceOutcome {
                            lines: chain_rest(line, rx2, slot2.clone()),
                            takeover: true,
                            hedge: Some(hedge),
                            // 审查修复（L2）：主侧已死（EOF/IO/超窗）而对冲接管——
                            // 主败者带标记返回，由 settle_hedge 补记错误
                            primary_failed: primary_dead,
                            hedge_failed: false,
                            read_slot: slot2,
                        })
                    }
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => hedge_dead = true,
                    Err(TryRecvError::Empty) => {}
                }
            }
        }
        if primary_dead && hedge_dead {
            // 双败：Err 按主侧失败形态分类（IO/EOF=Dead，窗口耗尽=Timeout）
            return Err(if primary_dead_by_io {
                FirstByteFail::Dead
            } else {
                FirstByteFail::Timeout
            });
        }
        // 仅剩一侧：退化为阻塞等待该侧剩余窗口
        if primary_dead {
            return wait_single(rx2, hedge_deadline, slot2.clone())
                .map(|lines| RaceOutcome {
                    lines,
                    takeover: true,
                    hedge: Some(hedge),
                    primary_failed: true,
                    hedge_failed: false,
                    read_slot: slot2,
                })
                // 主侧已死、对冲侧等待也败：Err 分类仍按主侧形态（调用方对主侧记账）
                .map_err(|_| if primary_dead_by_io {
                    FirstByteFail::Dead
                } else {
                    FirstByteFail::Timeout
                });
        }
        if hedge_dead {
            // 仅剩主请求：成败形态由 wait_single 分类（IO/EOF=Dead、超窗=Timeout）
            return wait_single(rx1, primary_deadline, slot1.clone()).map(|lines| RaceOutcome {
                lines,
                takeover: false,
                hedge: Some(hedge),
                primary_failed: false,
                hedge_failed: true,
                read_slot: slot1,
            });
        }
        std::thread::sleep(POLL);
    }

    fn wait_single(
        rx: Receiver<std::io::Result<String>>,
        deadline: Instant,
        read_slot: ReadErrSlot,
    ) -> Result<Box<dyn Iterator<Item = String> + Send>, FirstByteFail> {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(first)) => Ok(chain_rest(first, rx, read_slot)),
            Ok(Err(_)) => Err(FirstByteFail::Dead),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(FirstByteFail::Timeout),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(FirstByteFail::Dead),
        }
    }
}

// ==================== T2.6 双源 token 保活（网关 401 路径） ====================

/// 忙态哨兵错误：他方进程（GUI/CLI）正在刷新同一账号——区别于真实刷新失败。
/// 调用方（wb_route 401 自愈）应据此本轮换号且不记 401 致命错误（防瞬时忙态被
/// classify_error 误判 SessionDead → disabled 踢出轮转）；对方刷新落库后，下轮
/// 请求经持锁双检/stale 对比直接复用新凭证。
pub const ERR_PEER_REFRESHING: &str = "他方进程正在刷新该账号，本轮跳过";

/// 按账号 id 从账号池表解析出站代理（11140 事故批 P0）：CN 池走 wb_accounts
/// 表，buddy-ai 国际池走 buddy_ai_accounts 表。None/空 = 直连。
/// 读失败回退 None（直连）不阻断刷新链路，但**必须落 app_log 留证**——回退直连
/// 会让「配了代理的账号」本轮刷新出口偏离对话链路（正是本批次要避免的风控面），
/// 无日志则该漂移完全不可见（审查修复）。
fn account_proxy_url(data_dir: &std::path::Path, account_id: &str, intl: bool) -> Option<String> {
    let db = crate::store::db(data_dir);
    let v = if intl {
        crate::store::docs::buddy_ai_pool_load_checked(&db).unwrap_or_else(|e| {
            crate::fs_utils::app_log(
                data_dir,
                &format!("wb 刷新链路解析账号代理读池失败（已回退直连，出口将偏离对话链路）: intl={intl} err={e}"),
            );
            crate::store::docs::buddy_ai_pool_load(&db)
        })
    } else {
        crate::store::docs::wb_pool_load_checked(&db).unwrap_or_else(|e| {
            crate::fs_utils::app_log(
                data_dir,
                &format!("wb 刷新链路解析账号代理读池失败（已回退直连，出口将偏离对话链路）: intl={intl} err={e}"),
            );
            crate::store::docs::wb_pool_load(&db)
        })
    };
    v.get("accounts")?
        .as_array()?
        .iter()
        .find(|a| a.get("id").and_then(serde_json::Value::as_str) == Some(account_id))
        .and_then(|a| a.get("proxy_url").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// 刷新端点 Agent（按账号出站代理）：连接 10s / 总超时 30s，与既有裸 agent
/// 超时一致；代理解析失败回退直连——刷新失败会触发账号禁用链路，配置错误
/// 禁用账号代价过高；出口分歧风险（刷新直连、对话走代理）经 app_log 留证
/// （审查修复：原 eprintln! 在 release 构建 windows_subsystem="windows" 下
/// stderr 不可见，留证意图落空——与 account_proxy_url 读池失败同口径落盘；
/// dev 构建 stderr 同步输出便于调试），配置正确性由 chat 主链路承担
///（make_wb_request 上抛 Err，配置错误在对话路径必然暴露）
fn refresh_agent_with_proxy(proxy_url: Option<&str>, data_dir: &std::path::Path) -> ureq::Agent {
    let builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        None => builder.build(),
        Some(url) => match ureq::Proxy::new(url) {
            Ok(p) => builder.proxy(p).build(),
            Err(e) => {
                // 审查修复 F2：解析失败静默回退直连违反「号的全部请求同出口」，
                // 留告警（URL 脱敏后输出，内嵌 user:pass 不泄）
                let msg = format!(
                    "wb 刷新链路代理 URL 解析失败（已回退直连，出口将偏离对话链路）: {} — {e}",
                    crate::tasks::sanitize_proxy_url_for_log(url)
                );
                eprintln!("{msg}");
                crate::fs_utils::app_log(data_dir, &msg);
                builder.build()
            }
        },
    }
}

/// 网关侧刷新（T2.6）：读 token store → POST refresh → 原子回写工具侧副本。
/// 与 commands::workbuddy::workbuddy_refresh_token 同一端点/红线；此处面向
/// API 网关 401 自动续期（无 Tauri State 依赖，仅 data_dir）。
/// 成功返回新 accessToken；失败返回 Err（调用方按 SwitchKey 换号）。
///
/// C1（审查 H-1）：与 tasks 侧共用每账号刷新锁（refresh_lock_for）+ 跨进程锁
///（cross_refresh_lock，按 data_dir 传参）——网关 401 自愈与 wb-renew/签到/积分
/// 刷新并发同一账号时串行化，防「后落库者覆盖先落库者」（服务端一次性轮换下
/// refresh_token 可能一并丢失被迫重登）。
/// `stale_access`：调用方本次失效的 accessToken，持锁后二次检查——token store
/// 已有他人刷新落库的新值（≠ stale）则直接复用，不发网络请求。
/// 锁序：每账号刷新锁 → 跨进程锁 → WB_TOKEN_STORE_LOCK（与 tasks 侧一致）。
pub fn refresh_access_token(
    data_dir: &std::path::Path,
    account_id: &str,
    stale_access: Option<&str>,
    proxy: Option<&str>,
) -> Result<String, String> {
    // C1 ①：进程内每账号刷新锁串行化；②跨进程命名互斥体（GUI/CLI 双进程）
    let lock = wb_common::refresh_lock_for(account_id);
    let _refresh_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_cross) = wb_common::cross_refresh_lock(data_dir, account_id) else {
        // 他方进程刷新中：返回忙态哨兵错误（调用方换号不禁用），不与真实刷新失败混同
        return Err(ERR_PEER_REFRESHING.to_string());
    };
    // SQLite 化（P4）：死引用修复——原读写 data_dir **根**路径的 workbuddy_token_store.json
    // （正牌在 data/ 子目录，此分叉使网关 401 刷新永远读写错位文件），现统一走 store wb_tokens 表
    // C2（审查）：表锁与 tasks 侧统一为 WB_TOKEN_STORE_LOCK（原独立 TOKEN_STORE_LOCK
    // 废除——两把锁互不相干时同账号读-改-写互相覆盖丢更新）
    let (store_access, refresh, store_uid) = {
        let _guard =
            wb_common::WB_TOKEN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 凭证收敛（P0-1）：secure 回填（DB 占位 + vault 明文内存态）
        let store: serde_json::Value =
            crate::tasks::wb_common::token_store_load_secure(data_dir);
        let rec = store
            .get("tokens")
            .and_then(|t| t.get(account_id))
            .cloned()
            .unwrap_or_default();
        let access = rec
            .get("access_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let refresh = rec
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("该账号无 refreshToken（不可刷新，需重新登录）")?
            .to_string();
        let uid = rec
            .get("uid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        (access, refresh, uid)
    };
    // C1 持锁二次检查：他人已刷新落库（store access ≠ 调用方失效凭证）→ 直接复用
    if let Some(stale) = stale_access {
        if !store_access.is_empty() && store_access != stale {
            return Ok(store_access);
        }
    }

    // 红线：X-Refresh-Token 仅出现在 refresh 端点
    // P0（11140 事故批）：刷新流量走账号出站代理——「号的全部请求同出口」
    let mut req = refresh_agent_with_proxy(proxy, data_dir).post(WB_REFRESH_URL);
    for (k, v) in wb_common::cn_refresh_headers(&store_uid, &store_access, &refresh) {
        req = req.set(&k, &v);
    }
    let resp = req.send_string("{}");
    let body: serde_json::Value = match resp {
        // 传输层故障如实上抛：unwrap_or_default 会把解码失败落 Value::Null，
        // 最终误报「刷新响应中无 accessToken」伪装成凭证缺失，误导用户重新登录
        Ok(r) => r
            .into_json()
            .map_err(|e| format!("刷新响应读取失败: {e}"))?,
        Err(ureq::Error::Status(code, r)) => {
            // issue #118：读错误响应体透传上游 error/error_description，便于区分会话失效与账号封禁
            let msg = wb_common::refresh_fail_msg(
                code,
                r,
                &format!("刷新失败（HTTP {code}）：refresh token 可能已失效，需重新登录"),
            );
            // P2（issue #312）：提交的 RT 指纹落盘——RT 轮换挤兑诊断锚点（不落明文）
            fs_utils::app_log(
                data_dir,
                &format!(
                    "wb: 账号 {account_id} 网关刷新被拒（HTTP {code}），提交 RT fp={}——若刚轮换即失效，排查官方桌面端/他机/其他工具同号登录",
                    wb_common::rt_fp12(&refresh)
                ),
            );
            return Err(msg);
        }
        Err(e) => return Err(format!("刷新请求失败: {e}")),
    };
    let dig_str = |v: &serde_json::Value, keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| v.get(k).and_then(|x| x.as_str())).map(str::to_string)
    };
    let new_access = dig_str(&body, &["accessToken", "data", "accessToken"])
        .or_else(|| {
            body.get("data")
                .map(|d| dig_str(d, &["accessToken"]))
                .unwrap_or(None)
        })
        .ok_or("刷新响应中无 accessToken")?;
    let new_refresh = dig_str(&body, &["refreshToken"]).or_else(|| {
        body.get("data")
            .map(|d| dig_str(d, &["refreshToken"]))
            .unwrap_or(None)
    });
    // 审查修复（第五/六轮收敛）：expires_in_secs 过滤 0/负值/数字串漂移——
    // 负值算出过去时刻 exp_ms 覆盖旧有效值，网关过期判定恒过期每轮必刷
    let expires_in = body
        .pointer("/expiresIn")
        .or_else(|| body.pointer("/data/expiresIn"))
        .and_then(crate::tasks::wb_common::expires_in_secs);
    let refresh_expires_in = body
        .pointer("/refreshExpiresIn")
        .or_else(|| body.pointer("/data/refreshExpiresIn"))
        .and_then(crate::tasks::wb_common::expires_in_secs);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    // 原子回写工具侧副本（F-10 双源谁新用谁：expiresAtMs 更晚者胜出）：
    // 锁内重读最新 store 再合并写回（网络段已释放表锁），并发刷新不丢他账号更新
    {
        let _guard =
            wb_common::WB_TOKEN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = {
            // 凭证收敛（P0-1）：secure 回填（vault 明文内存态参与 merge）
            let store: serde_json::Value =
                crate::tasks::wb_common::token_store_load_secure(data_dir);
            store
                .get("tokens")
                .and_then(|t| t.get(account_id))
                .cloned()
                .unwrap_or(serde_json::json!({}))
        };
        if let Some(rm) = r.as_object_mut() {
            rm.insert("access_token".into(), serde_json::json!(new_access));
            if let Some(nr) = &new_refresh {
                if !nr.is_empty() {
                    rm.insert("refresh_token".into(), serde_json::json!(nr));
                }
            }
            if let Some(s) = expires_in {
                rm.insert("expires_at_ms".into(), serde_json::json!(now_ms + s * 1000));
            }
            if let Some(s) = refresh_expires_in {
                rm.insert("refresh_expires_at_ms".into(), serde_json::json!(now_ms + s * 1000));
            }
            rm.insert("last_refresh_ms".into(), serde_json::json!(now_ms));
            rm.insert("updated_at".into(), serde_json::json!(fs_utils::now_iso()));
        }
        // 凭证收敛（P0-1）：secure upsert（敏感字段进 vault、DB 占位）。
        // 审查修复（M10）：回写失败原实现仅日志并照常返回新 token——刷新端点可能
        // 一次性轮换 refresh_token，新 rt 只存在于本函数局部变量，返回 Ok 即随栈帧
        // 永久丢失：下一轮 401 用 store 里的旧 rt 刷新必然失败，账号被迫重新登录。
        // 修复：先退避重试消化 vault/DB 瞬时故障；重试耗尽后按 rt 是否被轮换分流——
        // 已轮换 → 上抛 Err（调用方换号/禁用是正确语义，该账号下次刷新注定失败）；
        // 未轮换 → 仅丢 access 更新，下轮 401 重新刷新即可自愈，维持仅日志（原场景）
        let mut upsert_err: Option<String> = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(200 * attempt as u64));
            }
            match crate::tasks::wb_common::token_store_upsert_secure(data_dir, account_id, &r) {
                Ok(()) => {
                    upsert_err = None;
                    break;
                }
                Err(e) => upsert_err = Some(e),
            }
        }
        if let Some(e) = upsert_err {
            let rt_rotated = new_refresh
                .as_deref()
                .is_some_and(|nr| !nr.is_empty() && nr != refresh);
            let msg = format!("wb 网关刷新回写失败（重试 3 次后）: {e}");
            if rt_rotated {
                // P2（issue #312）：fatal 分支同样落 fp——「已轮换且无法持久化」恰是
                // 最需要挤兑诊断锚点的场景，原实现先 return，锁块末尾的轮换日志
                // 在此路径不可达（审查修复）
                let fatal = format!(
                    "{msg}；refresh token 已被服务端轮换且无法持久化（fp {}→{}），账号需重新登录",
                    wb_common::rt_fp12(&refresh),
                    wb_common::rt_fp12(new_refresh.as_deref().unwrap_or(""))
                );
                fs_utils::app_log(data_dir, &fatal);
                return Err(fatal);
            }
            fs_utils::app_log(data_dir, &msg);
        }
        // P2（issue #312）：RT 轮换指纹序列落盘——挤兑诊断锚点（他方持有旧 RT
        // 刷新会整族吊销；对照本序列可判定 RT 是否被非本工具一方轮换，不落明文）
        if new_refresh.as_deref().is_some_and(|nr| !nr.is_empty() && nr != refresh) {
            fs_utils::app_log(
                data_dir,
                &format!(
                    "wb: 账号 {account_id} 网关刷新成功，RT 已轮换 fp {}→{}",
                    wb_common::rt_fp12(&refresh),
                    wb_common::rt_fp12(new_refresh.as_deref().unwrap_or(""))
                ),
            );
        }
    }
    Ok(new_access)
}

/// 池感知续期入口（审查 H1 修复）：CN 池走 [`refresh_access_token`]（wb_tokens 表 +
/// CN 刷新端点），buddy-ai 国际池走 buddy_ai_tokens 表 + workbuddy.ai 刷新端点。
/// 原实现 wb_route 三处执行路径统一调 CN 版：buddy-ai 账号 401 时查 wb_tokens
/// 必然无凭证（同 token 双池导入时更会用国内侧 rt 打 CN 端点——跨池凭证串扰），
/// 刷新永不成功 → 账号被错误冷却/禁用
pub fn refresh_access_token_for(
    data_dir: &std::path::Path,
    account_id: &str,
    stale_access: Option<&str>,
    intl: bool,
) -> Result<String, String> {
    // P0（11140 事故批）：刷新流量与对话同出口——按账号解析池表 proxy_url
    let proxy = account_proxy_url(data_dir, account_id, intl);
    if intl {
        refresh_access_token_intl(data_dir, account_id, stale_access, proxy.as_deref())
    } else {
        refresh_access_token(data_dir, account_id, stale_access, proxy.as_deref())
    }
}

/// buddy-ai（国际池）网关 401 续期：镜像 [`refresh_access_token`] 的锁序与二次检查，
/// 表（buddy_ai_tokens + buddy-ai vault ns）/ 端点 / UA 全部国际档。
/// 回写为合并式（保留 rec 其他字段——`last_daily_chat` 打卡幂等戳 / uid 兜底不得抹除）
fn refresh_access_token_intl(
    data_dir: &std::path::Path,
    account_id: &str,
    stale_access: Option<&str>,
    proxy: Option<&str>,
) -> Result<String, String> {
    use crate::tasks::wb_common::{buddy_ai_token_store_load, buddy_ai_token_store_upsert};
    // 与 CN 版同款：进程内每账号刷新锁 → 跨进程命名互斥体（GUI/CLI 双进程）
    let lock = wb_common::refresh_lock_for(account_id);
    let _refresh_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_cross) =
        crate::tasks::qoder_common::CrossProcLock::try_acquire_ns(data_dir, "buddy-ai", account_id, 5000).0
    else {
        return Err(ERR_PEER_REFRESHING.to_string());
    };
    let (store_access, refresh) = {
        let rec = buddy_ai_token_store_load(data_dir)
            .get("tokens")
            .and_then(|t| t.get(account_id))
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let access = rec
            .get("access_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let refresh = rec
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("该账号无 refreshToken（不可刷新，需重新登录）")?
            .to_string();
        (access, refresh)
    };
    // 持锁二次检查：他人已刷新落库（store access ≠ 调用方失效凭证）→ 直接复用
    if let Some(stale) = stale_access {
        if !store_access.is_empty() && store_access != stale {
            return Ok(store_access);
        }
    }
    // 红线：X-Refresh-Token 仅出现在 refresh 端点；国际端点经 region_refresh_url 解析
    // P0（11140 事故批）：刷新流量走账号出站代理（与对话同出口）
    let resp = refresh_agent_with_proxy(proxy, data_dir)
        .post(wb_common::region_refresh_url(wb_common::REGION_GLOBAL.chat_base))
        .set("Authorization", "Bearer")
        .set("User-Agent", wb_common::REGION_GLOBAL.ua)
        .set("X-Refresh-Token", &refresh)
        .set("X-Auth-Refresh-Source", "workbuddy")
        .set("Content-Type", "application/json")
        .send_string("{}");
    let body: serde_json::Value = match resp {
        // intl 版对齐 CN 版：传输层故障如实上抛，不伪装「刷新响应中无 accessToken」
        Ok(r) => r
            .into_json()
            .map_err(|e| format!("刷新响应读取失败: {e}"))?,
        Err(ureq::Error::Status(code, r)) => {
            // issue #118：读错误响应体透传上游 error/error_description，便于区分会话失效与账号封禁
            let msg = wb_common::refresh_fail_msg(
                code,
                r,
                &format!("刷新失败（HTTP {code}）：refresh token 可能已失效，需重新登录"),
            );
            // P2（issue #312）：提交的 RT 指纹落盘（同 CN 版挤兑诊断口径）
            fs_utils::app_log(
                data_dir,
                &format!(
                    "buddy-ai: 账号 {account_id} 网关刷新被拒（HTTP {code}），提交 RT fp={}",
                    wb_common::rt_fp12(&refresh)
                ),
            );
            return Err(msg);
        }
        Err(e) => return Err(format!("刷新请求失败: {e}")),
    };
    let dig_str = |v: &serde_json::Value, keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| v.get(k).and_then(|x| x.as_str())).map(str::to_string)
    };
    let new_access = dig_str(&body, &["accessToken"]).or_else(|| {
        body.get("data")
            .and_then(|d| dig_str(d, &["accessToken"]))
    }).ok_or("刷新响应中无 accessToken")?;
    let new_refresh = dig_str(&body, &["refreshToken"]).or_else(|| {
        body.get("data").and_then(|d| dig_str(d, &["refreshToken"]))
    });
    // 审查修复（第五/六轮收敛）：expires_in_secs 过滤 0/负值/数字串漂移（口径同 CN 版）
    let expires_in = body
        .pointer("/expiresIn")
        .or_else(|| body.pointer("/data/expiresIn"))
        .and_then(crate::tasks::wb_common::expires_in_secs);
    let refresh_expires_in = body
        .pointer("/refreshExpiresIn")
        .or_else(|| body.pointer("/data/refreshExpiresIn"))
        .and_then(crate::tasks::wb_common::expires_in_secs);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    // 合并写回：锁外重读最新 store，在其上更新四键（并发刷新/打卡幂等戳互不覆盖），
    // rt 轮换响应缺失时保留旧值
    {
        let mut r = buddy_ai_token_store_load(data_dir)
            .get("tokens")
            .and_then(|t| t.get(account_id))
            .cloned()
            .unwrap_or(serde_json::json!({}));
        if let Some(rm) = r.as_object_mut() {
            rm.insert("access_token".into(), serde_json::json!(new_access));
            if let Some(nr) = &new_refresh {
                if !nr.is_empty() {
                    rm.insert("refresh_token".into(), serde_json::json!(nr));
                }
            }
            if let Some(s) = expires_in {
                rm.insert("expires_at_ms".into(), serde_json::json!(now_ms + s * 1000));
            }
            if let Some(s) = refresh_expires_in {
                rm.insert("refresh_expires_at_ms".into(), serde_json::json!(now_ms + s * 1000));
            }
            rm.insert("last_refresh_ms".into(), serde_json::json!(now_ms));
            rm.insert("updated_at".into(), serde_json::json!(fs_utils::now_iso()));
        }
        // secure upsert（敏感字段进 buddy-ai vault 命名空间、DB 占位）。
        // 审查修复（M10）：同 CN 版——回写失败不能仅日志后照常返回新 token，
        // rt 被服务端轮换且未落盘时新 rt 随栈帧丢失、账号被迫重登；先退避重试，
        // 重试耗尽后按 rt 是否轮换分流（已轮换上抛 Err，未轮换仅日志可自愈）
        let mut upsert_err: Option<String> = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(200 * attempt as u64));
            }
            match buddy_ai_token_store_upsert(data_dir, account_id, &r) {
                Ok(()) => {
                    upsert_err = None;
                    break;
                }
                Err(e) => upsert_err = Some(e),
            }
        }
        if let Some(e) = upsert_err {
            let rt_rotated = new_refresh
                .as_deref()
                .is_some_and(|nr| !nr.is_empty() && nr != refresh);
            let msg = format!("buddy-ai 网关刷新回写失败（重试 3 次后）: {e}");
            if rt_rotated {
                // P2（issue #312）：fatal 分支同样落 fp——「已轮换且无法持久化」恰是
                // 最需要挤兑诊断锚点的场景，原实现先 return，锁块末尾的轮换日志
                // 在此路径不可达（审查修复）
                let fatal = format!(
                    "{msg}；refresh token 已被服务端轮换且无法持久化（fp {}→{}），账号需重新登录",
                    wb_common::rt_fp12(&refresh),
                    wb_common::rt_fp12(new_refresh.as_deref().unwrap_or(""))
                );
                fs_utils::app_log(data_dir, &fatal);
                return Err(fatal);
            }
            fs_utils::app_log(data_dir, &msg);
        }
        // P2（issue #312）：RT 轮换指纹序列落盘（同 CN 版挤兑诊断口径）
        if new_refresh.as_deref().is_some_and(|nr| !nr.is_empty() && nr != refresh) {
            fs_utils::app_log(
                data_dir,
                &format!(
                    "buddy-ai: 账号 {account_id} 网关刷新成功，RT 已轮换 fp {}→{}",
                    wb_common::rt_fp12(&refresh),
                    wb_common::rt_fp12(new_refresh.as_deref().unwrap_or(""))
                ),
            );
        }
    }
    Ok(new_access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn creds(global: bool, uid: &str, eid: &str, domain: &str) -> WbCreds {
        WbCreds {
            id: "wb-test".into(),
            uid: uid.into(),
            name: "测试".into(),
            token: "tk".into(),
            domain: domain.into(),
            enterprise_id: eid.into(),
            global_region: global,
            proxy_url: None,
        }
    }

    /// 11140 事故批 P0：按账号出站代理 agent 构建——None/空 = 直连、有效 URL
    /// 可构建、不支持 scheme 返回 Err 且携带不罚号标记 + 凭证脱敏（user:pass
    /// 不泄）。注意 ureq 对 host 解析宽松（空格主机名也接受）——配置了坏主机
    /// 的真实失败发生在连接期，走 make_wb_request 的 EGRESS_PROXY_FAIL_TAG
    /// 错误路径（P1 分类不罚号）
    #[test]
    fn wb_agent_with_proxy_semantics() {
        assert!(wb_agent_with_proxy(None).is_ok());
        assert!(wb_agent_with_proxy(Some("   ")).is_ok());
        assert!(wb_agent_with_proxy(Some("http://127.0.0.1:7890")).is_ok());
        let err = wb_agent_with_proxy(Some("ftp://proxy.example.com")).unwrap_err();
        assert!(err.contains(EGRESS_PROXY_FAIL_TAG), "{err}");
        let err =
            wb_agent_with_proxy(Some("ftp://alice:s3cret@proxy.example.com")).unwrap_err();
        assert!(err.contains(EGRESS_PROXY_FAIL_TAG), "{err}");
        assert!(!err.contains("alice") && !err.contains("s3cret"), "{err}");
    }

    #[test]
    fn headers_origin_referer_follow_region() {
        // CN 区：对齐官方桌面端（无 origin/referer，仅精简头集合）
        let cn = build_chat_headers(&creds(false, "u", "", ""));
        let has = |h: &[(&str, String)], k: &str| h.iter().any(|(hk, _)| hk.eq_ignore_ascii_case(k));
        assert!(!has(&cn, "origin"), "CN 官方桌面端不发 origin");
        assert!(!has(&cn, "referer"), "CN 官方桌面端不发 referer");
        // Global 区保持既有 origin/referer
        let g = build_chat_headers(&creds(true, "u", "", ""));
        let base = |h: &[(&str, String)], k: &str| {
            h.iter().find(|(hk, _)| hk.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone()).unwrap()
        };
        assert_eq!(base(&g, "origin"), "https://www.workbuddy.ai");
    }

    /// CN 区 chat 头必须对齐官方 WorkBuddy 桌面端（2026-12 实测）：
    /// `authorization / user-agent / x-domain / x-product / x-request-id / x-user-id`
    /// + content-type/accept；且绝不能带官方不发的指纹头（会被判非真实客户端）。
    #[test]
    fn cn_headers_match_official_desktop_shape() {
        let h = build_chat_headers(&creds(false, "fe60f27f-8db8-4e6b-a01f-915a680937f6", "", "www.workbuddy.cn"));
        let get = |k: &str| {
            h.iter().find(|(hk, _)| hk.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone())
        };
        assert_eq!(get("x-user-id").as_deref(), Some("fe60f27f-8db8-4e6b-a01f-915a680937f6"));
        assert_eq!(get("x-domain").as_deref(), Some("www.workbuddy.cn"));
        assert_eq!(get("x-product").as_deref(), Some("SaaS"));
        assert_eq!(get("accept").as_deref(), Some("application/json"));
        assert!(get("user-agent").unwrap().starts_with("WorkBuddy/"));
        assert!(get("user-agent").unwrap().contains("CLI/"));
        // 官方 5.13.2 真机身份/代理态/SDK 头
        assert_eq!(get("x-ide-type").as_deref(), Some("WorkBuddy"));
        assert_eq!(get("x-ide-name").as_deref(), Some("WorkBuddy"));
        assert!(get("x-ide-version").is_some());
        assert_eq!(get("x-client-platform").as_deref(), Some("windows"));
        assert_eq!(get("x-client-product").as_deref(), Some("WorkBuddy"));
        assert_eq!(get("x-private-data").as_deref(), Some("false"));
        assert_eq!(get("x-auth-method").as_deref(), Some("bearer"));
        assert!(get("x-userinfo").is_some());
        assert_eq!(get("x-agent-purpose").as_deref(), Some("conversation"));
        assert_eq!(get("x-agent-intent").as_deref(), Some("craft"));
        assert_eq!(get("x-agent-runtime").as_deref(), Some("local-agent"));
        assert_eq!(get("x-agent-type").as_deref(), Some("main"));
        assert_eq!(get("x-agent-core").as_deref(), Some("agent-cli"));
        assert_eq!(get("x-feature-module").as_deref(), Some("local-task"));
        assert_eq!(get("x-stainless-lang").as_deref(), Some("js"));
        assert_eq!(get("x-stainless-package-version").as_deref(), Some("7.39.0"));
        // 5.13.x 真机 chat 已不发 X-Requested-With
        assert!(get("x-requested-with").is_none());
        // 非官方/伪造指纹头不得出现
        for k in ["x-machine-id", "x-session-id", "origin", "referer"] {
            assert!(get(k).is_none(), "CN chat 不应携带 {k}");
        }
        // 红线：绝不带 refresh token
        assert!(get("x-refresh-token").is_none());
        // 官方 chat host
        let wc = creds(false, "u", "", "www.workbuddy.cn");
        assert_eq!(wc.chat_base(), "https://www.workbuddy.cn");
    }

    /// issue #312 P1-1：CN 区取得设备令牌时附带 x-device-token；Global 区不受影响
    #[test]
    fn cn_headers_attach_device_token_when_available() {
        let c = creds(false, "u", "", "www.workbuddy.cn");
        let h = build_chat_headers_with(&c, Some("v3:test-token"));
        let get = |k: &str| {
            h.iter().find(|(hk, _)| hk.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone())
        };
        assert_eq!(get("x-device-token").as_deref(), Some("v3:test-token"));
        // Global 区不附带（设备校验仅 CN 档实证）
        let g = build_chat_headers_with(&creds(true, "u", "", ""), Some("v3:test-token"));
        assert!(!g.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-device-token")));
        // None = 不附带（turing-sdk 不可用回落既有形态）
        let none = build_chat_headers_with(&c, None);
        assert!(!none.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-device-token")));
    }

    #[test]
    fn headers_no_placeholders_when_missing() {
        // Global 区（buddy-ai）仍走既有占位/指纹形态（CN 区已改官方精简头，见 cn_headers_match_official_desktop_shape）
        let h = build_chat_headers(&creds(true, "", "", ""));
        let get = |k: &str| {
            h.iter().find(|(hk, _)| hk.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone())
        };
        // 铁律 2：缺省字段显式 X-No-* 占位
        assert_eq!(get("X-No-User-Id").as_deref(), Some("1"));
        assert!(get("X-User-Id").is_none());
        assert_eq!(get("X-No-Enterprise-Id").as_deref(), Some("1"));
        assert_eq!(get("X-No-Department-Info").as_deref(), Some("1"));
        // 指纹缺失即不带（uid 为空不伪造，issue #48）
        assert!(get("X-Machine-ID").is_none());
        assert!(get("X-Session-ID").is_none());
        // 完整字段时走正头
        let h = build_chat_headers(&creds(true, "u1", "e1", "d1"));
        let get = |k: &str| {
            h.iter().find(|(hk, _)| hk.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone())
        };
        assert_eq!(get("X-User-Id").as_deref(), Some("u1"));
        assert_eq!(get("X-Enterprise-Id").as_deref(), Some("e1"));
        assert_eq!(get("X-Domain").as_deref(), Some("d1"));
        assert_eq!(get("X-Product").as_deref(), Some("SaaS"));
        // UA 指纹（issue #123）：与动态解析器输出自洽（解析成功 = 真实客户端
        // 版本；解析失败 = 回落常量），不再断言硬编码 WB_UA
        let fp = wb_client_fingerprint(true);
        assert_eq!(get("user-agent").as_deref(), Some(fp.ua.as_str()));
        // CLI 身份指纹（issue #48）：与 UA 版本一致
        assert_eq!(get("X-IDE-Type").as_deref(), Some("CLI"));
        assert_eq!(get("X-IDE-Name").as_deref(), Some("CLI"));
        assert_eq!(get("X-IDE-Version").as_deref(), Some(fp.version.as_str()));
        // 设备/会话指纹：32 位 hex、machine ≠ session
        let mid = get("X-Machine-ID").expect("X-Machine-ID 必须存在");
        let sid = get("X-Session-ID").expect("X-Session-ID 必须存在");
        assert_eq!(mid.len(), 32);
        assert!(mid.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(mid, sid);
        assert_ne!(
            mid,
            build_chat_headers(&creds(true, "u2", "", ""))
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("X-Machine-ID"))
                .map(|(_, v)| v.clone())
                .unwrap(),
            "跨账号指纹必须隔离防关联"
        );
    }

    #[test]
    fn fingerprint_ua_template_invariants() {
        // 模板格式不变量（独立字面量断言，防 Intl/CN 模板拼错，issue #123）
        assert_eq!(
            ua_template(false, "5.8.4", "2.161.0"),
            "WorkBuddy/5.8.4 WorkBuddy/5.8.4 CLI/2.161.0"
        );
        assert_eq!(ua_template(true, "5.8.4", "2.161.0"), "WorkBuddy/5.8.4 WorkBuddy AI/5.8.4");
        // issue #312 P1-2：CLI 段跟随客户端 bundle 解析值，不再锁死 2.161.0
        assert_eq!(
            ua_template(false, "5.13.2", "2.185.0"),
            "WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0"
        );
        // 编译期兜底常量与模板一致性：解析失败回落 = CN 模板 + 编译期版本 + CLI 兜底
        assert_eq!(ua_template(false, WB_CLI_VERSION, WB_CLI_FALLBACK), WB_UA);
        // 任意版本：ua 必含版本串（X-IDE-Version 与 UA 一致性的前提）
        for v in ["2.63.2", "5.8.4", "9.9.9"] {
            for g in [false, true] {
                assert!(ua_template(g, v, WB_CLI_FALLBACK).contains(v));
            }
        }
    }

    #[test]
    fn client_version_normalized_to_official_three_segments() {
        // PE ProductVersion 常带四段 `.0`：UA 必须对齐官方 `WorkBuddy/5.13.2` 形态
        assert_eq!(normalize_client_version("5.13.2.0".into()), "5.13.2");
        assert_eq!(normalize_client_version("5.13.2".into()), "5.13.2");
        assert_eq!(normalize_client_version(" 5.13.2.0 ".into()), "5.13.2");
        // 非四段尾 .0 不动（防误裁）
        assert_eq!(normalize_client_version("5.13.2.1".into()), "5.13.2.1");
        assert_eq!(normalize_client_version("5.13".into()), "5.13");
        assert_eq!(normalize_client_version("".into()), "");
    }

    #[test]
    fn install_root_resolves_versioned_and_root_layouts() {
        // 根目录 stub 布局：父目录即安装根
        assert_eq!(
            install_root_of_exe(Path::new(r"D:\Program Files\WorkBuddy\WorkBuddy.exe")),
            Some(PathBuf::from(r"D:\Program Files\WorkBuddy"))
        );
        // 版本化布局：<root>\versions\<ver>\WorkBuddy-app.exe → 上推两级到 <root>
        assert_eq!(
            install_root_of_exe(Path::new(
                r"D:\Program Files\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe"
            )),
            Some(PathBuf::from(r"D:\Program Files\WorkBuddy"))
        );
        // versions 大小写不敏感
        assert_eq!(
            install_root_of_exe(Path::new(
                r"D:\Program Files\WorkBuddy\Versions\5.13.2\WorkBuddy-app.exe"
            )),
            Some(PathBuf::from(r"D:\Program Files\WorkBuddy"))
        );
    }

    #[test]
    fn versioned_siblings_fill_from_stub_exe() {
        // 回归（2026-12-29）：自定义路径/注册表只给根目录 stub 时，必须补全
        // versions\<版本>\ 真实主进程候选（设备令牌 SDK 只在版本目录内）
        let root = std::env::temp_dir().join(format!(
            "wb_up_ver_siblings_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let v1 = root.join("versions").join("5.13.1");
        let v2 = root.join("versions").join("5.13.2");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(root.join("WorkBuddy.exe"), b"stub").unwrap();
        std::fs::write(v1.join("WorkBuddy-app.exe"), b"v1").unwrap();
        std::fs::write(v2.join("WorkBuddy-app.exe"), b"v2").unwrap();
        let stub = root.join("WorkBuddy.exe").to_string_lossy().to_string();
        let got = versioned_siblings_of_exe(&stub, versioned_exe_names(false));
        assert_eq!(
            got,
            vec![
                v2.join("WorkBuddy-app.exe").to_string_lossy().to_string(),
                v1.join("WorkBuddy-app.exe").to_string_lossy().to_string(),
            ]
        );
        // 传入版本化 exe 自身也按同一安装根枚举（不重复嵌套）
        let ver_exe = v2.join("WorkBuddy-app.exe").to_string_lossy().to_string();
        assert_eq!(versioned_siblings_of_exe(&ver_exe, versioned_exe_names(false)), got);
        // 无 versions 目录的旧布局：返回空，调用方回落原 exe
        let plain = root.join("legacy");
        std::fs::create_dir_all(&plain).unwrap();
        let plain_exe = plain.join("WorkBuddy.exe").to_string_lossy().to_string();
        assert!(versioned_siblings_of_exe(&plain_exe, versioned_exe_names(false)).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fingerprint_wiring_consistent() {
        // 接线不变量：build_chat_headers 的 UA 必须来自动态解析链且区域模板
        // 正确（复刻解析链推断期望分支，防接线回归；模板格式由上一测试锁定）
        let get_ua = |h: &[(&'static str, String)]| {
            h.iter().find(|(k, _)| k.eq_ignore_ascii_case("user-agent")).map(|(_, v)| v.clone()).unwrap()
        };
        // 测试构建下 resolve_cli_version 恒 None → CLI 段回落编译期兜底（确定性）
        let cli = crate::api_server::wb_device_token::resolve_cli_version()
            .unwrap_or_else(|| WB_CLI_FALLBACK.to_string());
        assert_eq!(cli, WB_CLI_FALLBACK);
        for g in [false, true] {
            let expect = match locate_client_exe(g)
                .and_then(|exe| crate::pe_version::product_or_file_version(&exe))
                .map(normalize_client_version)
            {
                Some(v) if !v.is_empty() => ua_template(g, &v, &cli),
                _ => ua_template(g, WB_CLI_VERSION, &cli),
            };
            let h = build_chat_headers(&creds(g, "u", "", ""));
            assert_eq!(get_ua(&h), expect, "区域 {} UA 接线不一致", g);
            let fp = wb_client_fingerprint(g);
            assert_eq!(fp.ua, expect);
            // 版本一致性：UA 内嵌版本 == X-IDE-Version 来源（两分支均成立）
            assert!(expect.contains(&fp.version));
        }
    }

    #[test]
    fn choose_newest_exe_beats_legacy_leftover() {
        let entries = vec![
            (
                r"C:\Users\me\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe".to_string(),
                Some("4.22.16.0".to_string()),
            ),
            (
                r"D:\Program Files\WorkBuddy\WorkBuddy.exe".to_string(),
                Some("5.12.1.0".to_string()),
            ),
            (
                r"D:\Program Files\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe".to_string(),
                Some("5.13.2.0".to_string()),
            ),
        ];
        assert_eq!(
            choose_newest_versioned_entry(&entries).as_deref(),
            Some(r"D:\Program Files\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe")
        );
        // 同版本时优先 versions\<v> 主进程而非根 stub
        let same = vec![
            (r"D:\Program Files\WorkBuddy\WorkBuddy.exe".to_string(), Some("5.13.2.0".to_string())),
            (
                r"D:\Program Files\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe".to_string(),
                Some("5.13.2.0".to_string()),
            ),
        ];
        assert_eq!(
            choose_newest_versioned_entry(&same).as_deref(),
            Some(r"D:\Program Files\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe")
        );
    }

    #[test]
    fn request_id_varies_per_call() {
        // X-Request-ID 每次请求新生成（UUIDv7 simple 32 hex）
        let rid = |h: &[(&'static str, String)]| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("X-Request-ID"))
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let a = rid(&cn_chat_session_headers("conv-x"));
        let b = rid(&cn_chat_session_headers("conv-x"));
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn conversation_headers_stable_per_conversation() {
        // dsh-xdpool#58：调用方 conv_id 稳定透传（同会话上游前缀缓存不打散）；
        // 另两个头每请求随机；空串兜底随机 uuid（32 位小写 hex，与 X-Request-ID 同款）
        let a = conversation_headers("conv-1");
        let b = conversation_headers("conv-1");
        let get = |h: &[(&'static str, String)], k: &str| {
            h.iter().find(|(n, _)| *n == k).unwrap().1.clone()
        };
        assert_eq!(get(&a, "X-Conversation-ID"), "conv-1");
        assert_eq!(get(&b, "X-Conversation-ID"), "conv-1");
        assert_ne!(
            get(&a, "X-Conversation-Request-ID"),
            get(&b, "X-Conversation-Request-ID")
        );
        assert_ne!(
            get(&a, "X-Conversation-Message-ID"),
            get(&b, "X-Conversation-Message-ID")
        );
        let fb = conversation_headers("");
        let id = get(&fb, "X-Conversation-ID");
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn cn_session_headers_and_gzip_consistent() {
        use std::io::Read as _;
        let h = cn_chat_session_headers("conv-test-123");
        let get = |k: &str| h.iter().find(|(hk, _)| *hk == k).map(|(_, v)| v.as_str()).unwrap();
        assert_eq!(get("X-Request-ID"), get("X-Conversation-Message-ID"));
        assert_eq!(get("X-Conversation-Request-ID"), get("X-Root-Request-ID"));
        assert_eq!(get("X-Trace-ID"), get("X-B3-TraceId"));
        let cid = get("X-Conversation-ID");
        assert_eq!(cid.len(), 36);
        assert_eq!(cid, cn_conversation_id("conv-test-123"), "同会话 Conversation-ID 恒定");
        assert!(get("baggage").contains(&format!("codebuddy.session_id={cid}")));
        assert!(get("baggage").contains(&format!("workbuddy.prompt_request_id={}", get("X-Trace-ID"))));
        assert!(get("traceparent").starts_with(&format!("00-{}-", get("X-Trace-ID"))));
        assert!(get("X-Request-ID").chars().all(|c| c.is_ascii_hexdigit()) && get("X-Request-ID").len() == 32);

        // gzip 往返可解；小 body 不压缩
        assert!(maybe_gzip_cn_body(b"{}").is_none());
        let raw = "a".repeat(4096);
        let gz = maybe_gzip_cn_body(raw.as_bytes()).expect("大 body 压缩");
        let mut dec = flate2::read::GzDecoder::new(&gz[..]);
        let mut back = String::new();
        dec.read_to_string(&mut back).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn redline_no_refresh_token_header_in_chat() {
        // 铁律 3：chat 头里绝不出现 X-Refresh-Token
        let c = creds(true, "u", "e", "d");
        let h = build_chat_headers(&c);
        assert!(!h.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-refresh-token")));
        assert!(h.iter().any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v.starts_with("Bearer ")));
    }

    #[test]
    fn refresh_requires_stored_refresh_token() {
        // 空 store → 无 refreshToken → 明确报错（不静默）
        let dir = std::env::temp_dir().join(format!("wb_up_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let r = refresh_access_token(&dir, "wb-none", None, None);
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ==================== F-76③ 竞速对冲 ====================

    /// 首字节延迟后吐出固定文本的 reader（模拟慢上游）
    struct DelayedRead {
        delay: Option<Duration>,
        data: std::io::Cursor<Vec<u8>>,
    }
    impl DelayedRead {
        fn new(delay_ms: u64, text: &str) -> Self {
            Self {
                delay: if delay_ms == 0 { None } else { Some(Duration::from_millis(delay_ms)) },
                data: std::io::Cursor::new(text.as_bytes().to_vec()),
            }
        }
    }
    impl Read for DelayedRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(d) = self.delay.take() {
                std::thread::sleep(d);
            }
            self.data.read(buf)
        }
    }

    fn collect(lines: Box<dyn Iterator<Item = String> + Send>) -> Vec<String> {
        lines.collect()
    }

    // ==================== 读错误共享槽（issue #158 P2-2）====================

    /// 产出一段 SSE 行后抛读错误的 reader（模拟 h2 RST_STREAM 掐断长流）
    struct CutAfterFirstRead {
        n: u8,
    }
    impl Read for CutAfterFirstRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.n == 0 {
                self.n = 1;
                let d = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
                buf[..d.len()].copy_from_slice(d);
                Ok(d.len())
            } else {
                Err(std::io::Error::other("h2 RST_STREAM pushed"))
            }
        }
    }

    #[test]
    fn tracked_lines_record_read_error_into_slot() {
        let slot = new_read_err_slot();
        let lines = lines_with_first_byte_timeout_tracked(CutAfterFirstRead { n: 0 }, slot.clone())
            .expect("首字窗口内应有产出");
        let got: Vec<String> = lines.collect();
        assert!(!got.is_empty(), "掐断前产出的行应保留（折叠 EOF 但内容不丢）");
        let e = take_read_error_slot(&slot).expect("读错误应留存于共享槽");
        assert!(e.contains("RST_STREAM"), "错误本体应留存，实际: {e}");
        assert!(take_read_error_slot(&slot).is_none(), "仅捕获一次，取出后置 None");
    }

    #[test]
    fn tracked_lines_clean_eof_keeps_slot_empty() {
        let slot = new_read_err_slot();
        let lines = lines_with_first_byte_timeout_tracked(
            std::io::Cursor::new(b"data: [DONE]\n".to_vec()),
            slot.clone(),
        )
        .expect("首字窗口内应有产出");
        let got: Vec<String> = lines.collect();
        assert_eq!(got, vec!["data: [DONE]"], "正常完成行不受影响");
        assert!(take_read_error_slot(&slot).is_none(), "正常完成不留读错误");
    }

    /// read 恒 Err 的 reader（issue #164 触发源：对端 FIN 后每次 read 立即
    /// 返回错误，非阻塞、非 EOF，DeadlineStream 兜不住）
    struct AlwaysErrRead;
    impl Read for AlwaysErrRead {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("connection reset by peer"))
        }
    }

    /// 限时等 Disconnected：超时即视为转发线程未退出（死循环回归）。
    /// 返回 (转发行数, 转发错误数)
    fn wait_relay_disconnected(
        rx: &std::sync::mpsc::Receiver<std::io::Result<String>>,
    ) -> (usize, usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (mut lines, mut errs) = (0usize, 0usize);
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(_)) => lines += 1,
                Ok(Err(_)) => errs += 1,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return (lines, errs),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => assert!(
                    std::time::Instant::now() < deadline,
                    "转发线程 5s 内未退出（issue #164 死循环回归）"
                ),
            }
        }
    }

    #[test]
    fn relay_lines_exits_on_persistent_read_error() {
        // issue #164：恒错误 reader 下转发线程必须有限步退出（不 break 则
        // Err → send → Err → … 全速空转，与吞 Err 的消费者互相泵错误）
        let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(RELAY_CHANNEL_CAP);
        relay_lines(AlwaysErrRead, tx);
        let (lines, errs) = wait_relay_disconnected(&rx);
        assert_eq!(lines, 0, "读错误 reader 不应产出行");
        assert_eq!(errs, 1, "读错误应恰好转发一次供下游折叠点留存");
    }

    #[test]
    fn relay_lines_exits_after_midstream_cut() {
        // 流中途掐断（先产出再恒 Err）：错误转发一次后线程退出 →
        // Disconnected，chain_rest / InterruptibleLines 折叠 EOF 自然收尾
        let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(RELAY_CHANNEL_CAP);
        relay_lines(CutAfterFirstRead { n: 0 }, tx);
        let (lines, errs) = wait_relay_disconnected(&rx);
        assert_eq!(lines, 2, "掐断前产出的行应已转发（数据行 + 尾随空行）");
        assert_eq!(errs, 1, "掐断错误应恰好转发一次");
    }

    /// Drop 副作用探针：验证对冲上下文 T 的 RAII 配对契约
    struct DropProbe(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    // ==================== 可中断行源（InterruptibleLines） ====================

    #[test]
    fn interruptible_lines_next_timeout_semantics() {
        // 语义契约：Ok(Some)=行 / Ok(None)=EOF / Err=窗口内停滞（非 EOF）
        let mut src = InterruptibleLines::from_iterator(Box::new(
            ["a", "b"].iter().map(|s| s.to_string()),
        ));
        assert_eq!(src.next_timeout(Duration::from_millis(50)), Ok(Some("a".into())));
        assert_eq!(src.next_timeout(Duration::from_millis(50)), Ok(Some("b".into())));
        assert_eq!(src.next_timeout(Duration::from_millis(50)), Ok(None));
    }

    #[test]
    fn interruptible_lines_timeout_then_line_arrives() {
        // 停滞（窗口内无行，Err）→ 数据到达 → 正常取行；Iterator 语义不受影响
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        let mut src = InterruptibleLines {
            rx,
            pending: None,
            last_read_error: None,
        };
        assert_eq!(src.next_timeout(Duration::from_millis(30)), Err(()));
        tx.send(Ok("late".into())).unwrap();
        assert_eq!(src.next_timeout(Duration::from_millis(500)), Ok(Some("late".into())));
        drop(tx);
        assert_eq!(src.next_timeout(Duration::from_millis(500)), Ok(None));
        // Iterator 兜底语义：EOF 之后 next() 持续 None
        assert_eq!(src.next(), None);
    }

    #[test]
    fn interruptible_lines_read_error_folds_to_eof() {
        // 读错误折叠为 EOF（与 lines_with_first_byte_timeout 既有语义一致）
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        let mut src = InterruptibleLines {
            rx,
            pending: None,
            last_read_error: None,
        };
        tx.send(Err(std::io::Error::other("boom"))).unwrap();
        assert_eq!(src.next_timeout(Duration::from_millis(500)), Ok(None));
        drop(tx); // 释放 sender：否则下方阻塞式 next() 永久等待（recv 无界）
        assert_eq!(src.next(), None);
    }

    #[test]
    fn interruptible_lines_captures_read_error_via_take() {
        // issue #158 P2-1：读错误对外仍折叠为 EOF，但错误本体留存可取——
        // take 一次有值、二次 None（仅捕获首个）；next_timeout 与 Iterator
        // 两条路径均须捕获
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        let mut src = InterruptibleLines {
            rx,
            pending: None,
            last_read_error: None,
        };
        tx.send(Ok("line".into())).unwrap();
        tx.send(Err(std::io::Error::other("http2 stream error RST_STREAM"))).unwrap();
        assert_eq!(src.next_timeout(Duration::from_millis(500)), Ok(Some("line".into())));
        assert_eq!(src.next_timeout(Duration::from_millis(500)), Ok(None)); // 折叠为 EOF
        let e = src.take_read_error().expect("读错误应被捕获");
        assert!(
            crate::api_server::is_transport_cut_text(&e.to_string()),
            "错误文本应命中传输掐断特征: {e}"
        );
        assert!(src.take_read_error().is_none(), "仅捕获首个，取出后置 None");
        // Iterator 路径同样捕获
        let (tx2, rx2) = std::sync::mpsc::channel::<std::io::Result<String>>();
        let mut src2 = InterruptibleLines {
            rx: rx2,
            pending: None,
            last_read_error: None,
        };
        tx2.send(Err(std::io::Error::other("connection reset by peer"))).unwrap();
        drop(tx2);
        assert_eq!(src2.next(), None);
        assert!(src2.take_read_error().is_some(), "Iterator 路径也应捕获");
    }

    #[test]
    fn hedge_not_fired_when_primary_fast() {
        // 主请求亚秒出首字 → 未触发对冲（hedge None），内容完整
        let out: RaceOutcome<&str> = lines_with_first_byte_hedged(
            Box::new(DelayedRead::new(0, "data: a\ndata: b\n")),
            2000,
            || None,
        )
        .unwrap();
        assert!(out.hedge.is_none());
        assert!(!out.takeover);
        assert_eq!(collect(out.lines), vec!["data: a".to_string(), "data: b".to_string()]);
    }

    #[test]
    fn hedge_takeover_when_primary_slow() {
        // 主请求 3s 无首字（>1s 对冲窗口）→ 备份立即出首字 → 对冲接管
        let out: RaceOutcome<&str> = lines_with_first_byte_hedged(
            Box::new(DelayedRead::new(3000, "data: slow\n")),
            1000,
            || Some((Box::new(DelayedRead::new(0, "data: fast\n")), "hedge-uid")),
        )
        .unwrap();
        assert_eq!(out.hedge, Some("hedge-uid"));
        assert!(out.takeover);
        assert_eq!(collect(out.lines), vec!["data: fast".to_string()]);
    }

    #[test]
    fn hedge_lost_when_primary_recovers() {
        // 主请求慢但先于备份出首字（备份 3s、主 1.5s，均在窗口内）→ 主胜出
        let out: RaceOutcome<&str> = lines_with_first_byte_hedged(
            Box::new(DelayedRead::new(1500, "data: primary\n")),
            1000,
            || Some((Box::new(DelayedRead::new(3000, "data: backup\n")), "hedge-uid")),
        )
        .unwrap();
        assert_eq!(out.hedge, Some("hedge-uid"));
        assert!(!out.takeover);
        assert_eq!(collect(out.lines), vec!["data: primary".to_string()]);
    }

    #[test]
    fn hedge_fallback_without_backup() {
        // 无可用对冲账号 → 主请求退回纯首字超时窗口（1.2s < 10s 仍成功）
        let out: RaceOutcome<&str> = lines_with_first_byte_hedged(
            Box::new(DelayedRead::new(1200, "data: solo\n")),
            1000,
            || None,
        )
        .unwrap();
        assert!(out.hedge.is_none());
        assert!(!out.takeover);
        assert_eq!(collect(out.lines), vec!["data: solo".to_string()]);
    }

    #[test]
    fn hedge_err_when_both_eof() {
        // 主/对冲均立即 EOF → 双败 Err（泛型版语义回归）。EOF = 连接即败，
        // 分类为 Dead（非 Timeout）——issue #213 P3-3 审查修复
        let out: Result<RaceOutcome<&str>, FirstByteFail> = lines_with_first_byte_hedged(
            Box::new(std::io::empty()),
            500,
            || Some((Box::new(std::io::empty()), "hedge-uid")),
        );
        assert!(matches!(out, Err(FirstByteFail::Dead)));
    }

    #[test]
    fn tracked_first_line_io_error_classifies_dead() {
        // 首行前 IO 错误（连接即败）→ Dead 分类，非 Timeout——wb 流式 TTFT
        // 降级只认 Timeout，Dead 保持账号冷却语义（issue #213 P3-3 审查修复）
        struct ErrRead;
        impl std::io::Read for ErrRead {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "boom"))
            }
        }
        let slot = new_read_err_slot();
        let out = lines_with_first_byte_timeout_tracked(Box::new(ErrRead), slot);
        assert!(matches!(out, Err(FirstByteFail::Dead)));
    }

    #[test]
    fn hedge_ctx_dropped_on_double_failure() {
        // P0 泄漏修复契约：双败路径对冲上下文必须在函数内 Drop（计数释放恰好一次）
        let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d2 = drops.clone();
        let out: Result<RaceOutcome<DropProbe>, FirstByteFail> = lines_with_first_byte_hedged(
            Box::new(std::io::empty()),
            500,
            move || Some((Box::new(std::io::empty()), DropProbe(d2.clone()))),
        );
        assert!(matches!(out, Err(FirstByteFail::Dead)));
        assert_eq!(
            drops.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "双败路径对冲上下文必须恰好 Drop 一次"
        );
    }

    #[test]
    fn hedge_ctx_transferred_on_win() {
        // P0 泄漏修复契约：竞速胜出时上下文随 RaceOutcome 移交调用方，
        // 调用方 drop 后释放恰好一次（wb_route 在 settle_hedge 落定）
        let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d2 = drops.clone();
        let out = lines_with_first_byte_hedged(
            Box::new(DelayedRead::new(3000, "data: slow\n")),
            1000,
            move || Some((Box::new(DelayedRead::new(0, "data: fast\n")), DropProbe(d2.clone()))),
        )
        .unwrap();
        assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 0, "胜出前上下文仍在途");
        drop(out);
        assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 1, "调用方落定后释放恰好一次");
    }
}
