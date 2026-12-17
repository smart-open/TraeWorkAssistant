// ---------------- 应用自更新（检查 / 下载 / 安装，两步确认制） ----------------
//
// 数据源：GitHub Releases（api.github.com）。资产命名约定（见 scripts/rename_release.mjs）：
//   AI Work 助手_<ver>_x64-setup.exe   ← NSIS 安装包（首选，支持原地升级 + 老版迁移钩子）
//   AI Work 助手_<ver>_x64_zh-CN.msi   ← MSI（仅作手动安装备选；应用内更新不使用，见 pick_asset）
//   AI Work 助手_<ver>_aarch64.dmg     ← macOS 安装镜像（Apple Silicon；人工拖拽安装）
//   AI Work 助手_<ver>_x64.dmg         ← macOS 安装镜像（Intel；updater 按运行时 ARCH 挑选，
//                                         _universal.dmg 命名亦兼容）
//
// 回退数据源（issue #264，TUN 模式更新检查失败）：api.github.com 匿名配额为 60 次/小时/
// 出口 IP，TUN 透明代理场景下「直连」实际从机场共享出口发出，配额被同节点用户共享极易
// 触发 403/429。API 命中限流签名时回退直读不占 API 配额的官方页面：
//   releases/latest（重定向最终 URL 给出最新 tag）→ expanded_assets/<tag>（资产名+直链+大小）
// 资产直链仍同源 github.com，SHA256 校验闸（latest.json 清单 fail-closed 三道闸）不变；
// 另配 ETag 条件请求（304 不计限额）+ 静默轮询随机抖动，把限流概率压到最低。
//
// 流程（下载与安装拆分，UI 两处确认）：
//   update_check       解析最新 release 并与 CARGO_PKG_VERSION 比较；同时解析发布校验清单
//                      latest.json（scripts/rename_release.mjs 生成随 Release 上传）取安装包 SHA256，
//                      清单存在即 fail-closed（缺失/损坏/版本不符均阻止自动更新），无清单回退正文约定行；
//                      两者皆无（存量旧 release）下载步同样 fail-closed 拒绝（H-4 修复：不再跳过校验放行）；
//   update_download    下载资产到临时目录（emit update-download-progress）。完整性三道闸：
//                      ① 拒绝缺失/非法的发布方 SHA256（None 不放行）；② 下载完成与发布方
//                      SHA256 比对（不匹配即删除并报错），通过后落 .sha256 sidecar；
//                      ③ update_run_installer 安装前校验「文件名与资产名绑定 + SHA256 复验」。
//                      返回文件路径由前端确认后再安装；
//   update_run_installer 经 cmd /c start 中转以 /P /UPDATE /R 启动 NSIS 安装器（issue #135）：
//                      /P 被动模式（仅显示进度条）+ /UPDATE 跳过卸载直接覆盖 + /R 安装完成后自动重启应用
//                      （自定义模板 build-assets/installer.nsi 支持上述标志）；中转启动令安装器在应用
//                      退出前即脱离本应用进程树，避免安装器 PREINSTALL 的 taskkill 树杀误伤自身，
//                      随后应用退出。

use serde::Serialize;
use std::io::{Read, Write};
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};

const RELEASES_API: &str =
    "https://api.github.com/repos/smart-open/TraeWorkAssistant/releases?per_page=100";
const RELEASES_PAGE: &str = "https://github.com/smart-open/TraeWorkAssistant/releases";

// A（issue #264，限流回退）相关常量：releases/latest 重定向 + expanded_assets 资产片段页
const RELEASES_LATEST_PAGE: &str =
    "https://github.com/smart-open/TraeWorkAssistant/releases/latest";
const RELEASES_TAG_URL_SEG: &str = "/releases/tag/";
const RELEASES_ASSETS_PAGE_PREFIX: &str =
    "https://github.com/smart-open/TraeWorkAssistant/releases/expanded_assets/";
/// expanded_assets 页内资产链接的 href 相对路径前缀
const RELEASE_DOWNLOAD_PATH: &str = "/smart-open/TraeWorkAssistant/releases/download/";

// 审查修复（M-6，下载 URL 单前缀锚）：download_url 经 IPC 由前端传入，被注入的
// webview 可传攻击者 URL + 自供 sha256 绕过域校验走完三道闸（下载并安装恶意包）。
// 下载地址仅接受官方 GitHub Releases 资产直链前缀，校验单点收口于 update_download
// （update_check 返回的 download_url 来自 GitHub API 受信来源，天然命中前缀；
// 自动更新路径 update_auto_tick 内部走同一函数，无需重复校验）
const RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/smart-open/TraeWorkAssistant/releases/download/";

/// 发布校验清单资产名（scripts/rename_release.mjs 生成，随 Release 上传）：
/// `{ "version": "x.y.z", "assets": { "<资产文件名>": "<sha256hex>" } }`
const MANIFEST_ASSET: &str = "latest.json";

#[derive(Serialize, Clone)]
pub struct UpdateCheckResult {
    pub has_update: bool,
    pub current_version: String,
    pub latest_version: String,
    /// 资产文件名，如 "AI Work 助手_3.0.1_x64-setup.exe"
    pub asset_name: String,
    /// 资产下载直链（browser_download_url）
    pub download_url: String,
    /// 资产字节数
    pub size: u64,
    pub release_page: String,
    /// 发布方提供的安装包 SHA256（优先取发布校验清单 latest.json，回退 release 正文约定行；
    /// 存量旧 release 两者皆无时为 None——update_download 将拒绝下载，fail-closed）
    pub sha256: Option<String>,
    /// 运行平台（F-75 M3-3.3："windows" | "macos"），前端更新引导文案分派用
    pub platform: String,
}

#[derive(Serialize, Clone)]
struct DownloadProgress {
    received: u64,
    total: u64,
    percent: u64,
}

/// 解析 "v3.0.1" / "3.0.1" → (3,0,1)。不合法返回 None。
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let t = s.trim().trim_start_matches(['v', 'V']);
    let mut it = t.split('.');
    let a: u64 = it.next()?.trim().parse().ok()?;
    let b: u64 = it.next()?.trim().parse().ok()?;
    let c: u64 = it.next().unwrap_or("0").trim().parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// 从资产文件名提取版本："AI Work 助手_3.0.1_x64-setup.exe" → (3,0,1)。
/// 规则：取倒数第二个下划线段（倒数第一段是 "x64-setup.exe" / "x64_zh-CN.msi" 的尾部）。
fn version_from_asset(name: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = name.split('_').collect();
    if parts.len() < 2 {
        return None;
    }
    parse_version(parts[parts.len() - 2])
}

fn cmp_version(a: (u64, u64, u64), b: (u64, u64, u64)) -> std::cmp::Ordering {
    a.cmp(&b)
}

/// D1 审查修复：安装包文件名白名单——Windows 路径会被拼入 `cmd /C start` 命令行，
/// 仅放行字母/数字（含 Unicode，中文安装包名合法）/点/下划线/连字符/空格，
/// 拒绝一切 cmd 元字符（& | ^ % < > " ! 等非白名单字符）与控制字符，杜绝命令
/// 注入（防御纵深：file_path 已有 temp 目录归属 + 资产名绑定 + SHA256 三道校验）。
/// 集合与下载侧 ensure_safe_asset_name 严格一致（审查 L4：两侧漂移会造成
/// 「能下载、装不了」的安装包滞留）。
fn is_safe_installer_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '))
}

/// 读当前系统代理（即用户 VPN）为 ureq 可用的代理 URL；未启用或格式异常返回 None。
/// Windows：注册表 ProxyServer 有两种形态："host:port" 或 "http=..;https=..;ftp=.."（按协议区分）。
/// macOS：scutil --proxies（F-75 M2-2.1 接线 platform::proxy_ctl——原直调
/// cfg(windows) 的 get_existing_win_proxy 是 mac 编译阻断点，本行即修复）。
fn system_proxy_url() -> Option<String> {
    let (_, server, _) = crate::platform::proxy_ctl::get_system_proxy()?;
    let server = server.trim();
    if server.is_empty() {
        return None;
    }
    let addr = if server.contains('=') {
        server
            .split(';')
            .find_map(|s| {
                let s = s.trim();
                s.strip_prefix("https=")
                    .or_else(|| s.strip_prefix("http="))
                    .map(|v| v.trim().to_string())
            })
            .unwrap_or_else(|| server.to_string())
    } else {
        server.to_string()
    };
    let url = if addr.contains("://") {
        addr
    } else {
        format!("http://{addr}")
    };
    ureq::Proxy::new(&url).ok().map(|_| url)
}

/// 按优先级构建尝试序列：系统代理（用户 VPN）→ 环境变量代理 → 直连。
/// 每项带标签，用于日志与报错文案；`finish` 为各场景的收尾超时配置。
fn attempt_agents(finish: impl Fn(ureq::AgentBuilder) -> ureq::Agent) -> Vec<(&'static str, ureq::Agent)> {
    let mut out: Vec<(&'static str, ureq::Agent)> = Vec::new();
    if let Some(url) = system_proxy_url() {
        if let Ok(p) = ureq::Proxy::new(&url) {
            out.push(("系统代理", finish(ureq::AgentBuilder::new().proxy(p))));
        }
    }
    let env_proxy = std::env::var("HTTPS_PROXY")
        .or_else(|_| std::env::var("https_proxy"))
        .or_else(|_| std::env::var("HTTP_PROXY"))
        .or_else(|_| std::env::var("http_proxy"))
        .ok();
    if let Some(p) = env_proxy {
        if let Ok(proxy) = ureq::Proxy::new(&p) {
            out.push(("环境变量代理", finish(ureq::AgentBuilder::new().proxy(proxy))));
        }
    }
    // 「直连」通道无需显式禁用代理：项目未启用 ureq 的 proxy-from-env feature，
    // AgentBuilder::new() 默认不读环境变量代理，天然直连
    out.push(("直连", finish(ureq::AgentBuilder::new())));
    out
}

/// 统一的 release 候选（API 与页面回退两条数据源的中间形态）。
struct ReleaseCandidate {
    version: (u64, u64, u64),
    tag: String,
    release_page: String,
    /// API 形态资产：{name, browser_download_url, size}（页面回退路径按同形态构造）
    assets: Vec<serde_json::Value>,
    body: String,
}

/// GitHub API 失败分类：RateLimited = 全部通道均失败且至少一条命中 403/429
/// 匿名限流签名（触发页面回退）；Other = 维持原文案直接上抛。
enum ReleasesErr {
    RateLimited(String),
    Other(String),
}

/// B（issue #264，限流缓解）：API 响应 ETag 进程内缓存——带 If-None-Match 命中
/// 304 时按 GitHub 官方语义不计入匿名限额，使 2h 静默轮询在无新版本时几乎零
/// 配额消耗。缓存 (etag, 原始 JSON)；ETag 语义保证 304 与缓存内容一致（无陈旧
/// 风险），进程内缓存重启后首轮全量请求自然自愈。
static API_ETAG_CACHE: std::sync::Mutex<Option<(String, Vec<serde_json::Value>)>> =
    std::sync::Mutex::new(None);

/// API JSON → 候选列表（draft/prerelease 剔除；版本优先取 tag，不合法回退资产名；
/// 产品线 >= 3.0.0 过滤由调用方统一做）。
fn parse_releases_json(releases: &[serde_json::Value]) -> Vec<ReleaseCandidate> {
    let mut candidates: Vec<ReleaseCandidate> = Vec::new();
    for rel in releases {
        if rel.get("draft").and_then(|v| v.as_bool()).unwrap_or(false)
            || rel.get("prerelease").and_then(|v| v.as_bool()).unwrap_or(false)
        {
            continue;
        }
        let tag = rel
            .get("tag_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let html_url = rel
            .get("html_url")
            .and_then(|v| v.as_str())
            .unwrap_or(RELEASES_PAGE)
            .to_string();
        let body = rel
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let assets = rel
            .get("assets")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // 版本优先取 tag（v3.0.1）；tag 不合法时从资产名推导
        let version = parse_version(&tag)
            .or_else(|| pick_asset(&assets).and_then(|(name, _, _)| version_from_asset(&name)));
        if let Some(v) = version {
            candidates.push(ReleaseCandidate {
                version: v,
                tag,
                release_page: html_url,
                assets,
                body,
            });
        }
    }
    candidates
}

/// A（issue #264）：从 releases/latest 重定向后的最终 URL 提取 tag——
/// "…/releases/tag/v3.9.10" → "v3.9.10"（容忍 query/fragment 尾巴，防御性 URL 解码）。
fn tag_from_latest_url(url: &str) -> Option<String> {
    let idx = url.find(RELEASES_TAG_URL_SEG)?;
    let tag = &url[idx + RELEASES_TAG_URL_SEG.len()..];
    let tag = tag.split(['?', '#']).next().unwrap_or("");
    if tag.is_empty() {
        return None;
    }
    urlencoding::decode(tag).ok().map(|c| c.into_owned())
}

/// A：解析 GitHub 页面的人类可读大小文本 → 字节数（"9.92 MB"、"704 Bytes"、"1.2 GB"）。
/// 取片段中最早出现的单位，避免把后续资产的大小误归当前资产；找不到返回 None
/// （大小仅展示用，实际下载大小以 Content-Length 为准，缺失不影响流程）。
fn parse_human_size(s: &str) -> Option<u64> {
    let units: [(&str, u64); 4] =
        [("Bytes", 1), ("KB", 1024), ("MB", 1024 * 1024), ("GB", 1024 * 1024 * 1024)];
    let mut best: Option<(usize, u64)> = None;
    for (u, mult) in units {
        if let Some(p) = s.find(u) {
            if best.map(|(bp, _)| p < bp).unwrap_or(true) {
                best = Some((p, mult));
            }
        }
    }
    let (p, mult) = best?;
    // 从单位位置向前截取数字段（跳过空格），形如 "9.92 MB" → "9.92"。
    // 字符边界安全回扫（审查 M-1）：rfind 索引 +1 可能落在多字节字符内部导致 panic，
    // 改用 char_indices 逐字符回退。
    let bytes = s[..p].trim_end();
    let mut start = bytes.len();
    for (i, c) in bytes.char_indices().rev() {
        if c.is_ascii_digit() || c == '.' {
            start = i;
        } else {
            break;
        }
    }
    let num = &bytes[start..];
    if !num.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let v: f64 = num.parse().ok()?;
    Some((v * mult as f64) as u64)
}

/// HTML 页面解析出的资产名规范化（审查 B-M4）：href 属性内的文件名是 URL 编码
/// 形态（空格 %20 等），直接透传会让 ensure_safe_asset_name 白名单拒绝 '%'
/// 字符（后续 validate_target 直接失败）；HTML 实体（&amp; 等）同理。先实体
/// 解码再 URL 解码，非法编码序列保持原样视为字面量。独立纯函数便于单测。
fn normalize_html_asset_name(name: &str) -> String {
    let unescaped = html_unescape_entities(name);
    match urlencoding::decode(&unescaped) {
        Ok(s) => s.into_owned(),
        Err(_) => unescaped,
    }
}

/// 最小 HTML 实体解码（仅资产名可能出现的实体；&amp; 最后替换，避免
/// &amp;lt; 之类双重解码出多余字符）
fn html_unescape_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = s.to_string();
    for (ent, ch) in [
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&apos;", '\''),
        ("&#x27;", '\''),
    ] {
        out = out.replace(ent, &ch.to_string());
    }
    out.replace("&amp;", "&")
}

/// A：解析 expanded_assets 页面 HTML → API 形态资产数组（{name, browser_download_url, size}）。
/// 仅收录 <tag> 段下的 releases/download 链接（archive 链接与其他 tag 天然排除），同名去重
/// 取首个；大小取链接后窗口内最近的人类可读文本（缺失落 0）。独立成纯函数便于单测
/// （结构锚定 v3.9.10 实测页面形态）。
fn parse_assets_from_html(html: &str, tag: &str) -> Vec<serde_json::Value> {
    let anchor = format!("{RELEASE_DOWNLOAD_PATH}{tag}/");
    let mut out: Vec<serde_json::Value> = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find(&anchor) {
        let after = &rest[pos + anchor.len()..];
        // 文件名 = 锚点后到最近引号/标签开界符为止（GitHub 资产名重写后不含这些字符）
        let end = match after.find(['"', '\'', '<']) {
            Some(e) => e,
            None => break,
        };
        let name = normalize_html_asset_name(&after[..end]);
        // 大小窗口：get 切片避免 end+1000 落在多字节字符中间 panic（审查 M-1）；
        // 误归仅限病态命名且仅展示用（实际大小以 Content-Length/SHA256 为准）
        let tail = &after[end..];
        let window = tail.get(..1000).unwrap_or(tail);
        let size = parse_human_size(window).unwrap_or(0);
        rest = &after[end..];
        if !name.is_empty()
            && !name.contains('/')
            // 纵深（2026-12 二审 L-3）：与下载入口 ensure_safe_asset_name 白名单同集合，
            // 页面解析层自身也拒 `\` 与控制字符（下游两层白名单兜底，这里补齐自完备）
            && !name.contains('\\')
            && !name.chars().any(|c| c.is_control())
            && out
                .iter()
                .all(|a| a.get("name").and_then(|v| v.as_str()) != Some(name.as_str()))
        {
            // URL 用规范化名重新编码（规范化可能还原出空格等必须编码的字符）
            out.push(serde_json::json!({
                "name": &name,
                "browser_download_url":
                    format!("https://github.com{RELEASE_DOWNLOAD_PATH}{tag}/{}", urlencoding::encode(&name)),
                "size": size,
            }));
        }
    }
    out
}

/// 小文本 GET 的逐通道尝试（系统代理 → 环境变量代理 → 直连），全部失败时聚合
/// 各通道错误（D：不再只留最后一条导致归因丢失）。
fn fetch_text_via_agents(url: &str) -> Result<String, String> {
    let mut errs: Vec<String> = Vec::new();
    for (label, agent) in attempt_agents(|b| {
        b.timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
    }) {
        match agent.get(url).set("User-Agent", "ai-work-assistant-updater").call() {
            Ok(resp) => {
                let mut s = String::new();
                match resp.into_reader().read_to_string(&mut s) {
                    Ok(_) => return Ok(s),
                    Err(e) => errs.push(format!("[{label}] 读取失败: {e}")),
                }
            }
            Err(e) => errs.push(format!("[{label}] {e}")),
        }
    }
    Err(errs.join("；"))
}

/// API 通道（检查是小请求：连接 10s + 整体 20s）：逐通道尝试（系统代理 → 环境变量
/// 代理 → 直连），带 If-None-Match 条件请求（304 命中复用缓存，不计限额）；全部
/// 失败时按限流签名分流，错误聚合全部通道（D）。
fn fetch_releases_api() -> Result<Vec<ReleaseCandidate>, ReleasesErr> {
    let cached_etag: Option<String> = API_ETAG_CACHE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|(e, _)| e.clone()));

    let mut errs: Vec<String> = Vec::new();
    let mut hit_rate_limit = false;
    for (label, agent) in
        attempt_agents(|b| b.timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(20)).build())
    {
        let mut req = agent
            .get(RELEASES_API)
            .set("User-Agent", "ai-work-assistant-updater")
            .set("Accept", "application/vnd.github+json");
        if let Some(etag) = &cached_etag {
            req = req.set("If-None-Match", etag);
        }
        match req.call() {
            Ok(resp) => {
                let etag = resp.header("etag").map(|s| s.to_string());
                match resp.into_json::<Vec<serde_json::Value>>() {
                    Ok(list) => {
                        if let Some(etag) = etag {
                            if let Ok(mut g) = API_ETAG_CACHE.lock() {
                                *g = Some((etag, list.clone()));
                            }
                        }
                        return Ok(parse_releases_json(&list));
                    }
                    Err(e) => errs.push(format!("[{label}] 解析 release 响应失败: {e}")),
                }
            }
            // 304：ETag 命中，官方语义不计入匿名限额——直接复用缓存。
            // 缓存此刻的值要么是本次 etag 对应内容、要么是并发请求刚刷新的更新内容，
            // 两者都可用（审查 L-1：不再按旧 etag 过滤，避免并发覆盖误判缓存丢失）
            Err(ureq::Error::Status(304, _)) => {
                let cached = API_ETAG_CACHE
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|(_, v)| v.clone()));
                match cached {
                    Some(list) => return Ok(parse_releases_json(&list)),
                    None => errs.push(format!("[{label}] 304 但无可用缓存")),
                }
            }
            Err(ureq::Error::Status(code, _)) if code == 403 || code == 429 => {
                hit_rate_limit = true;
                errs.push(format!(
                    "[{label}] GitHub API 匿名限流（status {code}，匿名配额 60 次/小时/出口 IP）"
                ));
            }
            Err(e) => errs.push(format!("[{label}] {e}")),
        }
    }
    let joined = errs.join("；");
    if hit_rate_limit {
        Err(ReleasesErr::RateLimited(joined))
    } else {
        Err(ReleasesErr::Other(format!(
            "无法访问 GitHub Releases（{joined}）。\n请检查网络或代理后重试；也可手动打开发布页下载：{RELEASES_PAGE}"
        )))
    }
}

/// A（issue #264）：API 限流回退——直读不占 API 配额的官方页面：
/// ① releases/latest（跟随重定向，最终 URL 给出最新 tag）→ ② expanded_assets/<tag>。
/// 资产直链仍同源 github.com，SHA256 校验闸（latest.json 清单 fail-closed）不变；
/// 页面路径无 release 正文，旧式「正文约定行」回退自然不可达（清单缺失即拒绝，符合 fail-closed）。
/// 已知局限（审查 M-2）：只回退 latest 一个 tag——若 GitHub latest release 恰为 2.x
/// 旧产品线，候选会被产品线过滤清空并报「发布页上没有找到本产品线」（文案仍正确引导
/// 手动下载）；当前仓库 latest 恒为 3.x，不触发。
fn fetch_latest_via_pages() -> Result<ReleaseCandidate, String> {
    // ① 最新 tag
    let mut errs: Vec<String> = Vec::new();
    let mut final_url: Option<String> = None;
    for (label, agent) in attempt_agents(|b| {
        b.timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
    }) {
        match agent
            .get(RELEASES_LATEST_PAGE)
            .set("User-Agent", "ai-work-assistant-updater")
            .call()
        {
            Ok(resp) => {
                final_url = Some(resp.get_url().to_string());
                break;
            }
            Err(e) => errs.push(format!("[{label}] {e}")),
        }
    }
    let final_url =
        final_url.ok_or_else(|| format!("releases/latest 访问失败（{}）", errs.join("；")))?;
    let tag = tag_from_latest_url(&final_url)
        .ok_or_else(|| format!("无法从发布页重定向地址解析最新 tag（{final_url}）"))?;
    let version = parse_version(&tag).ok_or_else(|| format!("发布页最新 tag 不合法（{tag}）"))?;

    // ② 资产列表（latest.json 清单资产也在其中，fetch_manifest_hash 原样复用）
    let assets_url = format!("{RELEASES_ASSETS_PAGE_PREFIX}{tag}");
    let html = fetch_text_via_agents(&assets_url)?;
    let assets = parse_assets_from_html(&html, &tag);
    if assets.is_empty() {
        return Err(format!("发布页（{tag}）未解析到任何资产"));
    }
    Ok(ReleaseCandidate {
        version,
        // 精确到具体 release 页（审查 L-4）：tag 已知，不必回落列表页
        release_page: format!("{RELEASES_PAGE}/tag/{tag}"),
        tag,
        assets,
        body: String::new(),
    })
}

/// 检查数据源编排：API 优先；命中限流签名（403/429）时回退页面直读；
/// 回退也失败才报错（文案含 TUN/共享出口场景指引，D）。
fn fetch_releases() -> Result<Vec<ReleaseCandidate>, String> {
    match fetch_releases_api() {
        Ok(v) => Ok(v),
        Err(ReleasesErr::Other(msg)) => Err(msg),
        Err(ReleasesErr::RateLimited(api_errs)) => match fetch_latest_via_pages() {
            Ok(candidate) => Ok(vec![candidate]),
            Err(page_err) => Err(format!(
                "无法访问 GitHub Releases API（{api_errs}）。\n常见于 TUN/共享代理场景：出口 IP 触发 GitHub 匿名限流（403/429），可切换代理节点后重试；\n回退直读发布页也失败：{page_err}。也可手动打开发布页下载：{RELEASES_PAGE}"
            )),
        },
    }
}

/// 平台安装包资产后缀（优先级序，F-75 M3-3.2 随 cfg 分派）：
/// Windows：仅 NSIS（_x64-setup.exe）——MSI 不参与挑选（P4，#135 审查收尾）：
/// update_run_installer 统一按 NSIS 参数（/P /UPDATE /R）启动安装器，msiexec 语义中
/// /P 是补丁模式——旧「MSI 兜底」选出即死路，宁可返回 None 走「没有可用的安装包
/// 资产」显式报错引导手动下载，也不静默选出必然失败的资产。
/// macOS（双架构支持）：本机架构精确匹配 > universal > 另一架构（Rosetta 兜底）。
/// 附带收益：Windows 版不会误选 dmg、mac 版不会误选 exe——双产品线同 Release 共存。
#[cfg(windows)]
fn asset_suffixes() -> &'static [&'static str] {
    &["_x64-setup.exe"]
}
#[cfg(target_os = "macos")]
fn asset_suffixes() -> &'static [&'static str] {
    if std::env::consts::ARCH == "x86_64" {
        &["_x64.dmg", "_universal.dmg", "_aarch64.dmg"]
    } else {
        &["_aarch64.dmg", "_universal.dmg", "_x64.dmg"]
    }
}

/// 在 release 资产中挑选安装包（按 asset_suffixes 优先级 + 版本号最大）。
fn pick_asset(assets: &[serde_json::Value]) -> Option<(String, String, u64)> {
    // [(name, url, size, suffix 优先级序号)]
    let suffixes = asset_suffixes();
    let mut parsed: Vec<(String, String, u64, usize)> = Vec::new();
    for a in assets {
        let name = a.get("name")?.as_str()?.to_string();
        let url = a.get("browser_download_url")?.as_str()?.to_string();
        let size = a.get("size")?.as_u64().unwrap_or(0);
        if let Some(prio) = suffixes.iter().position(|s| name.ends_with(s)) {
            parsed.push((name, url, size, prio));
        }
    }
    // 后缀优先级升序（表内位置靠前者先选）；同类型取文件名版本号最大者
    // （release 内一般只有一个，防御性处理）。
    parsed.sort_by(|a, b| {
        let va = version_from_asset(&a.0).unwrap_or((0, 0, 0));
        let vb = version_from_asset(&b.0).unwrap_or((0, 0, 0));
        a.3.cmp(&b.3).then(vb.cmp(&va))
    });
    parsed
        .into_iter()
        .next()
        .map(|(name, url, size, _)| (name, url, size))
}

// ---------------- 发布校验清单（latest.json） ----------------

/// 发布校验清单结构（scripts/rename_release.mjs 生成并随 Release 上传）
#[derive(serde::Deserialize)]
struct UpdateManifest {
    version: String,
    assets: std::collections::BTreeMap<String, String>,
}

/// 64 位十六进制 SHA-256 格式校验
fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// 宽松键：仅保留 ASCII 字母数字（小写），其余字符一律折叠为单个 '_'。
/// GitHub 上传会重写资产名（空格 → '.'、非 ASCII 字符 → '_'，
/// 如 "AI Work 助手_3.3.3_x64-setup.exe" → "AI.Work._3.3.3_x64-setup.exe"），
/// 清单键保存的是本地原始文件名，用宽松键对两侧归一后即可匹配。
fn relaxed_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_underscore = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    out
}

/// 从清单中查找资产的 SHA-256（不存在或格式非法返回 None）：
/// 先按原始文件名精确匹配，再用宽松键归一匹配（兼容 GitHub 的资产名重写）。
fn lookup_manifest_hash(m: &UpdateManifest, asset_name: &str) -> Option<String> {
    if let Some(h) = m.assets.get(asset_name).filter(|h| is_sha256_hex(h)) {
        return Some(h.to_ascii_lowercase());
    }
    let key = relaxed_key(asset_name);
    m.assets
        .iter()
        .find(|(k, _)| relaxed_key(k) == key)
        .map(|(_, h)| h.to_ascii_lowercase())
        .filter(|h| is_sha256_hex(h))
}

/// 下载并解析 release 的校验清单，返回目标资产的发布方 SHA-256：
/// - Ok(Some(hash))：清单命中
/// - Ok(None)：release 没有 latest.json 资产（旧版发布方式），调用方回退正文提取
/// - Err(msg)：清单存在但不可用（下载失败/损坏/版本不符/未收录资产）——
///   fail-closed 直接报错阻止自动更新，引导手动下载（S1 insecure_update 纵深防御）
fn fetch_manifest_hash(
    assets: &[serde_json::Value],
    asset_name: &str,
    expected_ver: (u64, u64, u64),
) -> Result<Option<String>, String> {
    let url = assets
        .iter()
        .filter_map(|a| {
            let name = a.get("name").and_then(|v| v.as_str())?;
            (name == MANIFEST_ASSET)
                .then(|| a.get("browser_download_url").and_then(|v| v.as_str()))
                .flatten()
        })
        .next();
    let Some(url) = url else {
        return Ok(None);
    };

    // 小文件：连接 10s + 整体 20s，逐通道尝试（系统代理 → 环境变量代理 → 直连），
    // 全部失败时聚合各通道错误（D，同 fetch_text_via_agents）
    let text = fetch_text_via_agents(url).map_err(|errs| {
        format!("下载校验清单失败（{errs}），已阻止自动更新。请重试或手动下载：{RELEASES_PAGE}")
    })?;

    let manifest: UpdateManifest = serde_json::from_str(&text).map_err(|e| {
        format!(
            "校验清单损坏（{MANIFEST_ASSET} 解析失败: {e}），已阻止自动更新。请手动下载：{RELEASES_PAGE}"
        )
    })?;
    if parse_version(&manifest.version) != Some(expected_ver) {
        return Err(format!(
            "校验清单版本（{}）与目标版本不一致，已阻止自动更新。请手动下载：{RELEASES_PAGE}",
            manifest.version
        ));
    }
    lookup_manifest_hash(&manifest, asset_name).ok_or_else(|| {
        format!("校验清单中未收录该安装包的 SHA-256，已阻止自动更新。请手动下载：{RELEASES_PAGE}")
    }).map(Some)
}

/// 本产品（AI Work 助手）产品线起点：只认 >= 3.0.0 的 release。
/// 同一仓库还发布 2.x 产品线（Trae Work 助手，另一个产品），必须排除。
const PRODUCT_MIN_VERSION: (u64, u64, u64) = (3, 0, 0);

/// 检查 GitHub Releases 上本产品线（>= 3.0.0）的最新版本，与当前应用版本比较。
/// async 派发：网络请求最坏 ≈180s（API 3 通道 × 20s + 限流回退两页各 3 通道 × 20s），
/// 同步命令默认跑主线程会冻住 UI，必须异步执行。
#[tauri::command(async)]
pub fn update_check() -> Result<UpdateCheckResult, String> {
    let current = parse_version(env!("CARGO_PKG_VERSION"))
        .ok_or("内置版本号解析失败")?;
    let releases = fetch_releases()?;

    // 收集本产品线候选（版本 >= 3.0.0），取版本最高者
    let mut candidates: Vec<ReleaseCandidate> = releases
        .into_iter()
        .filter(|c| c.version >= PRODUCT_MIN_VERSION)
        .collect();
    candidates.sort_by(|a, b| b.version.cmp(&a.version));
    let min_ver =
        format!("{}.{}.{}", PRODUCT_MIN_VERSION.0, PRODUCT_MIN_VERSION.1, PRODUCT_MIN_VERSION.2);
    let ReleaseCandidate { version: latest, tag, release_page, assets, body } = candidates
        .into_iter()
        .next()
        .ok_or_else(|| format!("发布页上没有找到本产品线（v{min_ver} 起）的 release。可手动查看：{RELEASES_PAGE}"))?;

    let (asset_name, download_url, size) = pick_asset(&assets)
        .ok_or_else(|| format!("最新 release（{tag}）中没有可用的安装包资产。可手动查看：{RELEASES_PAGE}"))?;
    // 防御：资产名版本必须与 release 版本一致，避免误装其他产品线的安装包
    if version_from_asset(&asset_name) != Some(latest) {
        return Err(format!(
            "release（{tag}）的资产版本与 release 版本不一致，已中止。可手动查看：{RELEASES_PAGE}"
        ));
    }
    // 完整性校验（S1 insecure_update 纵深防御），优先级：
    // ① 发布校验清单 latest.json（机器可读 + 版本绑定）：存在即强制走清单且 fail-closed——
    //    下载失败/损坏/版本不符/未收录资产任一情况直接报错阻止自动更新，引导手动下载
    // ② 回退 release 正文约定行（宽松文本匹配，兼容 3.3.2 的发布方式）
    // ③ 两者皆无（存量旧 release）：跳过校验（兼容过渡）
    let sha256 = match fetch_manifest_hash(&assets, &asset_name, latest) {
        Ok(h) => h,
        Err(e) => return Err(e),
    }
    .or_else(|| extract_sha256(&body, &asset_name));

    let has_update = cmp_version(latest, current) == std::cmp::Ordering::Greater;
    Ok(UpdateCheckResult {
        has_update,
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        latest_version: format!("{}.{}.{}", latest.0, latest.1, latest.2),
        asset_name,
        download_url,
        size,
        release_page,
        sha256,
        platform: crate::platform::OS.to_string(),
    })
}

/// 从 release 正文提取指定资产的 SHA256（64 位 hex）。
/// 发布约定行：正文含同时出现资产名与 64 位 hex 的行（如 `SHA256(<资产名>): <hex>`）。
/// 宽松匹配以兼容 `<hex> <资产名>`（sha256sum 风格）与 `SHA256: <hex> <资产名>` 等写法；
/// 找不到（旧版本 release）返回 None，调用方跳过校验。
fn extract_sha256(body: &str, asset_name: &str) -> Option<String> {
    for line in body.lines() {
        if line.contains(asset_name) {
            if let Some(hex) = find_sha256_hex(line) {
                return Some(hex);
            }
        }
    }
    None
}

/// 在单行内查找连续 64 位 hex（前后不接 hex 字符），避免把版本号数字等混入拼接。
fn find_sha256_hex(line: &str) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let is_hex = |c: char| c.is_ascii_hexdigit();
    let n = chars.len();
    if n < 64 {
        return None;
    }
    for i in 0..=(n - 64) {
        if chars[i..i + 64].iter().all(|c| is_hex(*c))
            && (i == 0 || !is_hex(chars[i - 1]))
            && (i + 64 == n || !is_hex(chars[i + 64]))
        {
            return Some(chars[i..i + 64].iter().collect::<String>().to_lowercase());
        }
    }
    None
}

/// 流式计算文件 SHA256（64KB 缓冲，支持大安装包）。
fn file_sha256(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开安装包失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取安装包失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 下载结果（供前端「确认二：安装」使用）
#[derive(Serialize, Clone)]
pub struct UpdateDownloaded {
    /// 安装包在本地磁盘的完整路径
    pub file_path: String,
    pub asset_name: String,
    /// 安装包字节数（实际下载大小）
    pub size: u64,
    /// 目标版本
    pub version: String,
}

/// 资产文件名白名单（D1，cmd 元字符注入防御）：update_run_installer 将安装包
/// 路径传入 `cmd /C start` 拼接，且 asset_name 参与临时目录/sidecar 路径 join。
/// Rust Command 对含空格参数自动加引号，但 `"` 可闭合引导，`&`/`^`/`%`/`!` 等
/// 在 cmd 解析层存在注入面。白名单仅放行字母数字（Unicode 语义，含既有资产名
/// 中文）+ 空格 `. _ -`——与安装侧 is_safe_installer_name 同一严格集合（审查 L4：
/// 括号/# 移出，发布流资产名不含这些字符；原宽集曾致 "setup(1).exe" 能下载、
/// 安装被拒的滞留）。其余一律拒绝。
fn ensure_safe_asset_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("资产文件名为空，已中止".to_string());
    }
    if !name.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-')) {
        return Err(format!("资产文件名包含非法字符，已中止: {name}"));
    }
    // 纵深防御（审查补充）：白名单字符集本身已排除 '/'、'\\' 与控制字符——
    // 两者均非字母数字、\x00-\x1F/\x7F 亦非 is_alphanumeric，此处显式拒绝仅为
    // 在路径语义层给出独立、明确的报错（asset_name 会参与临时目录 join 写盘，
    // 与 validate_target 的 '/'/':' 拒绝口径统一）
    if name.contains(['/', '\\']) || name.chars().any(|c| c.is_control()) {
        return Err(format!("资产文件名含路径分隔符或控制字符，已中止: {name}"));
    }
    Ok(())
}

/// 校验下载目标：资产名版本必须与检查结果一致，且大于当前版本。
/// 同时防御路径注入：资产名只允许安全文件名字符（来自 GitHub API，纵深防御）。
fn validate_target(asset_name: &str, expected_version: &str) -> Result<(u64, u64, u64), String> {
    // D1（cmd 元字符注入防御，先于路径校验）：文件名将参与 `cmd /C start` 拼接
    ensure_safe_asset_name(asset_name)?;
    if asset_name.contains(['/', '\\', ':'])
        || asset_name.split(['.', ' ']).any(|seg| seg == "..")
        || asset_name.contains("..")
    {
        return Err(format!("资产名不合法，已中止: {asset_name}"));
    }
    let asset_ver = version_from_asset(asset_name)
        .ok_or_else(|| format!("资产名无法解析版本号: {asset_name}"))?;
    let expected = parse_version(expected_version).ok_or("目标版本号解析失败")?;
    if asset_ver != expected {
        return Err(format!(
            "资产版本 {asset_ver:?} 与检查到的目标版本 {expected:?} 不一致，已中止"
        ));
    }
    let current = parse_version(env!("CARGO_PKG_VERSION")).unwrap();
    if cmp_version(asset_ver, current) != std::cmp::Ordering::Greater {
        return Err("目标版本不大于当前版本，无需更新".to_string());
    }
    Ok(asset_ver)
}

/// 审查修复（M-6）：下载地址信任判定——仅接受官方 GitHub Releases 资产直链前缀。
/// 独立成函数便于单测（update_download 依赖 AppHandle/网络，难以直测）。
fn is_trusted_download_url(url: &str) -> bool {
    url.starts_with(RELEASE_DOWNLOAD_PREFIX)
}

/// 审查修复（M-6 收口）：下载地址形态交叉校验——前缀闸只保证「官方 Releases 域名
/// 直链」，未校验 tag 与资产归属：同仓库历史 release 均落受信前缀（含 2.x 产品线
/// 安装包），可被指向旧资产降级。此处解析前缀剩余段 `<tag>/<资产文件名>`：
/// tag 必须与目标版本一致（兼容 "v3.8.2"/"3.8.2" 两形态——GitHub tag 带 v 前缀，
/// expected_version 是 parse_version 剥离后的裸版本）、末段文件名必须与目标资产
/// 一致、不得有多余路径段。独立成函数便于单测（同 is_trusted_download_url）。
fn verify_release_identity(
    url: &str,
    expected_version: &str,
    asset_name: &str,
) -> Result<(), String> {
    let rest = url
        .strip_prefix(RELEASE_DOWNLOAD_PREFIX)
        .ok_or_else(|| "下载地址不受信任（仅接受官方 GitHub Releases 资产）".to_string())?;
    let mut segs = rest.split('/');
    let tag = segs.next().unwrap_or("");
    let file = segs.next().unwrap_or("");
    if tag.is_empty() || file.is_empty() || segs.next().is_some() {
        return Err("下载地址形态非法（应为 /releases/download/<tag>/<资产文件名>）".to_string());
    }
    if tag != expected_version && tag != format!("v{expected_version}") {
        return Err(format!(
            "下载地址版本与目标版本不一致（URL tag={tag}，目标 {expected_version}），已中止"
        ));
    }
    // 末段与目标资产精确比较：两侧同源于 GitHub API 同一 asset 对象（name 与
    // browser_download_url 均为 GitHub 重写后的同一形态），正常流程必然一致；
    // 若 GitHub 未来对 URL 端 percent-encode 而 name 保留原字符，此处会
    // fail-closed 拒绝合法更新（可用性问题，非安全漏洞）
    if file != asset_name {
        return Err("下载地址资产名与目标资产不一致，已中止".to_string());
    }
    Ok(())
}

/// 第一步：下载安装包到临时目录（不安装）。完成后前端确认，再调 update_run_installer。
/// async 派发：下载耗时不可控（最坏 3 通道各连+读超时），同步命令跑主线程会冻住 UI。
#[tauri::command(async)]
pub fn update_download(
    app: AppHandle,
    download_url: String,
    asset_name: String,
    expected_version: String,
    expected_sha256: Option<String>,
) -> Result<UpdateDownloaded, String> {
    validate_target(&asset_name, &expected_version)?;
    // 审查修复（M-6）：前置信任校验——拒绝非官方前缀的下载地址（fail-closed），
    // 不信任的地址绝不进入下载流程
    if !is_trusted_download_url(&download_url) {
        return Err("下载地址不受信任（仅接受官方 GitHub Releases 资产）".to_string());
    }
    // 审查修复（M-6 收口）：前缀命中后交叉校验 URL 形态——tag 与目标版本一致、
    // 末段文件名与目标资产一致，闭合「受信前缀 + 任意旧 release 资产」降级面。
    // update_check 返回的 download_url 天然命中（tag/资产同源 GitHub API 响应），
    // 自动更新路径 update_auto_tick 走同一函数，无需重复校验
    verify_release_identity(&download_url, &expected_version, &asset_name)?;

    // 审查修复（H4，闸①）：发布方摘要是强制闸门——None（存量旧 release 无清单无正文行）
    // 与格式非法同样拒绝下载，绝不放行无校验的安装包（原实现 None 直接跳过校验，
    // 篡改/损坏的安装包可直通安装）
    let expected = match expected_sha256.as_deref() {
        Some(s) => {
            let s = s.trim().to_ascii_lowercase();
            if !is_sha256_hex(&s) {
                return Err(
                    "发布方 SHA-256 缺失或格式非法，已中止下载。请重新检查更新，或手动下载安装"
                        .to_string(),
                );
            }
            s
        }
        None => {
            // H-4 fail-closed：前端未回传摘要（存量旧 release 无清单/正文约定行）时
            // 不再「跳过校验」放行——否则 update_check 的 fail-closed 可被
            // update_download(恶意URL, ..., None) + update_run_installer 组合绕过
            // （webview 注入场景构成任意安装包执行链）。引导手动下载。
            return Err(format!(
                "发布方 SHA-256 缺失（存量旧版本 Release），已中止下载以保证安全。请手动下载安装：{RELEASES_PAGE}"
            ));
        }
    };

    // 审查修复（M→三审查 M-1 收紧）：download_url 信任锚收敛到本仓库 releases 路径——
    // 仅锚定 github.com 域不足（任意用户可上传 release 资产，被注入的 webview 可
    // 传攻击者仓库 URL + 自供哈希走完三道闸）；锚定到本仓库后，自供哈希无法与
    // 任意第三方内容匹配（哈希需真实命中本仓库资产内容）。update_check 产出的
    // browser_download_url 恒为 https://github.com/smart-open/TraeWorkAssistant/
    // releases/download/…（api.github.com 仅用于 releases 清单查询，从不是下载目标，
    // 不再列白名单）
    // 下载目录：%TEMP%\ai-work-assistant-update\
    let dir = std::env::temp_dir().join("ai-work-assistant-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    // 清理历史版本残留（只删本目录下的安装包文件，保留当前目标文件）
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let target_sidecar = format!("{asset_name}.sha256");
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
            let is_installer = p
                .extension()
                .map(|e| e == "exe" || e == "msi" || e == "dmg")
                .unwrap_or(false);
            let is_sidecar = name.as_deref().map(|n| n.ends_with(".sha256")).unwrap_or(false);
            let is_target = name.as_deref() == Some(asset_name.as_str())
                || name.as_deref() == Some(target_sidecar.as_str());
            if !is_target && p.is_file() && (is_installer || is_sidecar) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    let dest = dir.join(&asset_name);
    // 清理同名旧文件（可能是不完整下载）
    let _ = std::fs::remove_file(&dest);
    // 审查修复（H4，闸②）：校验文件 sidecar 路径（<资产名>.sha256，下载校验通过后写入，
    // 供 update_run_installer 安装前复验）；先清理同名旧 sidecar，避免跨轮次残留误配
    let sidecar = dir.join(format!("{asset_name}.sha256"));
    let _ = std::fs::remove_file(&sidecar);

    // 逐通道尝试下载（系统代理 → 环境变量代理 → 直连）。
    // 超时策略：连接 10s + 读 60s，不设整体超时（大文件慢速下载不能被整体超时掐断）。
    // 每次尝试都从 0 重新流式写盘并重发进度事件（进度条回跳属预期）。
    let mut last_err = String::new();
    for (label, agent) in
        attempt_agents(|b| b.timeout_connect(Duration::from_secs(10)).timeout_read(Duration::from_secs(60)).build())
    {
        match download_via(&app, &agent, &download_url, &dest) {
            Ok(received) => {
                // 完整性校验（闸②前半）：下载完成立即与发布方 SHA256 比对，不匹配删除文件并中止
                // （防供应链篡改；expected 已在入口强制非空，无「跳过校验」路径）
                // 审查修复（C-L1）：哈希重算 IO 失败（杀软锁定/删除）与哈希不匹配区分归因——
                // 原 unwrap_or_default() 把 IO 失败折叠成「网络劫持」误导排障；行为均 fail-closed
                let actual = match file_sha256(&dest) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = std::fs::remove_file(&dest);
                        return Err(format!("安装包校验失败（文件不可读：{e}），请重试或手动下载：{RELEASES_PAGE}"));
                    }
                };
                if actual != expected {
                    let _ = std::fs::remove_file(&dest);
                    return Err(format!(
                        "安装包完整性校验失败（SHA256 不匹配），已删除下载文件。\
                         可能为网络劫持或下载损坏，请重试或手动下载：{RELEASES_PAGE}"
                    ));
                }
                // 审查修复（H4，闸②后半）：校验通过后落 .sha256 sidecar（sha256sum 风格：
                // <hex>  <资产名>），供 update_run_installer 安装前复验，覆盖
                // 「下载后、安装前」窗口期的文件替换/篡改
                std::fs::write(&sidecar, format!("{expected}  {asset_name}\n"))
                    .map_err(|e| format!("写入校验文件失败: {e}"))?;
                let _ = app.emit(
                    "update-download-progress",
                    DownloadProgress { received, total: received, percent: 100 },
                );
                return Ok(UpdateDownloaded {
                    file_path: dest.to_string_lossy().into_owned(),
                    asset_name: asset_name.clone(),
                    size: received,
                    version: expected_version,
                });
            }
            Err(e) => {
                last_err = format!("[{label}] {e}");
                let _ = std::fs::remove_file(&dest);
            }
        }
    }
    Err(format!(
        "下载安装包失败（{last_err}）。\n若你开启了 VPN/代理仍失败，请确认代理可用后重试；也可手动下载：{}",
        RELEASES_PAGE
    ))
}

/// 单通道完整下载：请求 → 流式写盘 → 进度事件 → 完整性校验，返回实际接收字节数。
fn download_via(
    app: &AppHandle,
    agent: &ureq::Agent,
    download_url: &str,
    dest: &std::path::Path,
) -> Result<u64, String> {
    let resp = agent
        .get(download_url)
        .set("User-Agent", "ai-work-assistant-updater")
        .call()
        .map_err(|e| format!("连接失败: {e}"))?;
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    let file = std::fs::File::create(dest).map_err(|e| format!("创建安装包文件失败: {e}"))?;
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
    let mut reader = resp.into_reader();
    let mut buf = [0u8; 64 * 1024];
    let mut received: u64 = 0;
    let mut last_emit: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("下载中断: {e}（可删除临时文件后重试：{:?}）", dest))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("写入安装包失败: {e}"))?;
        received += n as u64;
        // 每 1 MiB 或完成时发一次进度
        if total > 0 && (received - last_emit >= 1024 * 1024 || received >= total) {
            last_emit = received;
            let percent = (received.min(total)) * 100 / total;
            let _ = app.emit(
                "update-download-progress",
                DownloadProgress { received, total, percent },
            );
        }
    }
    writer.flush().ok();
    drop(writer);
    if total > 0 && received < total {
        return Err(format!(
            "下载不完整（{received}/{total} 字节），请重试或手动下载：{RELEASES_PAGE}"
        ));
    }
    Ok(received)
}

/// 第二步：启动 NSIS 安装器（/P /UPDATE /R）——被动模式显示进度条，
/// /UPDATE 跳过卸载直接覆盖，/R 安装完成后自动重启本应用；随后当前进程退出。
#[tauri::command]
pub fn update_run_installer(
    app: AppHandle,
    file_path: String,
    asset_name: String,
) -> Result<(), String> {
    // 防御：只允许运行本应用临时更新目录内的安装包，且版本必须大于当前版本
    let path = std::path::Path::new(&file_path);
    let expected_dir = std::env::temp_dir().join("ai-work-assistant-update");
    if !path.is_file()
        || path.parent() != Some(expected_dir.as_path())
    {
        return Err(format!("非法的安装包路径，已中止：{file_path}"));
    }
    let current = parse_version(env!("CARGO_PKG_VERSION")).unwrap();
    match version_from_asset(&asset_name) {
        Some(v) if cmp_version(v, current) == std::cmp::Ordering::Greater => {}
        _ => return Err("安装包版本不大于当前版本，已中止".to_string()),
    }
    // 审查修复（H4，闸③）：安装前两道校验——
    // ① 文件名与资产名绑定：拒绝「A 文件路径 + B 资产名」的组合，防止借合法资产名
    //    通过版本校验后执行任意文件
    // ② SHA256 复验：读取下载时落盘的 .sha256 sidecar，对磁盘文件重新计算并比对，
    //    覆盖「下载后、安装前」窗口期的替换/篡改；sidecar 缺失或损坏同样拒绝
    //    （fail-closed：正常流程必有 sidecar，缺失说明文件不是本次更新流程下载的）
    // 注：asset_name 白名单由下方绑定校验（file_name == asset_name）+
    // is_safe_installer_name（D1）覆盖，下载侧 validate_target 已先过
    // ensure_safe_asset_name，无需重复校验。
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if file_name != asset_name {
        return Err("安装包文件名与资产名不匹配，已中止".to_string());
    }
    // D1 审查修复：文件名白名单（拒绝 cmd 元字符，防命令注入）
    if !is_safe_installer_name(&file_name) {
        return Err(format!("安装包文件名含非法字符，已中止：{file_name}"));
    }
    // 下载-安装窗口 TOCTOU 防护（H-4）：对磁盘文件复验下载步落盘的 sidecar
    // 校验清单——仅「通过过完整性校验」的安装包才允许进入安装
    // （sidecar 为 sha256sum 风格「<hex>  <资产名>」行，取首个空白分隔字段即摘要 hex）
    let sidecar = path.with_file_name(format!("{asset_name}.sha256"));
    let expected = std::fs::read_to_string(&sidecar)
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_ascii_lowercase))
        .filter(|s| is_sha256_hex(s));
    let Some(expected) = expected else {
        return Err(
            "缺少安装包校验清单（请重新执行「检查更新→下载」），已中止安装".to_string(),
        );
    };
    // 审查修复（L-1）：IO 失败与哈希不匹配区分归因（原 unwrap_or_default 把读取
    // 失败折叠为「文件被改动」）；两种情况均 fail-closed 删除安装包与 sidecar
    let actual = match file_sha256(path) {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(&sidecar);
            return Err(format!(
                "安装包完整性校验无法执行（读取失败：{e}），已删除安装包。请重新检查更新：{RELEASES_PAGE}"
            ));
        }
    };
    if actual != expected {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(&sidecar);
        return Err(format!(
            "安装包完整性复验失败（SHA256 不匹配），已删除安装包。请重新检查更新：{RELEASES_PAGE}"
        ));
    }

    // F-75 M3-3.3 macOS 分支：无安装器概念——`open` 挂载 dmg 并弹 Finder 窗口，
    // 引导用户把 .app 拖入 /Applications 完成覆盖安装；**不退出应用**（用户拖拽
    // 完成后由前端「重启应用」按钮调 update_restart_app）。Gatekeeper 未签名
    // 拦截的放行引导见 AboutDialog mac 安装视图。
    #[cfg(target_os = "macos")]
    {
        crate::platform::cmd::sys_command("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("打开安装包失败: {e}（可手动打开：{file_path}）"))?;
        // 结果型事件：emit 失败落 stderr（issue #44 约定；与 Windows 分支同语义）
        crate::events::emit_logged(
            &app,
            "update-installing",
            serde_json::Value::String(asset_name),
            None,
        );
        return Ok(());
    }

    // Windows：/P 进度条可见 + /UPDATE 跳过卸载直接覆盖 + /R 完成后自动重启应用。
    // issue #135（main 侧并入）：经 `cmd /c start` 中转启动——cmd 启动安装器后立即退出，
    // 安装器随即脱离本应用的进程树，PREINSTALL 钩子 taskkill 主程序（无 /T）不会波及
    // 安装器；取代旧 CREATE_BREAKAWAY_FROM_JOB 方案（issue #37）。CREATE_NO_WINDOW
    // 防止 cmd 控制台窗口闪现。
    // 审查修复（P1，整体黑盒复审）：整体 cfg 门控——mac 构建中上方 return 之后
    // 本段不可达，未门控会触发 unreachable_code 警告（零警告红线）
    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(target_os = "windows")]
        {
            // 收口（审查修复）：子进程经 platform::cmd::sys_command 构建——CREATE_NO_WINDOW
            // 由收口 helper 统一提供，删除本地 CommandExt/常量散写（恢复「CommandExt
            // 全仓仅 platform/cmd.rs 一处」收口不变量）
            // .status() 等待 cmd 自身退出（cmd 启动 start 后立即退出，毫秒级，不阻塞脱树）：
            // spawn 成功只代表 cmd 进程创建成功，start 的 ShellExecute 失败（如杀软拦截、
            // 文件关联损坏）时 cmd 返回非零——校验退出码可在此报错提示手动运行安装包，
            // 而不是照常 emit+exit 静默失败（issue #135 加固）
            let status = crate::platform::cmd::sys_command("cmd")
                .args(["/C", "start", "", file_path.as_str(), "/P", "/UPDATE", "/R"])
                .status()
                .map_err(|e| format!("启动安装程序失败: {e}（可手动运行：{file_path}）"))?;
            if !status.success() {
                return Err(format!(
                    "启动安装程序失败（退出码 {}），可手动运行：{file_path}",
                    status.code().unwrap_or(-1)
                ));
            }
        }

        // 提示前端后退出，让安装器接管（安装钩子首轮即 /F 强杀解锁文件占用，随后
        // Sleep 1.2s + 30×500ms 存活探测轮询，超时才再 /F 兜底；应用内自动更新时
        // 强杀可能先于本退出链执行，被打断的系统代理还原由下次在本应用内直开
        // Trae/豆包等客户端（未注入代理）时的 cleanup_stale_local_proxy 自愈，
        // 见 installer-hooks.nsh PREINSTALL 注释）
        // 结果型事件：emit 失败落 stderr（issue #44 遗留项；即将 exit，无 data_dir 需求）
        crate::events::emit_logged(
            &app,
            "update-installing",
            serde_json::Value::String(asset_name.clone()),
            None,
        );
        std::thread::sleep(Duration::from_millis(800));
        // 审查修复（main 侧并入）：走 Tauri 退出链（RunEvent::Exit）而非 std::process::exit——
        // 后者绕过清理链，代理运行中重启更新会残留死系统代理导致全局断网
        let _ = app.exit(0);
        Ok(())
    }
}

/// macOS 更新安装完成后的一键重启（AboutDialog「重启应用」按钮触发）。
/// bundle 根从 current_exe 反推（<App>.app/Contents/MacOS/<exe> → nth(3)），
/// 不经应用名字符串查找——与 tauri.conf.json productName / 前端 APP_NAME 零耦合，改名不失效。
/// 两道防御：① 磁盘 bundle 版本与运行版本一致 → 用户尚未完成 dmg 拖拽覆盖，
/// 此时 `open` 只会激活现有实例、随后本进程 exit 造成「重启=应用退出」，故拒绝执行；
/// ② `open` 退出码非零时不退出并回报错误（不再静默失效）。
/// （LS 对已替换 bundle 的激活时序竞争待 M-1 真机验证一并确认）
#[tauri::command]
pub fn update_restart_app(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use crate::switcher::locate::read_info_plist_value;
        // 当前进程即从该 bundle 运行，Info.plist 必在；异常形态（非 .app 布局）直接报错
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|e| e.ancestors().nth(3).map(|a| a.to_path_buf()))
            .filter(|b| b.extension().map(|x| x == "app").unwrap_or(false))
            .ok_or_else(|| "无法定位当前应用 bundle，请手动从启动台重新打开".to_string())?;
        // 防御 ①：update_run_installer 已校验新包版本 > 当前版本，磁盘版本仍等于
        // 运行版本即说明 /Applications 中的 .app 尚未被新版覆盖
        if let Some(v) = read_info_plist_value(&bundle, "CFBundleShortVersionString") {
            if v == env!("CARGO_PKG_VERSION") {
                return Err(
                    "尚未检测到新版本完成安装：请先在 dmg 窗口将应用拖入「Applications」替换旧版，再点击重启"
                        .to_string(),
                );
            }
        }
        // `open <bundle>` 经 LaunchServices 拉起（异步提交激活请求）；取退出码校验。
        // 审查修复（Medium）：LS 常态 <100ms，异常挂起时无超时 status() 会无限阻塞
        // 命令线程（重启按钮永久转圈且应用无法退出）——sys_status_timeout 5s 兜底
        // 强杀，超时报错不退出，应用保持可用可手动重启
        let mut cmd = crate::platform::cmd::sys_command("open");
        cmd.arg(&bundle);
        let status = crate::platform::cmd::sys_status_timeout(&mut cmd, Duration::from_secs(5))
            .map_err(|e| format!("拉起新版应用失败: {e}"))?;
        if !status.success() {
            return Err(format!(
                "拉起新版应用失败（open 退出码 {:?}），请手动从启动台打开新版",
                status.code()
            ));
        }
        // 结果型事件：emit 失败落 stderr（issue #44 约定）
        crate::events::emit_logged(&app, "update-restarting", serde_json::Value::Null, None);
        std::thread::sleep(Duration::from_millis(800));
        // app.exit(0) 走 RunEvent::Exit 清理链（停进程内代理、停 API 服务、还原系统代理）
        // ——与 update_quit_app 同口径。std::process::exit(0) 会跳过清理：MITM 代理
        // 运行中重启更新会使系统代理停留在 127.0.0.1:<port>，重启后全局断网且
        // 启动路径无 cleanup_stale_local_proxy 自愈（仅直开应用命令触发）
        app.exit(0);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("仅 macOS 需要手动重启更新（Windows 安装器 /R 参数自动重启）".to_string())
    }
}

/// macOS 手动安装引导：主动退出应用，释放 .app bundle 占用——Finder 无法替换
/// 正在运行的 .app（提示「无法复制」），故拖拽替换前必须先退出本应用。
/// 用 app.exit(0) 走 RunEvent::Exit 清理链（停进程内代理、停 API 服务、还原系统代理），
/// 不用 std::process::exit 跳过清理。Windows 无此需求（NSIS /R 自动重启）。
#[tauri::command]
pub fn update_quit_app(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        app.exit(0);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("仅 macOS 手动安装流程需要退出应用".to_string())
    }
}

// ---------------- F-86：全自动静默更新编排（issue #175，设置默认关） ----------------

/// 防重入闸：上一轮 tick 仍在下载/安装期间时跳过本轮（前端 2h 定时 + 此闸双保险）
static AUTO_TICK_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct AutoTickGuard;
impl Drop for AutoTickGuard {
    fn drop(&mut self) {
        AUTO_TICK_BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 无人值守更新编排结果（前端仅用于状态展示与日志，不参与决策）
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAutoTickResult {
    /// skipped_cli / skipped_disabled / busy / busy_gateway / no_update / error / installed
    pub action: String,
    pub detail: String,
}

/// F-86：无人值守更新编排——check → 空闲判定 → download → run_installer。
/// 由前端每 2 小时定时触发；设置 `auto_update_silent` 默认关。
/// **安全红线**：三道完整性闸（发布方 SHA256 强制、下载比对、安装前复验）全部
/// 沿用既有 update_download / update_run_installer 路径，静默路径零绕过分支；
/// CLI 任务进程（--task-run）永不参与自动更新（避免双进程竞争安装）。
#[tauri::command(async)]
pub fn update_auto_tick(
    app: AppHandle,
    state: State<'_, crate::state::AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
) -> Result<UpdateAutoTickResult, String> {
    use std::sync::atomic::Ordering;
    let r = |action: &str, detail: String| {
        Ok(UpdateAutoTickResult { action: action.to_string(), detail })
    };
    // 审查修复（M，可观测性）：失败路径与成功路径（update-installing 事件）不对称——
    // 开启静默更新后长期失败（网络/代理/杀软）用户毫无感知。error 归因落 app_log。
    let r_err = |detail: String| {
        crate::fs_utils::app_log_default(&format!("[静默更新] {detail}"));
        Ok(UpdateAutoTickResult { action: "error".to_string(), detail })
    };
    // CLI 任务进程排除（GUI 前端定时器不会在 CLI 进程运行，双保险）
    if std::env::args().nth(1).as_deref() == Some("--task-run") {
        return r("skipped_cli", "CLI 任务进程不参与自动更新".into());
    }
    // 设置开关（默认关）
    if !state.settings().auto_update_silent {
        return r("skipped_disabled", "静默自动更新未开启".into());
    }
    // 防重入
    if AUTO_TICK_BUSY.swap(true, Ordering::SeqCst) {
        return r("busy", "上一轮自动更新仍在进行".into());
    }
    let _guard = AutoTickGuard;
    // 空闲判定：网关在途请求为 0 才安装（未运行 / 状态锁中毒均视为空闲——
    // 安装会退出本进程，仅在途请求会被中断，故只挡 inflight > 0）
    match runtime.lock() {
        Ok(guard) => {
            if let Some(rt) = guard.as_ref() {
                if rt.shared.inflight.load(Ordering::Relaxed) > 0 {
                    return r("busy_gateway", "网关存在在途请求，已推迟到下一轮".into());
                }
            }
        }
        Err(_) => { /* 状态锁中毒：按空闲继续（安装即退出，无中断面） */ }
    }
    // B（issue #264，限流缓解）：静默轮询前加 0–180s 随机抖动，错开同出口 IP 用户的
    // 定时检查（配合 ETag 缓存把无新版本轮询的配额消耗降到≈0）。仅静默路径延迟，
    // 手动「检查更新」不受影响。
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        % 180;
    std::thread::sleep(Duration::from_secs(jitter));
    // ① 检查（网络失败归 error，不 Err——避免前端定时器持续报未捕获错误）
    let chk = match update_check() {
        Ok(c) => c,
        Err(e) => return r_err(format!("检查更新失败：{e}")),
    };
    if !chk.has_update {
        return r("no_update", format!("已是最新版本 {}", chk.current_version));
    }
    // 审查修复（H，mac 语义断裂）：dmg 无免确认静默安装通道——mac 的
    // update_run_installer 仅 `open` 挂载 dmg 弹 Finder 引导手动拖拽、不退出本进程
    // （见下方 mac 分支注释），若走 Windows 同款自动安装，前端 2h 定时器会导致
    // 「每 2 小时弹一次 dmg 窗口且永不完成」，与「全程零确认」承诺直接冲突。
    // 故 mac 自动路径止于检查：提示用户从「检查更新」入口完成安装（该入口本就
    // 按 mac 流程引导拖拽 + update_restart_app 重启），每轮仅一次轻量 check 请求。
    #[cfg(target_os = "macos")]
    {
        // mac 上 app/runtime 仅 not(macos) 分支消费——显式借用消除 unused 警告（零警告红线）
        let _ = (&app, &runtime);
        return r(
            "need_manual",
            format!(
                "检测到新版本 {}：macOS 不支持免确认静默安装，请打开「检查更新」按引导完成（拖入 Applications 后重启）",
                chk.latest_version
            ),
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        // ② 下载（三道闸前两道在此路径内）
        let dl = match update_download(
            app.clone(),
            chk.download_url.clone(),
            chk.asset_name.clone(),
            chk.latest_version.clone(),
            chk.sha256.clone(),
        ) {
            Ok(d) => d,
            Err(e) => return r_err(format!("下载 {} 失败：{e}", chk.latest_version)),
        };
        // 审查修复 P3：安装前二次空闲判定——下载耗时分钟级，期间新进的在途请求
        // 会被安装重启中断；把竞态窗口从整个下载时长压缩到判定→安装的毫秒级。
        // 本轮放弃的安装包留在更新缓存，下一轮/手动更新直接覆盖复用
        if let Ok(rt_guard) = runtime.lock() {
            if let Some(rt) = rt_guard.as_ref() {
                if rt.shared.inflight.load(Ordering::Relaxed) > 0 {
                    return r("busy_gateway", "下载完成但网关出现新的在途请求，已推迟安装到下一轮".into());
                }
            }
        }
        // ③ 安装（第三道闸 + /R 装完自动重启；成功路径 emit update-installing 后进程退出）
        match update_run_installer(app.clone(), dl.file_path, dl.asset_name) {
            Ok(()) => r("installed", format!("已启动 {} 安装，应用将自动重启", dl.version)),
            Err(e) => r_err(format!("安装失败：{e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn pick_asset_跨平台互斥_忽略dmg并优先nsis() {
        // M3-3.2 验收：双产品线同 Release 共存——Windows 更新器绝不误选 mac dmg，
        // MSI/dmg 在场亦一律忽略（P4 #135：pick_asset 仅接受 NSIS；
        // mac 侧对应分支由 cfg(target_os = "macos") 编译，真机验证）
        let assets = serde_json::json!([
            { "name": "AI Work 助手_3.5.4_aarch64.dmg", "browser_download_url": "u-dmg", "size": 9 },
            { "name": "AI Work 助手_3.5.4_x64-setup.exe", "browser_download_url": "u-nsis", "size": 1 },
            { "name": "AI Work 助手_3.4.0_x64_zh-CN.msi", "browser_download_url": "u-msi", "size": 2 }
        ]);
        let list = assets.as_array().unwrap();
        let (name, url, _) = pick_asset(list).expect("应命中 NSIS");
        assert!(name.ends_with("_x64-setup.exe"), "不应选中 dmg/msi: {name}");
        assert_eq!(url, "u-nsis");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pick_asset_mac_本机架构优先_跨平台互斥() {
        // M3-3.2 mac 侧对测（与 Windows 版互斥测试同源）：exe/dmg 互斥，
        // 本机架构 dmg > universal > 另一架构（Rosetta 兜底）
        let assets = serde_json::json!([
            {"name": "AI.Work._3.3.3_x64-setup.exe", "browser_download_url": "u-nsis", "size": 1},
            {"name": "AI.Work._3.3.3_x64.dmg", "browser_download_url": "u-x64", "size": 1},
            {"name": "AI.Work._3.3.3_universal.dmg", "browser_download_url": "u-univ", "size": 1},
            {"name": "AI.Work._3.3.3_aarch64.dmg", "browser_download_url": "u-arm", "size": 1}
        ]);
        let (name, url, _) = pick_asset(assets.as_array().unwrap()).unwrap();
        assert!(!name.ends_with(".exe"), "mac 更新器绝不误选 exe: {name}");
        // dmg 令牌映射：运行时 ARCH=x86_64 对应资产命名 _x64.dmg（aarch64 同名）
        let native = if std::env::consts::ARCH == "x86_64" { "_x64.dmg" } else { "_aarch64.dmg" };
        assert!(name.ends_with(native), "应选本机架构 dmg: {name}");
        if std::env::consts::ARCH == "x86_64" {
            assert_eq!(url, "u-x64");
        } else {
            assert_eq!(url, "u-arm");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pick_asset_mac_仅universal时兜底选中() {
        let assets = serde_json::json!([
            {"name": "AI.Work._3.3.3_x64-setup.exe", "browser_download_url": "u-nsis", "size": 1},
            {"name": "AI.Work._3.3.3_universal.dmg", "browser_download_url": "u-univ", "size": 1}
        ]);
        let (name, url, _) = pick_asset(assets.as_array().unwrap()).unwrap();
        assert!(name.ends_with("_universal.dmg"));
        assert_eq!(url, "u-univ");
    }

    #[test]
    fn sha256_hex_format() {
        let h = "a".repeat(64);
        assert!(is_sha256_hex(&h));
        assert!(is_sha256_hex(&"0123456789ABCDEF".repeat(4)));
        assert!(!is_sha256_hex(&"a".repeat(63))); // 不足 64 位
        assert!(!is_sha256_hex(&"g".repeat(64))); // 非十六进制字符
        assert!(!is_sha256_hex(""));
    }

    /// D1：资产文件名白名单——既有发布流资产名全命中，cmd 元字符一律拒绝
    #[test]
    fn safe_asset_name_whitelist() {
        assert!(ensure_safe_asset_name("AI Work 助手_3.3.3_x64-setup.exe").is_ok());
        assert!(ensure_safe_asset_name("AI Work 助手_3.3.3_x64_zh-CN.msi").is_ok());
        assert!(ensure_safe_asset_name("AI.Work._3.3.3_x64-setup.exe").is_ok());
        // 括号/# 随严格集拒绝（审查 L4：与安装侧 is_safe_installer_name 同集合，
        // 防「能下载、装不了」）
        assert!(ensure_safe_asset_name("setup(1).exe").is_err());
        // cmd 元字符 / 引号 / 分隔符 / 控制字符一律拒绝
        for bad in [
            "x&calc.exe",
            "x|ver.exe",
            "x^1.exe",
            "x%PATH%.exe",
            "x!U!.exe",
            "a\"b.exe",
            "a<b.exe",
            "a>b.exe",
            "a;b.exe",
            "a'b.exe",
            "a`b.exe",
            "a\\b.exe",
            "a/b.exe",
            "a:b.exe",
            "a$b.exe",
            "a=b.exe",
            "a,cmd.exe",
            "a@x.exe",
            "x\t.exe",
            "x\n.exe",
        ] {
            assert!(ensure_safe_asset_name(bad).is_err(), "须拒绝: {bad:?}");
        }
        assert!(ensure_safe_asset_name("").is_err(), "空名拒绝");
    }

    /// P4（#135 审查收尾）：pick_asset 仅接受 NSIS——MSI 兜底是死路
    /// （update_run_installer 统一按 NSIS 参数启动，msiexec /P 为补丁模式），
    /// 仅 MSI 的 release 显式报「没有可用的安装包资产」引导手动下载。
    #[cfg(windows)] // mac 侧 asset_suffixes 只认 dmg，本测试的 exe 资产在 mac 上必 unwrap panic
    #[test]
    fn pick_asset_nsis_only() {
        let asset = |name: &str| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("https://example.com/{name}"),
                "size": 1u64,
            })
        };
        // NSIS 优先：MSI 在场也不影响
        let (name, _, _) = pick_asset(&[
            asset("AI Work 助手_3.8.1_x64_zh-CN.msi"),
            asset("AI Work 助手_3.8.2_x64-setup.exe"),
        ])
        .unwrap();
        assert_eq!(name, "AI Work 助手_3.8.2_x64-setup.exe");
        // 仅 MSI → None（旧逻辑会选中并必然失败于 msiexec）
        assert!(pick_asset(&[asset("AI Work 助手_3.8.2_x64_zh-CN.msi")]).is_none());
        // 同类多资产取版本最高者
        let (name, _, _) = pick_asset(&[
            asset("AI Work 助手_3.8.1_x64-setup.exe"),
            asset("AI Work 助手_3.8.2_x64-setup.exe"),
        ])
        .unwrap();
        assert_eq!(name, "AI Work 助手_3.8.2_x64-setup.exe");
    }

    #[test]
    fn manifest_parse_and_exact_lookup() {
        let text = r#"{
            "version": "3.3.3",
            "assets": {
                "AI Work 助手_3.3.3_x64-setup.exe": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "AI Work 助手_3.3.3_x64_portable.zip": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
            }
        }"#;
        let m: UpdateManifest = serde_json::from_str(text).unwrap();
        assert_eq!(parse_version(&m.version), Some((3, 3, 3)));
        // 清单键为本地原始文件名（含空格），按原样可精确命中
        let h = lookup_manifest_hash(&m, "AI Work 助手_3.3.3_x64-setup.exe").unwrap();
        assert_eq!(h, "a".repeat(64));
        // 未收录 / 哈希格式非法 → None
        assert!(lookup_manifest_hash(&m, "AI Work 助手_3.3.3_x64_zh-CN.msi").is_none());
        assert!(lookup_manifest_hash(&m, "不存在.exe").is_none());
    }

    #[test]
    fn manifest_lookup_normalizes_github_asset_name() {
        // GitHub 上传会重写资产名：空格 → '.'、非 ASCII（助手）→ '_'
        let text = r#"{
            "version": "3.3.3",
            "assets": {
                "AI Work 助手_3.3.3_x64-setup.exe": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            }
        }"#;
        let m: UpdateManifest = serde_json::from_str(text).unwrap();
        let gh_name = "AI.Work._3.3.3_x64-setup.exe";
        let h = lookup_manifest_hash(&m, gh_name).unwrap();
        assert_eq!(h, "a".repeat(64));
        // 大小写归一：清单侧哈希大小写任意，输出统一小写
        let text2 = r#"{
            "version": "3.3.3",
            "assets": {
                "AI Work 助手_3.3.3_x64-setup.exe": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
        }"#;
        let m2: UpdateManifest = serde_json::from_str(text2).unwrap();
        assert_eq!(lookup_manifest_hash(&m2, gh_name).unwrap(), h);
        // 格式非法（长度不足）的哈希不命中
        let text3 = r#"{
            "version": "3.3.3",
            "assets": { "AI Work 助手_3.3.3_x64-setup.exe": "zz" }
        }"#;
        let m3: UpdateManifest = serde_json::from_str(text3).unwrap();
        assert!(lookup_manifest_hash(&m3, gh_name).is_none());
    }

    #[test]
    fn manifest_version_mismatch_detected() {
        let text = r#"{ "version": "3.2.9", "assets": {} }"#;
        let m: UpdateManifest = serde_json::from_str(text).unwrap();
        assert_ne!(parse_version(&m.version), Some((3, 3, 3)));
    }

    #[test]
    fn safe_installer_name_白名单与cmd元字符拒绝() {
        // D1 审查修复：常规资产名（字母数字点下划线连字符空格/中文）放行，
        // cmd 元字符与控制字符拒绝（防 `cmd /C start` 命令注入）
        assert!(is_safe_installer_name("AI Work 助手_3.5.4_x64-setup.exe"));
        assert!(is_safe_installer_name("AI.Work._3.3.3_x64-setup.exe"));
        for bad in [
            "a&calc.exe", "a|calc.exe", "a^b.exe", "a%PATH%.exe", "a<b.exe",
            "a>b.exe", "a\"b.exe", "a!b.exe", "a\tb.exe", "a\nb.exe", "a;b.exe",
        ] {
            assert!(!is_safe_installer_name(bad), "应拒绝: {bad:?}");
        }
        assert!(!is_safe_installer_name(""));
    }

    /// M-6：下载 URL 单前缀锚——仅接受官方 GitHub Releases 资产直链
    #[test]
    fn download_url_prefix_gate() {
        assert!(is_trusted_download_url(
            "https://github.com/smart-open/TraeWorkAssistant/releases/download/v3.8.2/AI.Work._3.8.2_x64-setup.exe"
        ));
        // 非 https / 非官方域名 / 错仓库 / 错路径形态 / 空串一律拒绝
        for bad in [
            "http://github.com/smart-open/TraeWorkAssistant/releases/download/v1/x.exe",
            "https://evil.com/smart-open/TraeWorkAssistant/releases/download/v1/x.exe",
            "https://github.com/smart-open/OtherRepo/releases/download/v1/x.exe",
            "https://github.com/smart-open/TraeWorkAssistant/releases/expanded_assets/v1",
            "",
        ] {
            assert!(!is_trusted_download_url(bad), "须拒绝: {bad:?}");
        }
    }

    /// M-6 收口：URL 形态交叉校验——tag 与目标版本一致、末段与目标资产一致
    #[test]
    fn download_url_identity_gate() {
        let base = "https://github.com/smart-open/TraeWorkAssistant/releases/download/";
        // 正常形态：tag 带 v 前缀 / 裸版本号两种均接受
        for tag in ["v3.8.2", "3.8.2"] {
            assert!(verify_release_identity(
                &format!("{base}{tag}/AI Work 助手_3.8.2_x64-setup.exe"),
                "3.8.2",
                "AI Work 助手_3.8.2_x64-setup.exe",
            )
            .is_ok());
        }
        // tag 与目标版本不一致（旧 release 资产降级面）
        assert!(verify_release_identity(
            &format!("{base}v3.0.1/AI Work 助手_3.0.1_x64-setup.exe"),
            "3.8.2",
            "AI Work 助手_3.8.2_x64-setup.exe",
        )
        .is_err());
        // URL 末段与目标资产不一致
        assert!(verify_release_identity(
            &format!("{base}v3.8.2/AI.Work._3.8.2_x64-setup.exe"),
            "3.8.2",
            "AI Work 助手_3.8.2_x64-setup.exe",
        )
        .is_err());
        // 形态非法：缺文件名 / 多余路径段
        assert!(verify_release_identity(&format!("{base}v3.8.2/"), "3.8.2", "x").is_err());
        assert!(verify_release_identity(&format!("{base}v3.8.2/a/b.exe"), "3.8.2", "b.exe").is_err());
        // 前缀不命中（独立调用时的兜底）
        assert!(verify_release_identity("https://evil.com/x", "3.8.2", "x").is_err());
    }

    /// A（issue #264）：expanded_assets 页面资产解析——结构锚定 v3.9.10 实测形态
    #[test]
    fn parse_assets_from_expanded_assets_html() {
        let html = concat!(
            r#"<div><a href="/smart-open/TraeWorkAssistant/releases/download/v3.9.10/AI.Work._3.9.10_x64-setup.exe" rel="nofollow"><span>AI.Work._3.9.10_x64-setup.exe</span></a> "#,
            r#"<span>9.92 MB</span>"#,
            r#"<a href="/smart-open/TraeWorkAssistant/releases/download/v3.9.10/AI.Work._3.9.10_x64_zh-CN.msi"><span>msi</span></a><span>14.1 MB</span>"#,
            r#"<a href="/smart-open/TraeWorkAssistant/releases/download/v3.9.10/latest.json"><span>latest.json</span></a><span>704 Bytes</span>"#,
            // 重复出现同名链接 → 去重
            r#"<a href="/smart-open/TraeWorkAssistant/releases/download/v3.9.10/AI.Work._3.9.10_x64-setup.exe">dup</a>"#,
            // 其他 tag 与 archive 链接 → 剔除
            r#"<a href="/smart-open/TraeWorkAssistant/releases/download/v3.8.2/old.exe">old</a>"#,
            r#"<a href="https://github.com/smart-open/TraeWorkAssistant/archive/refs/tags/v3.9.10.zip">Source code (zip)</a></div>"#,
        );
        let assets = parse_assets_from_html(html, "v3.9.10");
        assert_eq!(assets.len(), 3);
        let setup = &assets[0];
        assert_eq!(setup.get("name").unwrap(), "AI.Work._3.9.10_x64-setup.exe");
        assert_eq!(
            setup.get("browser_download_url").unwrap(),
            "https://github.com/smart-open/TraeWorkAssistant/releases/download/v3.9.10/AI.Work._3.9.10_x64-setup.exe"
        );
        assert_eq!(setup.get("size").unwrap(), &serde_json::json!(10401873u64));
        // msi 也收录（pick_asset 只挑 NSIS，与 API 路径口径一致）
        assert_eq!(assets[1].get("size").unwrap(), &serde_json::json!(14784921u64));
        // latest.json 收录（回退路径的清单闸依赖它）
        assert_eq!(assets[2].get("name").unwrap(), "latest.json");
        assert_eq!(assets[2].get("size").unwrap(), &serde_json::json!(704u64));
        // 无资产 → 空数组
        assert!(parse_assets_from_html("<div>none</div>", "v3.9.10").is_empty());
    }

    /// A：人类可读大小解析
    #[test]
    fn human_size_parse() {
        assert_eq!(parse_human_size("9.92 MB"), Some(10401873));
        assert_eq!(parse_human_size("704 Bytes"), Some(704));
        assert_eq!(parse_human_size("1.2 GB"), Some(1288490188));
        assert_eq!(parse_human_size("16 KB"), Some(16384));
        assert_eq!(parse_human_size("no size here"), None);
        assert_eq!(parse_human_size(""), None);
    }

    /// A：releases/latest 重定向最终 URL 提取 tag
    #[test]
    fn latest_redirect_tag_extraction() {
        assert_eq!(
            tag_from_latest_url(
                "https://github.com/smart-open/TraeWorkAssistant/releases/tag/v3.9.10"
            ),
            Some("v3.9.10".to_string())
        );
        // query / fragment 尾巴
        assert_eq!(
            tag_from_latest_url(
                "https://github.com/smart-open/TraeWorkAssistant/releases/tag/v3.9.10?x=1#a"
            ),
            Some("v3.9.10".to_string())
        );
        // 非 tag 形态
        assert_eq!(
            tag_from_latest_url("https://github.com/smart-open/TraeWorkAssistant/releases"),
            None
        );
    }

    /// A：回退候选能走完 pick_asset/版本一致性检查（AI.Work._ 形态版本推导）
    #[test]
    fn fallback_candidate_asset_version() {
        assert_eq!(
            version_from_asset("AI.Work._3.9.10_x64-setup.exe"),
            Some((3, 9, 10))
        );
    }
}
