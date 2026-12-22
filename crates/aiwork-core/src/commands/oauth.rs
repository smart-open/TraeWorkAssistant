use serde::{Deserialize, Serialize};
use std::sync::Mutex;

use crate::fs_utils;
use crate::jwt;
use crate::models::{DeviceEntry, DeviceMap, RawAccount};
use crate::state::AppState;

/// 最近签发的 OAuth 登录会话（CSRF 防护 + PKCE）：oauth_get_login_url 签发时记录，
/// oauth_parse_callback 用 loginTraceID 双向绑定校验（抓包实证：login_trace_id 参数
/// 会被授权页原样回传为回调的 loginTraceID），PKCE verifier 供 AuthCode 交换。
/// device_id：本会话选定的凭证设备（issue #76 轮转 / Web-only 每登录会话合成身份）——
/// 登录 URL 参数、ExchangeToken DeviceInfo、device_map 回写三者共用同一台，保证同源。
#[derive(Clone)]
struct PendingLogin {
    state: String,
    pkce_verifier: String,
    device_id: String,
}
static LAST_OAUTH_STATE: Mutex<Option<PendingLogin>> = Mutex::new(None);

/// 按账号持久化的合成设备身份（Web-only 容器无本机 Trae 客户端凭证时使用）。
/// uid 是键，设备私钥只存服务端自有数据库，不进日志/事件。
const SYNTHETIC_DEVICE_KEY_PREFIX: &str = "oauth_synthetic_device:";

/// OAuth 常量（2026-09-16 抓包固化）：client_id 取真实 Trae IDE 登录 URL 实证值
/// （授权页 native_ide 流程 GetPCAuthCode 接受；旧值 en1oxy7wnw8j9n 会让页面
/// 停留在 billing status 后无后续，不回跳）。conf/oauth_client.json 可覆盖。
const OAUTH_CLIENT_ID: &str = "ono9krqynydwx5";
const OAUTH_CLIENT_SECRET: &str = "-";
/// 客户端应用 id（tech-framework §6.2：云 IDE API 附带 X-App-Id 头；旧登录 URL 曾用）
const OAUTH_APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
/// 真实 IDE 页面参数快照（抓包 2026-09-16）：授权页据此进入 native_ide 原生授权
/// 流程（前端调 GetPCAuthCode 后 302 回 auth_callback_url）
const OAUTH_PAGE_PLUGIN_VERSION: &str = "2.3.83560";
const OAUTH_PAGE_APP_VERSION: &str = "3.3.100";
const OAUTH_PAGE_PLATFORM_CODE: &str = "IDE_PC";
/// 授权完成后的回跳地址：粘贴回调模式下浏览器跳到此本机地址「无法连接」页，
/// 用户复制地址栏 URL 回 Web UI 提交完成登录（端口 17388 与桌面版一致）
pub(crate) const OAUTH_REDIRECT_URI: &str = "http://127.0.0.1:17388/authorize";
const OAUTH_EXCHANGE_URL: &str = "https://api.trae.com.cn/cloudide/api/v3/trae/oauth/ExchangeToken";

/// OAuth 客户端凭证外置配置（缺陷10）：conf/oauth_client.json 可覆盖
/// client_id / client_secret / exchange_url（上游更换凭证或端点时无需发版）。
/// 文件缺失或字段缺省回退内置默认；进程内 OnceLock 缓存，修改后需重启应用生效。
#[derive(serde::Deserialize, Clone)]
pub struct OAuthClientConfig {
    #[serde(default = "default_client_id")]
    pub client_id: String,
    #[serde(default = "default_client_secret")]
    pub client_secret: String,
    #[serde(default = "default_exchange_url")]
    pub exchange_url: String,
}

impl Default for OAuthClientConfig {
    fn default() -> Self {
        Self {
            client_id: default_client_id(),
            client_secret: default_client_secret(),
            exchange_url: default_exchange_url(),
        }
    }
}

fn default_client_id() -> String {
    OAUTH_CLIENT_ID.to_string()
}
fn default_client_secret() -> String {
    OAUTH_CLIENT_SECRET.to_string()
}
fn default_exchange_url() -> String {
    OAUTH_EXCHANGE_URL.to_string()
}

/// 数据目录解析（审查修复：原实现只读 %APPDATA%，Docker/Linux 容器恒为空 →
/// 外置 OAuth 客户端配置与调试 CA 静默读不到、回落内置值且无任何提示）：
/// `AIWORK_DATA_DIR` 优先（与 AppState::new 同源，容器由 compose 显式注入），
/// 未设置时回落 Windows 平台目录（%APPDATA%/AIWorkAssistant）保持桌面兼容。
fn data_dir_of() -> Option<std::path::PathBuf> {
    if let Ok(v) = std::env::var("AIWORK_DATA_DIR") {
        let v = v.trim();
        if !v.is_empty() {
            return Some(std::path::PathBuf::from(v));
        }
    }
    std::env::var("APPDATA")
        .ok()
        .map(|d| std::path::PathBuf::from(d).join(crate::state::DATA_DIR_NAME))
}

/// 读取外置 OAuth 客户端配置（全局一次；缺失/损坏回退默认值）
pub fn oauth_client() -> &'static OAuthClientConfig {
    static CFG: std::sync::OnceLock<OAuthClientConfig> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        // 审查修复（B25/外置 OAuth 观测）：目录解析已走 data_dir_of（AIWORK_DATA_DIR
        // 优先），回落内置默认时补一条轻量日志不再静默（进程级 OnceLock 仅记一条）
        match data_dir_of() {
            Some(root) => {
                let p = root.join("conf").join("oauth_client.json");
                if !p.exists() {
                    fs_utils::app_log(
                        &root,
                        &format!(
                            "[OAuth] 外置 OAuth 客户端配置缺失（{}），回落内置默认 client_id/secret",
                            p.display()
                        ),
                    );
                }
                fs_utils::read_json::<OAuthClientConfig>(&p)
            }
            None => {
                // 数据目录不可解析时 app.log 无处可写，走 stderr（容器日志可见）兜底
                eprintln!(
                    "[OAuth] 数据目录不可解析（AIWORK_DATA_DIR/APPDATA 均未设置），外置 OAuth 客户端配置不可用，回落内置默认"
                );
                OAuthClientConfig::default()
            }
        }
    })
}

/// OAuth 回调解析结果
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OAuthCallbackInfo {
    pub refresh_token: String,
    pub access_token: Option<String>,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub avatar: Option<String>,
    /// 本次登录会话使用的凭证设备（issue #76 轮转）：oauth_login 据此走刷新
    /// 交换与 device_map 回写，保证整条登录链路设备同源
    #[serde(default)]
    pub device_id: Option<String>,
    /// 回调解析入口的会话快照 state（本回调对应的 loginTraceID）：oauth_login
    /// 收尾按它做 CAS 清理（仅当在途会话 state 相同才清，防误杀并发新登录）；
    /// None = 回调发起时无在途会话（重启后粘贴兜底）
    #[serde(default)]
    pub login_trace_id: Option<String>,
}

/// OAuth 登录 URL 响应
#[derive(Serialize)]
pub struct OAuthLoginUrl {
    pub url: String,
    pub state: String,
    pub redirect_uri: String,
}

/// OAuth 登录完成后的账号信息
#[derive(Serialize)]
pub struct OAuthLoginResult {
    pub user_id: String,
    pub name: String,
    pub jwt: String,
    pub refresh_token: String,
    pub has_refresh_token: bool,
    /// 本次登录是否与已有账号同 uid（合并更新而非新增）
    pub merged: bool,
    /// 合并时被更新的已有账号名（merged=false 时为 None）
    pub existing_name: Option<String>,
}

/// 短请求 Agent（项目未启用 ureq 的 proxy-from-env feature，Agent 默认直连）
fn short_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(120))
        .max_idle_connections(20)
        .max_idle_connections_per_host(20)
        .build()
}

/// 交换/用户信息请求 Agent（F-78 批次 3 抓包调试）：
/// 默认与 short_agent 同款直连；设置环境变量 AIWORK_OAUTH_DEBUG_PROXY（值如
/// `127.0.0.1:8899`，即本软件 MITM 代理端口）时改走该代理并信任本地 CA
/// （%APPDATA%/AIWorkAssistant/certs/ca.crt，目录解析与 state.rs::new 同源），
/// ExchangeToken/GetUserInfo 流量落入代理日志（api.trae.com.cn 已默认入抓包域名），
/// 供抓包固化 client_secret 校验行为与 refresh_token 轮换语义。
/// 仅影响 OAuth 交换链路，签到/续期等其余直连请求不受影响。
fn exchange_agent() -> Result<ureq::Agent, String> {
    let addr = std::env::var("AIWORK_OAUTH_DEBUG_PROXY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(addr) = addr else {
        return Ok(short_agent());
    };
    // 调试代理容错（2026-09-16 实测）：设置了调试代理但尚未启动过代理（CA 未生成）
    // 时降级直连并记日志，不阻断登录闭环；只有 CA 存在但损坏才视为错误
    let dir = data_dir_of();
    let ca_path = dir.as_ref().map(|d| d.join("certs").join("ca.crt"));
    let ca_pem = match ca_path.as_deref().and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(p) => p,
        None => {
            if let Some(d) = dir.as_ref() {
                fs_utils::app_log(
                    d,
                    "[OAuth] AIWORK_OAUTH_DEBUG_PROXY 已设置但本地 CA 缺失/读取失败，交换请求降级直连；如需抓包请先启动一次代理生成证书",
                );
            }
            return Ok(short_agent());
        }
    };
    let der = pem_cert_der(&ca_pem)?;
    let mut roots = ureq::rustls::RootCertStore::empty();
    roots
        .add(ureq::rustls::pki_types::CertificateDer::from(der))
        .map_err(|e| format!("本地 CA 载入失败: {e}"))?;
    let config = ureq::rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(120))
        .max_idle_connections(4)
        .proxy(
            ureq::Proxy::new(&addr)
                .map_err(|e| format!("AIWORK_OAUTH_DEBUG_PROXY 值无效（{addr}）: {e}"))?,
        )
        .tls_config(std::sync::Arc::new(config))
        .build())
}

/// PEM(CERTIFICATE) → DER（与 device_proxy/ca.rs::pem_to_der 同实现，避免跨模块 pub 暴露）
fn pem_cert_der(pem: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    let body = pem
        .split("-----BEGIN CERTIFICATE-----")
        .nth(1)
        .and_then(|s| s.split("-----END CERTIFICATE-----").next())
        .ok_or_else(|| "本地 CA 文件缺少 CERTIFICATE PEM 块".to_string())?;
    let cleaned: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|e| format!("本地 CA base64 解码失败: {e}"))
}

/// 生成随机 hex 字符串。
/// 熵源：OS CSPRNG（Web 化改造后统一走 rand::rngs::OsRng，跨平台安全随机；桌面版
/// 为 Windows BCryptGenRandom 系统首选 RNG）。旧 LCG 以时间戳作种子，输出可预测，
/// 不适合 OAuth state / PKCE verifier / nonce 等安全场景（审查 P1-6）——
/// 已移除：CSPRNG 失败直接 panic（系统熵池不可用时继续只会产生可预测输出，
/// 等同把授权码暴露给可猜 state 的劫持者），不再静默降级。
/// panic 形态决策留档（上游 8abfe92 改 Err 上抛的本地等价性论证）：调用点均处于
/// cmd_bridge spawn_blocking / tokio 任务内，panic 被捕获转为命令错误响应（不悬挂、
/// 不崩进程），OAuth 轮询另有 310s 看门狗兜底 done 事件——与 Err 上抛行为等价，
/// 而全链路（oauth_get_login_url/pkce_pair 等返回结构体）无现成 Result 通道，
/// 强改签名只会催生同义 expect。熵池不可用属系统级故障（TLS 亦不可用）。
pub fn random_hex(len: usize) -> String {
    use rand::RngCore;
    let mut bytes = vec![0u8; len.div_ceil(2)];
    if let Err(e) = rand::rngs::OsRng.try_fill_bytes(&mut bytes) {
        panic!("OsRng 失败（{e}）：系统熵池不可用，拒绝降级为可预测随机");
    }
    let mut out = String::with_capacity(len);
    for b in bytes {
        if out.len() >= len {
            break;
        }
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
        if out.len() >= len {
            break;
        }
        out.push(char::from_digit((b & 0xF) as u32, 16).unwrap_or('0'));
    }
    out
}

/// OAuth 登录设备标识（F-78 批次 3）：持久化于 data/oauth_device.json。
/// 原实现每次随机生成 machine_id/device_id，与 device_map.json 的账号稳定伪设备漂移，
/// OAuth 换发的 JWT 绑定设备与签到用设备不一致，存在被服务端判定异动/顶替的风控隐患。
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct OAuthDevice {
    pub machine_id: String,
    pub device_id: String,
    /// 上游归一化设备绑定 ID（交换成功后响应 Result.BoundDeviceID）。
    /// 刷新时必须用此值做请求 DeviceID，否则新端点 20403 Token device not match。
    #[serde(default)]
    pub bound_device_id: Option<String>,
}

/// 读取（缺失则生成并写回）本机稳定的 OAuth 设备标识。
/// device_id 优先对齐 device_map.json 已有条目（登录前无法预知账号，取 user_id 字典序
/// 最小的条目作为本机基准，保证不再每次随机）；machine_id 无对应字段，首次随机后固定。
/// 注意：不回写 device_map.json——DeviceEntry 三元组（device_id/market_user_id/session_id）
/// 与 OAuth 二元组字段语义不同，部分写入会破坏签到脚本的完整三元组假设。
fn load_or_create_oauth_device(state: &AppState) -> OAuthDevice {
    // SQLite 化（P2）：oauth_device.json → kv `oauth_device`
    let store = crate::store::db(&state.data_dir);
    // R1 写回链 fail-closed（审查 M）：读失败折 Default 会让下面「随机再生 →
    // 立即 kv_set」把随机身份持久化，本机 OAuth 设备身份静默漂移（DeviceProof /
    // 20403 类校验失配）。读失败时本进程只使用临时身份（icube 凭证优先、其余
    // 随机补齐、一律不落盘），下次读成功即恢复稳定身份；kv 键不存在或内容损坏
    // 仍按首次/自愈口径生成并落盘（旧值本就不可恢复）。
    let (mut dev, read_failed) = match store.kv_get_raw_checked("oauth_device") {
        Err(e) => (OAuthDevice::default(), Some(e)),
        Ok(None) => (OAuthDevice::default(), None),
        Ok(Some(raw)) => match serde_json::from_str::<OAuthDevice>(&raw) {
            Ok(d) => (d, None),
            Err(e) => {
                // 第四轮审查 L：损坏再生此前静默——落一条日志区分「首次」与
                // 「损坏自愈再生」（与 persist_bound/rollback 的损坏留痕纪律对齐）
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("oauth_device 内容损坏（不可解析），按自愈口径再生并落盘覆盖: {e}"),
                );
                (OAuthDevice::default(), None)
            }
        },
    };
    if let Some(e) = &read_failed {
        fs_utils::app_log(
            &state.data_dir,
            &format!("oauth_device 读基线失败，本次登录使用临时设备身份（不落盘，防随机身份持久化漂移）：{e}"),
        );
    }
    // device_id 首选 icube 设备凭证（F-78 DeviceProof）：签名私钥与 icube-dc
    // deviceId 绑定，登录 URL 的 device_id 必须与之同源，否则服务端 20403/20405；
    // 恒覆盖旧值（旧值是随机/device_map 对齐的，与私钥不匹配）
    if let Some(cred) = icube_device_creds(&state.data_dir).first() {
        if dev.device_id != cred.device_id {
            dev.device_id = cred.device_id.clone();
            if read_failed.is_none() {
                let _ = store.kv_set("oauth_device", &dev);
            }
        }
    }
    if dev.machine_id.is_empty() || dev.device_id.is_empty() {
        if dev.device_id.is_empty() {
            let map: DeviceMap = crate::store::docs::device_map_load(&crate::store::db(&state.data_dir));
            if let Some((_, entry)) = map.iter().min_by_key(|(k, _)| k.as_str()) {
                if !entry.device_id.is_empty() {
                    dev.device_id = entry.device_id.clone();
                }
            }
        }
        if dev.machine_id.is_empty() {
            dev.machine_id = random_hex(32);
        }
        if dev.device_id.is_empty() {
            dev.device_id = (0..15)
                .map(|_| {
                    let n = (random_hex(2).chars().next().unwrap() as u8).wrapping_rem(10);
                    (b'0' + n) as char
                })
                .collect();
        }
        // 写回失败不阻断登录（下次重新生成，仅损失一次稳定性）；读基线失败时
        // 不落盘（见上，防随机身份持久化漂移）
        if read_failed.is_none() {
            let _ = store.kv_set("oauth_device", &dev);
        }
    }
    dev
}

// ── 凭证轮转（issue #76：服务端每设备账号绑定数上限）────────────────────────
//
// 服务端按 device_id 统计账号绑定数，超限后该设备上新登录的账号能换到 token
// 但所有使用类接口被拒（「该设备绑定的账户数量已达上限」）。历史实现登录/刷新
// 恒用 icube_device_creds().first()，所有 OAuth 账号在服务端全部绑到同一台设备。
// 本机各 Trae 客户端（Trae CN / TRAE SOLO CN / Trae / Trae Work）各有一套独立
// 凭证，按「已绑定账号数最少」轮转选择即可成倍分散绑定上限。
// Web-only 容器部署无本机客户端凭证时使用 per-account synthetic 身份。

/// 按 device_id 查找凭证：本机真实客户端凭证优先，其次按 uid 持久化的 synthetic
/// 凭证。DeviceInfo/DeviceProof 的设备与签名私钥必须同源，20403/20405 实测拒绝；
/// 匹配不到返回 None 由调用方按协议变体处理。
fn find_cred_by_device(
    state: &AppState,
    device_id: &str,
) -> Option<crate::icube_auth::DeviceCredential> {
    let store = crate::store::db(&state.data_dir);
    // OAuth 登录窗口内，pending synthetic 身份尚未绑定 uid（uid 要等 JWT 解析后才
    // 可知），必须先按 pending 设备 ID 直接命中，供 AuthCode/DeviceInfo 交换使用。
    let pending: serde_json::Value = store.kv_get(&format!("{}pending", SYNTHETIC_DEVICE_KEY_PREFIX));
    if let Some(cred) = crate::icube_auth::device_credential_from_json(&pending)
        .filter(|c| c.device_id == device_id)
    {
        return Some(cred);
    }
    let cred = icube_device_creds(&state.data_dir)
        .iter()
        .find(|c| c.device_id == device_id)
        .cloned();
    if cred.is_some() {
        return cred;
    }
    let map = crate::store::docs::device_map_load(&store);
    let uid = map
        .iter()
        .find(|(_, e)| e.device_id == device_id)
        .map(|(uid, _)| uid.clone())?;
    let saved: serde_json::Value = crate::store::db(&state.data_dir)
        .kv_get(&format!("{SYNTHETIC_DEVICE_KEY_PREFIX}{uid}"));
    crate::icube_auth::device_credential_from_json(&saved).filter(|c| c.device_id == device_id)
}

/// 统计本机各凭证设备的账号绑定数（轮转选择依据，纯函数供单测）：
/// - device_map 条目 device_id 命中凭证 → 计入该凭证
/// - 伪设备条目（derive/代理捕获）或无条目账号 → 计入首个凭证：历史 OAuth
///   登录/刷新恒用首个凭证，服务端绑定即在它；伪设备条目多为签到路径落盘的
///   派生设备（get_device_for），其账号的 server 侧绑定仍是首个凭证。手动导入
///   账号被高估计入首凭证仅影响轮转起点（多避让），无风险
fn credential_binding_counts(
    creds: &[crate::icube_auth::DeviceCredential],
    map: &DeviceMap,
    account_uids: &[Option<String>],
) -> std::collections::HashMap<String, usize> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let Some(first) = creds.first() else {
        return counts;
    };
    let cred_ids: std::collections::HashSet<&str> =
        creds.iter().map(|c| c.device_id.as_str()).collect();
    for uid in account_uids.iter().flatten() {
        let target = match map.get(uid) {
            Some(e) if cred_ids.contains(e.device_id.as_str()) => e.device_id.as_str(),
            _ => first.device_id.as_str(),
        };
        *counts.entry(target.to_string()).or_insert(0) += 1;
    }
    counts
}

/// 轮转候选下标选择（负面标记过滤 + 最小绑定数，纯函数供 select_login_device 与单测共用）：
/// 被负面标记（saturated）的凭证整体退出候选、不参与最小绑定数比较（issue #270——
/// 本地计数仅基于 device_map 估计，感知不到 IDE 内登录/历史版本积累的服务端绑定，
/// 标记即服务端确认超限，即使本地计数为 0 也跳过）；其余取绑定数最少者（并列取
/// 凭证表序靠前者，保证同状态选择稳定）；候选为空（全部被标记或无凭证）→ None，
/// 调用方走 synthetic 生成路径
fn select_rotation_index(
    creds: &[crate::icube_auth::DeviceCredential],
    counts: &std::collections::HashMap<String, usize>,
    saturated: &std::collections::HashSet<String>,
) -> Option<usize> {
    creds
        .iter()
        .enumerate()
        .filter(|(_, c)| !saturated.contains(&c.device_id))
        .min_by_key(|(i, c)| (counts.get(&c.device_id).copied().unwrap_or(0), *i))
        .map(|(i, _)| i)
}

/// 选定本次登录使用的设备：本机有凭证时取「已绑定账号数最少」的一套
///（issue #76 轮转），machine_id 取凭证自带值（与 ExchangeToken DeviceInfo
/// .MachineID 同源，对齐真实客户端 URL 参数 = telemetry.machineId）；服务端确认
/// 绑定超限的凭证被负面标记跳过（issue #270，即使本地计数为 0），全部被标记或
/// Web-only 无本机凭证时为本次登录生成 synthetic 身份
fn select_login_device(state: &AppState) -> (String, String) {
    let creds = icube_device_creds(&state.data_dir);
    if !creds.is_empty() {
        let store = crate::store::db(&state.data_dir);
        let map = crate::store::docs::device_map_load(&store);
        let uids: Vec<Option<String>> = crate::vault::load_accounts(state)
            .accounts
            .iter()
            .map(|a| a.user_id.clone())
            .collect();
        let counts = credential_binding_counts(creds, &map, &uids);
        // issue #270：负面标记凭证整体退出候选（过滤口径见 select_rotation_index）
        let saturated = saturated_device_ids(state);
        if let Some(cred) = select_rotation_index(creds, &counts, &saturated).map(|i| &creds[i]) {
            return (cred.device_id.clone(), cred.machine_id.clone());
        }
    }
    // Web-only 兜底不再是全局单设备：本机无客户端凭证时，每次 OAuth 会话生成
    // 一套合成身份（等价每次在“新本机”上重新安装 IDE 登录）。身份在 oauth_login
    // 成功拿到 uid 后持久化，避免登录前未知 uid 导致所有账号共享同一台设备。
    match generate_and_persist_login_device(state) {
        Ok(cred) => (cred.device_id, cred.machine_id),
        Err(e) => {
            fs_utils::app_log(&state.data_dir, &format!("OAuth: 合成设备身份生成失败: {e}"));
            let dev = load_or_create_oauth_device(state);
            (dev.device_id, dev.machine_id)
        }
    }
}

/// 为当前 OAuth 登录会话生成一套合成设备身份。只生成/暂存，不绑定账号；
/// 绑定发生在 oauth_login 成功解析 uid 后。
fn generate_and_persist_login_device(
    state: &AppState,
) -> Result<crate::icube_auth::DeviceCredential, String> {
    let cred = crate::icube_auth::generate_synthetic_device_credential(OAUTH_PAGE_APP_VERSION)?;
    let json = serde_json::to_value(&cred)
        .map_err(|e| format!("合成设备身份序列化失败: {e}"))?;
    let key = format!("{}pending", SYNTHETIC_DEVICE_KEY_PREFIX);
    crate::store::db(&state.data_dir)
        .kv_set(&key, &json)
        .map_err(|e| format!("合成设备身份写入失败: {e}"))?;
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "OAuth: 本机无 Trae 客户端凭证，已为登录会话生成合成设备身份（device_id={}，来源 synthetic）",
            tail8(&cred.device_id)
        ),
    );
    Ok(cred)
}

/// 无在途会话（重启后粘贴回调）时的 fallback 设备：Web-only 无本机凭证时优先复用
/// 登录 URL 签发时持久化的 pending 合成身份（跨重启存活，与授权 URL device_id 同源），
/// 避免重新生成覆盖旧身份导致交换设备与授权会话漂移；pending 缺失或桌面有本机
/// 凭证时按既有轮转规则重选（Web-only 下会生成新 pending 覆盖旧值，此时旧身份已
/// 无法与本次回调对应，属可接受损失）
fn fallback_login_device_id(state: &AppState) -> String {
    if icube_device_creds(&state.data_dir).is_empty() {
        let store = crate::store::db(&state.data_dir);
        let pending: serde_json::Value =
            store.kv_get(&format!("{}pending", SYNTHETIC_DEVICE_KEY_PREFIX));
        if let Some(cred) = crate::icube_auth::device_credential_from_json(&pending) {
            return cred.device_id;
        }
    }
    select_login_device(state).0
}

fn take_pending_login_device(
    state: &AppState,
    device_id: &str,
) -> Option<crate::icube_auth::DeviceCredential> {
    let key = format!("{}pending", SYNTHETIC_DEVICE_KEY_PREFIX);
    let store = crate::store::db(&state.data_dir);
    let saved: serde_json::Value = store.kv_get(&key);
    let cred = crate::icube_auth::device_credential_from_json(&saved)?;
    if cred.device_id != device_id {
        return None;
    }
    if store.kv_delete(&key).is_err() {
        // 删除失败不转正：账号 device_map 已回写该设备但 per-account 凭证缺失，
        // 后续 refresh 将失配，落日志供溯源（审查修复）
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "OAuth: pending 合成身份删除失败（device_id={}），账号身份未转正，后续刷新可能失配",
                tail8(device_id)
            ),
        );
        return None;
    }
    Some(cred)
}

pub(crate) fn persist_account_synthetic_device(
    state: &AppState,
    uid: &str,
    cred: &crate::icube_auth::DeviceCredential,
) -> Result<(), String> {
    fs_utils::ensure_uid_safe(uid)?;
    let json = serde_json::to_value(cred)
        .map_err(|e| format!("合成设备身份序列化失败: {e}"))?;
    crate::store::db(&state.data_dir)
        .kv_set(&format!("{SYNTHETIC_DEVICE_KEY_PREFIX}{uid}"), &json)
        .map_err(|e| format!("合成设备身份写入失败: {e}"))
}

pub(crate) fn remove_account_synthetic_device(state: &AppState, uid: &str) {
    if fs_utils::ensure_uid_safe(uid).is_err() {
        return;
    }
    let _ = crate::store::db(&state.data_dir)
        .kv_delete(&format!("{SYNTHETIC_DEVICE_KEY_PREFIX}{uid}"));
}

// ── 设备绑定上限负面标记（issue #270，移植 main 007ef7bc / 30f92669）─────────
//
// 服务端按 device_id 统计账号绑定数，超限后该设备上的账号能换到 token 但使用类
// 接口全拒（issue #76 行为）。本地轮转计数仅基于 device_map 估计，感知不到 IDE 内
// 登录/历史版本积累的服务端绑定——本地以为「绑定数 0」的凭证可能实际已满。签到/
// 积分查询命中绑定上限错误时，把请求携带的 device_id 记入负面标记（kv，device_id
// → 命中日期），轮转决策跳过该凭证（即使本地计数为 0），新登录改走 per-uid
// synthetic 身份。用户在 Trae 客户端解绑账号释放配额后，标记不自动清除（轮转继续
// 走 synthetic，不影响可用性）；如需复用真实凭证可在数据库 kv 中删除该键。

/// 负面标记存储键：HashMap<device_id, 首次命中日期 yyyy-MM-dd>
const DEVICE_SATURATED_KEY: &str = "oauth_device_saturated";

/// device_id 日志脱敏（docker 批审查修复）：完整 id 落日志属隐私面（与 vault key、
/// token 同级），仅保留尾 8 位排障可用。chars() 迭代截取而非字节切片——device_id
/// 理论可含多字节字符，`&s[n-8..]` 在 UTF-8 边界外会 panic
fn tail8(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - 8).collect();
    format!("…{tail}")
}

/// 签到/积分查询命中「设备绑定上限」时调用：识别特征词后把请求设备记入负面标记。
/// 幂等（先读后判：已标记的设备不再重复告警/写入，超限持续期间不刷屏）；
/// 写入失败显式落日志留痕（下次命中重新写入）。
/// 回退归属（移植 main a64f0157 审查 a）：签到侧上报的 device_id 多为 uid 派生
/// 伪设备，永不命中真实凭证 → saturated 集合永远拦不住真实凭证、轮转仍会把已满
/// 的首凭证选给新登录。与 credential_binding_counts 统计口径一致：device_id 不在
/// 本机真实凭证集合内时回退标记首个真实凭证（服务端按真实凭证计数，绑定就在它）；
/// 回退动作落日志留痕。本机无真实凭证时才按原样记录上报值。
pub(crate) fn note_device_limit_hit(state: &AppState, device_id: &str, message: &str) {
    if device_id.is_empty() || !crate::tasks::trae_checkin::is_device_limit_message(message) {
        return;
    }
    let store = crate::store::db(&state.data_dir);
    // 先读后判（审查 b）：已标记（含回退归属键）快速跳过——幂等命中不再走
    // kv_update 事务与告警日志，避免超限持续期间每轮签到刷屏
    let existing: std::collections::HashMap<String, String> = store.kv_get(DEVICE_SATURATED_KEY);
    // 归属目标：请求设备非本机真实凭证 → 回退首个真实凭证（与统计/轮转口径一致）。
    // 告警日志只看归属键是否已标记（main 审查 M 修复：原条件含 device_id 前半恒
    // 真——派生/伪设备永远不进标记集合，即使归属键已标记快速路径早退，日志也先
    // 打一条，稳态下每轮命中刷屏且文案声称「回退标记」实际什么都没写）
    let creds = icube_device_creds(&state.data_dir);
    let is_real_cred = creds.iter().any(|c| c.device_id == device_id);
    let target = if is_real_cred {
        device_id.to_string()
    } else {
        match creds.first() {
            Some(first) => {
                if !existing.contains_key(&first.device_id) {
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!(
                            "OAuth: 设备绑定上限命中 device={}（派生/伪设备，非本机凭证）——\
                             按绑定统计口径回退标记首个真实凭证 {}",
                            tail8(device_id),
                            tail8(&first.device_id)
                        ),
                    );
                }
                first.device_id.clone()
            }
            None => device_id.to_string(), // 本机无真实凭证：按上报原样记录
        }
    };
    if existing.contains_key(&target) {
        return; // 已标记（快速路径）：不重复告警、不写盘
    }
    let since = chrono::Local::now().format("%Y-%m-%d").to_string();
    // 原子读-改-写（kv_update 事务纪律）：签到任务可由 CLI 与服务进程并发
    // 执行，两段式 kv_get→kv_set 会以后写者旧快照整体覆盖丢键。
    // 注（main 审查 e 如实描述）：store::kv_update 在进闭包前会把非对象存量归一化为空
    // 对象（自愈语义），下方 Err 分支按当前实现不可达，仅作防御保留——若未来
    // store 层去掉归一化，此处仍能 fail-closed 防整键覆写。
    let marked = store.kv_update(DEVICE_SATURATED_KEY, |v| {
        let obj = match v.as_object_mut() {
            Some(o) => o,
            None => {
                return Err::<bool, String>("设备负面标记存量值非对象".to_string());
            }
        };
        if obj.contains_key(&target) {
            return Ok(false); // 幂等：已标记（并发方先写）
        }
        obj.insert(
            target.clone(),
            serde_json::Value::String(since.clone()),
        );
        Ok(true)
    });
    // 尾 8 位脱敏统一走自由函数 tail8（docker 批审查修复）：chars() 迭代截取而非
    // 字节切片，防 `&s[n-8..]` 在 device_id 含多字节字符时落在 UTF-8 边界外 panic
    match marked {
        Ok(()) => {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "OAuth: 设备 {} 服务端绑定已达上限，已负面标记（轮转跳过，新登录走 synthetic 设备身份）",
                    tail8(&target)
                ),
            );
        }
        Err(e) => {
            // 写入失败显式留痕（审查 b）：静默会让标记丢失后轮转继续把已满凭证
            // 选给新登录，下次命中可重新写入但故障期不可观测；设备号同样尾 8 位脱敏
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "OAuth: 设备 {} 负面标记写入失败（轮转暂不跳过，下次命中重试）: {e}",
                    tail8(&target)
                ),
            );
        }
    }
}

/// 已负面标记的设备集合（轮转决策消费）
fn saturated_device_ids(state: &AppState) -> std::collections::HashSet<String> {
    // checked 读（2026-12-16 三轮审查 L-3）：kv_get 读失败折空 set 会让已标记
    // 凭证静默重回轮转候选——降级方向等价旧行为（fail-open，无数据破坏），但
    // 必须留痕可观测，与 random_checkin 冷却表降级告警同口径
    match crate::store::db(&state.data_dir).kv_get_raw_checked(DEVICE_SATURATED_KEY) {
        Ok(raw) => raw
            .and_then(|s| serde_json::from_str::<std::collections::HashMap<String, String>>(&s).ok())
            .unwrap_or_default()
            .into_keys()
            .collect(),
        Err(e) => {
            fs_utils::app_log(
                &state.data_dir,
                &format!("OAuth: 设备负面标记读取失败（降级为无标记，已标记设备本轮重回轮转候选）: {e}"),
            );
            std::collections::HashSet::new()
        }
    }
}

// ── 设备绑定分布统计（issue #270 账号页预警数据源）──────────────────────────

/// 单台设备的账号绑定分布（account_names 为用户自定义名，非敏感凭证）
#[derive(Serialize)]
pub struct DeviceBindingStat {
    pub device_id: String,
    /// real=本机真实客户端凭证 / synthetic=per-uid 合成身份 / derived=派生或捕获伪设备
    pub source: String,
    pub bound_accounts: usize,
    pub account_names: Vec<String>,
    /// 服务端确认绑定超限（负面标记，轮转跳过）
    pub saturated: bool,
    pub saturated_since: Option<String>,
}

/// 设备绑定分布统计：按本机真实凭证 / per-uid synthetic / 派生伪设备三类归组。
/// 计数口径与轮转决策（credential_binding_counts）一致：device_map 无条目账号计入
/// 首个真实凭证（历史版本 OAuth 登录恒用首个凭证，服务端绑定即在它）。
/// pub 供 server crate cmd_bridge 注册为 device_binding_stats 命令（docker 无
/// tauri command 宏层，main 的 #[tauri::command] 包装层不移植）
pub fn device_binding_stats_impl(state: &AppState) -> Vec<DeviceBindingStat> {
    let store = crate::store::db(&state.data_dir);
    let map = crate::store::docs::device_map_load(&store);
    let accounts = crate::vault::load_accounts(state);
    let sat: std::collections::HashMap<String, String> = store.kv_get(DEVICE_SATURATED_KEY);
    let creds = icube_device_creds(&state.data_dir);
    let cred_ids: std::collections::HashSet<&str> =
        creds.iter().map(|c| c.device_id.as_str()).collect();

    let mut by_device: std::collections::BTreeMap<String, DeviceBindingStat> = Default::default();
    // 真实凭证预置条目（绑定 0 也展示，前端据此呈现轮转可用性）
    for c in creds {
        by_device.insert(
            c.device_id.clone(),
            DeviceBindingStat {
                device_id: c.device_id.clone(),
                source: "real".into(),
                bound_accounts: 0,
                account_names: Vec::new(),
                saturated: sat.contains_key(&c.device_id),
                saturated_since: sat.get(&c.device_id).cloned(),
            },
        );
    }
    let first_cred = creds.first();
    for acc in &accounts.accounts {
        let Some(uid) = acc.user_id.as_deref() else {
            continue;
        };
        let name = acc.name.clone();
        let entry = map.get(uid);
        let (dev_id, source) = match entry {
            Some(e) if !e.device_id.is_empty() => {
                if cred_ids.contains(e.device_id.as_str()) {
                    (e.device_id.clone(), "real")
                } else {
                    let saved: serde_json::Value =
                        store.kv_get(&format!("{SYNTHETIC_DEVICE_KEY_PREFIX}{uid}"));
                    match crate::icube_auth::device_credential_from_json(&saved) {
                        Some(sc) if sc.device_id == e.device_id => (e.device_id.clone(), "synthetic"),
                        _ => (e.device_id.clone(), "derived"),
                    }
                }
            }
            // 无条目/空条目：历史 OAuth 恒用首个真实凭证登录（与轮转估计口径一致）
            _ => match first_cred {
                Some(c) => (c.device_id.clone(), "real"),
                None => continue,
            },
        };
        let slot = by_device.entry(dev_id.clone()).or_insert_with(|| DeviceBindingStat {
            device_id: dev_id.clone(),
            source: source.to_string(),
            bound_accounts: 0,
            account_names: Vec::new(),
            saturated: sat.contains_key(&dev_id),
            saturated_since: sat.get(&dev_id).cloned(),
        });
        slot.bound_accounts += 1;
        slot.account_names.push(name.clone());
        // derived 条目（签到路径 get_device_for 落盘的派生设备）同时计入首个真实
        // 凭证的绑定数——服务端真实绑定就在首凭证（与 credential_binding_counts
        // 轮转估计口径一致，2026-12 审查 H1）。此前统计只停留在派生设备行上，
        // 首凭证 bound_accounts≈0，账号页预警横幅阈值判定（source=real && >=10）
        // 在 issue #270 的实际受害场景下永不触发（移植 main 30f92669）
        if source == "derived" {
            if let Some(c) = first_cred {
                let est = by_device.entry(c.device_id.clone()).or_insert_with(|| DeviceBindingStat {
                    device_id: c.device_id.clone(),
                    source: "real".to_string(),
                    bound_accounts: 0,
                    account_names: Vec::new(),
                    saturated: sat.contains_key(&c.device_id),
                    saturated_since: sat.get(&c.device_id).cloned(),
                });
                est.bound_accounts += 1;
                est.account_names.push(format!("{name}（派生）"));
            }
        }
    }
    let mut out: Vec<DeviceBindingStat> = by_device.into_values().collect();
    out.sort_by(|a, b| {
        b.bound_accounts
            .cmp(&a.bound_accounts)
            .then_with(|| a.device_id.cmp(&b.device_id))
    });
    out
}

/// OAuth 登录成功后回写 device_map（issue #76 次因修复）：登录/交换签发的新 JWT
/// 绑定本次登录设备，签到/积分查询经 get_device_for/resolve_device 取 x-device-id
/// 必须与之同源——此前 OAuth 路径明确不回写，签到路径对无条目账号按 uid 派生另一台
/// 伪设备，2026-09 实测新 JWT 严格校验设备指纹时被拒（老 JWT 宽容放行掩盖了漂移）。
/// market_user_id/session_id 无本地来源：无既有条目时按 uid 派生补全三元组（派生
/// device_id 弃用）；已有条目保留原 market/session 值（不覆盖 device_proxy 捕获的
/// 真实三元组中的非关键字段），device_id 始终以最新登录设备为准（新 JWT 校验口径）
fn writeback_oauth_device(state: &AppState, uid: &str, device_id: &str) {
    if uid.is_empty() || device_id.is_empty() {
        return;
    }
    // 整表读-改-写互斥（审查 P5）：与签到路径 get_device_for 等写方共锁，
    // 防并发整表覆盖丢他账号条目
    let _dm = crate::store::docs::DEVICE_MAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let store = crate::store::db(&state.data_dir);
    // R1 写回链 fail-closed（审查 M）：读失败折空表会让空基线整表覆写清掉全部
    // 设备映射——回写本就「失败不阻断登录」，读失败同样放弃（留痕，下次登录重写）
    let mut map = match crate::store::docs::device_map_load_checked(&store) {
        Ok(m) => m,
        Err(e) => {
            fs_utils::app_log(
                &state.data_dir,
                &format!("[OAuth登录] device_map 读基线失败，放弃本次设备指纹回写（防空表整表覆写）：{e}"),
            );
            return;
        }
    };
    let entry = map.entry(uid.to_string()).or_insert_with(|| {
        let d = crate::commands::accounts::derive_device(uid);
        DeviceEntry {
            device_id: String::new(),
            market_user_id: d.market_user_id,
            session_id: d.session_id,
        }
    });
    if entry.device_id != device_id {
        entry.device_id = device_id.to_string();
        // 写回失败不阻断登录（下次登录重写，仅损失一次指纹同源）
        let _ = crate::store::docs::device_map_save(&store, &map);
        fs_utils::app_log(
            &state.data_dir,
            &format!("[OAuth登录] 回写 device_map[{uid}] device_id={}（JWT 与签到设备指纹同源）", tail8(device_id)),
        );
    }
}

/// 生成 PKCE code_verifier（RFC 7636：43-128 字符非 reserved 字符；hex 64字符合规）
/// 与 S256 code_challenge（BASE64URL-NOPAD(SHA256(verifier))）
fn pkce_pair() -> (String, String) {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let verifier = random_hex(64);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

/// 生成 OAuth 登录 URL（2026-09-16 抓包固化：对齐真实 Trae IDE 登录页参数形态）。
/// 旧形态（client_secret/app_id/response_type=code）会让授权页停在
/// cn_credits_billing_status 后无后续、不回跳；真实流程：
/// login_channel=native_ide → 页面前端调 GetPCAuthCode（绑定 PKCE challenge）→
/// 302 回 auth_callback_url，回调参数为 authCodeInfo（JSON）而非 refreshToken/code。
/// Web 粘贴回调模式（ADR-3）：服务端只构造并返回登录 URL，由用户在浏览器完成授权后
/// 粘贴回调 URL（不再打开浏览器/启动回环监听）。
pub fn oauth_get_login_url(state: &AppState) -> OAuthLoginUrl {
    // issue #76：登录设备 = 本机凭证中已绑定账号数最少的一套（分散服务端每设备
    // 绑定上限）；Web-only 无本机凭证时为本次登录生成 synthetic 身份
    let (device_id, machine_id) = select_login_device(state);
    // login_trace_id 兼作 CSRF 绑定值（抓包实证：授权页原样回传为回调 loginTraceID）
    let trace_id = random_hex(32);
    let (pkce_verifier, code_challenge) = pkce_pair();

    let hostname = login_page_hostname();
    let url = format!(
        "https://www.trae.cn/authorization?\
        login_version=1\
        &auth_from=trae\
        &login_channel=native_ide\
        &plugin_version={plugin_version}\
        &auth_type=local\
        &client_id={client_id}\
        &redirect=0\
        &login_trace_id={trace_id}\
        &auth_callback_url={redirect_uri}\
        &machine_id={machine_id}\
        &device_id={device_id}\
        &x_device_id={device_id}\
        &x_machine_id={machine_id}\
        &x_device_brand={hostname}\
        &x_device_type=windows\
        &x_os_version={os_version}\
        &x_env=\
        &x_app_version={app_version}\
        &x_app_type=stable\
        &code_challenge={code_challenge}\
        &code_challenge_method=S256\
        &channel_name=common",
        plugin_version = OAUTH_PAGE_PLUGIN_VERSION,
        client_id = oauth_client().client_id,
        trace_id = trace_id,
        redirect_uri = urlencoding::encode(OAUTH_REDIRECT_URI),
        machine_id = machine_id,
        device_id = device_id,
        hostname = urlencoding::encode(&hostname),
        os_version = urlencoding::encode("Windows"),
        app_version = OAUTH_PAGE_APP_VERSION,
        code_challenge = code_challenge,
    );

    // 记录本机登录会话（CSRF + PKCE + 会话设备）供回调校验/交换/回写使用
    {
        let mut guard = LAST_OAUTH_STATE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(PendingLogin { state: trace_id.clone(), pkce_verifier, device_id: device_id.clone() });
    }

    OAuthLoginUrl {
        url,
        state: trace_id,
        redirect_uri: OAUTH_REDIRECT_URI.to_string(),
    }
}

/// 解析 OAuth 回调 URL
pub fn oauth_parse_callback(
    state: &AppState,
    callback_url: String,
) -> Result<OAuthCallbackInfo, String> {
    // 回调 URL 格式：http://127.0.0.1:port/authorize?refreshToken=xxx&accessToken=xxx&userId=xxx&userName=xxx&avatar=xxx
    // 或可能带 code 参数需要交换
    let query_str = callback_url
        .split('?')
        .nth(1)
        .ok_or_else(|| "回调 URL 中缺少查询参数".to_string())?;

    let mut params: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for pair in query_str.split('&') {
        let mut kv = pair.splitn(2, '=');
        let key = kv.next().unwrap_or("").to_string();
        let value = kv.next().unwrap_or("").to_string();
        // URL decode
        let decoded = urlencoding::decode(&value)
            .map(|c| c.to_string())
            .unwrap_or(value);
        params.insert(key, decoded);
    }

    let user_id = params
        .get("userId")
        .or_else(|| params.get("user_id"))
        .or_else(|| params.get("UserID"))
        .cloned();

    let user_name = params
        .get("userName")
        .or_else(|| params.get("user_name"))
        .or_else(|| params.get("nickname"))
        .cloned();

    let avatar = params.get("avatar").cloned();

    // 抓包固化（2026-09-16）主路径：授权页 native_ide 流程 302 回调携带
    // authCodeInfo=<URL编码JSON>{"AuthCode","ExpireAt","ExpireDuration"} 与
    // userInfo=<JSON>{"UserID","ScreenName","AvatarUrl",...}、loginTraceID、host、
    // userRegion——从这两个 JSON 里补全身份信息（免调 GetUserInfo）
    let mut auth_code: Option<String> = None;
    if let Some(raw) = params.get("authCodeInfo") {
        let v: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| format!("authCodeInfo 解析失败（{e}）：授权页回调格式异常"))?;
        let code = v
            .get("AuthCode")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("authCodeInfo 中缺少 AuthCode 字段")?
            .to_string();
        auth_code = Some(code);
    }
    if let Some(raw) = params.get("userInfo") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
            if user_id.is_none() {
                if let Some(uid) = v.get("UserID").and_then(|x| x.as_str()) {
                    params.insert("UserID".into(), uid.to_string());
                }
            }
            if let Some(name) = v
                .get("ScreenName")
                .or_else(|| v.get("NickName"))
                .and_then(|x| x.as_str())
            {
                params.insert("userName".into(), name.to_string());
            }
            if let Some(ava) = v.get("AvatarUrl").and_then(|x| x.as_str()) {
                params.insert("avatar".into(), ava.to_string());
            }
        }
    }
    // 上面 params 插入后重新取值（保持下游逻辑单一出口）
    let user_id = params.get("UserID").cloned().or(user_id);
    let user_name = params.get("userName").cloned().or(user_name);
    let avatar = params.get("avatar").cloned().or(avatar);

    // 会话快照单次 lock（docker 批审查修复，TOCTOU）：原 loginTraceID 匹配、
    // authCode 缺失判定、refreshToken 直传判定三处独立 lock LAST_OAUTH_STATE，
    // 两次 lock 之间并发 oauth_login 覆盖/清空会话会让分支间判定不一致（竞窗内
    // 直传回调被放行绕过「在途会话必须携带 loginTraceID」防线）。入口取整份
    // 快照后三分支全部读快照判定，判定面原子一致。
    // 已知取舍（对抗审查披露）：快照为 None 时，判定与请求处理期间并发签发的
    // 新会话不会被本回调感知（旧版二次 lock 反而可拒）——该方向窗口为亚毫秒级、
    // 直传路径前置显式 UI 动作，实质风险可忽略；换取的是有会话场景下不再被
    // 并发清空竞窗放行（安全主方向 fail-closed）
    let snapshot = LAST_OAUTH_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .map(|p| (p.state, p.pkce_verifier, p.device_id));
    let issued_state = snapshot.as_ref().map(|(s, _, _)| s.clone());

    // CSRF 校验（抓包固化：state 已不适用，native_ide 流程回调不回传 state，改用
    // loginTraceID 双向绑定——授权页把 login_trace_id 原样回传为 loginTraceID）。
    // 本进程签发过登录会话且回调携带 loginTraceID 时两者必须一致；回调不带
    // loginTraceID 或本进程未签发过（重启后粘贴回调）时保持宽容，不阻断正常登录。
    if let Some(cb_trace) = params.get("loginTraceID").or_else(|| params.get("login_trace_id")) {
        if let Some(expected) = issued_state.as_deref() {
            if !expected.is_empty() && cb_trace != expected {
                return Err("OAuth loginTraceID 校验失败：回调 URL 与本机发起的登录请求不匹配（可能为伪造或重放），已拒绝".into());
            }
        }
    } else if auth_code.is_some() {
        // 新流程回调必带 loginTraceID：缺失且本机有在途会话时视为不匹配
        if issued_state.is_some() {
            return Err("OAuth 回调缺少 loginTraceID，无法确认与本机登录请求的对应关系，已拒绝".into());
        }
    }

    // refreshToken 直传路径 CSRF 校验（移植 main a64f0157 审查 d）：无 loginTraceID
    // 且无 authCode 的 refreshToken 直传此前完全跳过 CSRF 匹配——诱导粘贴可把
    // 攻击者回调注入受害者账号库。对齐 loginTraceID 同强度校验：
    // - 本机有在途会话：直传回调（老形态）同样不回传 loginTraceID/state，无从
    //   匹配 → 拒绝（与 authCode 缺失分支同口径：新会话签发后老形态直传不被信任，
    //   重新走「打开登录页」流程即可）
    // - 本机无在途会话（重启后粘贴回调兜底场景）：无会话可匹配，退而要求仅显式
    //   UI 手动粘贴动作可触发（本命令仅由前端 OAuth 登录弹框的「手动完成登录」
    //   动作与回调粘贴入口调用，均为显式登录动作），并落审计日志留痕
    let is_refresh_direct = auth_code.is_none()
        && params.get("loginTraceID").or_else(|| params.get("login_trace_id")).is_none()
        && params.get("refreshToken").or_else(|| params.get("refresh_token")).is_some();
    if is_refresh_direct {
        if issued_state.is_some() {
            // 拒绝路径同样留痕（审查 L-1）：受理路径有审计日志而拒绝静默，伪造/重放
            // 尝试不可观测——落日志后仍 Err 拒绝
            fs_utils::app_log(
                &state.data_dir,
                "OAuth 审计：refreshToken 直传回调被拒绝（本机存在在途登录会话，回调未携带 loginTraceID，疑似伪造/重放）",
            );
            return Err(
                "OAuth 直传回调校验失败：本机存在在途登录会话，但回调未携带 loginTraceID，\
                 无法确认与本机登录请求的对应关系（可能为伪造或重放），已拒绝——\
                 请从「打开登录页」重新走一遍授权流程"
                    .into(),
            );
        }
        fs_utils::app_log(
            &state.data_dir,
            "OAuth 审计：refreshToken 直传回调（无在途会话，手动粘贴兜底路径）已受理",
        );
    }

    // 无在途会话 fallback 设备入口一次性选定：会话快照的 device_id 优先，缺失时
    // 重新选择。AuthCode 交换与尾部 device_id 透传必须共用同一选择——两处若横跨
    // exchange_code（分钟级网络调用）独立选定，期间重叠登录会话整体覆盖写入
    // LAST_OAUTH_STATE，会让两处选中不同设备 → 实际交换设备与 device_map 回写/
    // 刷新交换设备错配。去重仅消除窗口期漂移（device_id 改读入口快照，同一原子判定面）
    let fallback_device = snapshot
        .as_ref()
        .map(|(_, _, d)| d.clone())
        .unwrap_or_else(|| fallback_login_device_id(state));

    let mut access_token = params
        .get("accessToken")
        .or_else(|| params.get("access_token"))
        .cloned();

    // 主路径（抓包固化）：authCodeInfo.AuthCode → ExchangeToken（带 PKCE verifier）。
    // 兼容路径：refreshToken 直传（老形态）、code 参数（标准授权码）
    let refresh_token = match params
        .get("refreshToken")
        .or_else(|| params.get("refresh_token"))
        .cloned()
    {
        Some(t) => t,
        None => {
            let code = auth_code
                .or_else(|| params.get("code").cloned())
                .ok_or_else(|| "回调 URL 中缺少 authCodeInfo/refreshToken 参数".to_string())?;
            let verifier = snapshot.as_ref().map(|(_, v, _)| v.clone());
            // 会话设备优先（登录 URL 签发时轮转选定）；无在途会话（重启后粘贴回调）
            // 用入口一次性选定的 fallback_device（与尾部透传共用，见上）
            let host = params
                .get("host")
                .cloned()
                .unwrap_or_else(|| "https://api.trae.com.cn".into());
            match exchange_code(&code, verifier.as_deref(), &fallback_device, &host, state) {
                Ok((at, rt)) => {
                    access_token = Some(at);
                    rt
                }
                Err(e) => {
                    return Err(format!(
                        "AuthCode 交换失败（{e}）；可复制完整回调 URL 与 app.log 中的交换诊断反馈排查，或改用手动登录兜底"
                    ));
                }
            }
        }
    };

    Ok(OAuthCallbackInfo {
        refresh_token,
        access_token,
        user_id,
        user_name,
        avatar,
        // 会话设备透传给 oauth_login：刷新交换与 device_map 回写共用同一台
        //（与 AuthCode 交换共用入口选定值，防分钟级交换窗口内两处漂移）
        device_id: Some(fallback_device),
        // 入口会话快照 state（loginTraceID）透传给 oauth_login：收尾 CAS 清理
        //（docker 批审查修复）——仅当在途会话仍为本回调对应会话时才清空，
        // 防分钟级交换窗口内误杀并发新签发的登录会话
        login_trace_id: issued_state,
    })
}

/// 用 AuthCode 交换 token。
/// 协议形态（2026-09-16 Trae CN main.js 逆向固化）：
/// - 端点：`${host}/trae/api/v3/oauth/ExchangeToken`（host 为授权页回传的 API 域）
/// - 请求体：{ClientID, AuthCode, CodeVerifier, DeviceInfo{...含 DevicePublicKey}, IDEVersion}
///   ——AuthCode 场景**不发 DeviceProof**（那是 refreshToken 刷新场景专属），
///   设备身份通过 DeviceInfo（DeviceID+DevicePublicKey）声明
/// - 请求头：仅 Content-Type + x-cloudide-token: ""（空串；真实客户端 m() 方法原样）
/// - 响应：Result.Token / Result.RefreshToken
/// 保留旧形态变体作兜底探测（协议固化验证后移除）。
/// 交换端点 host 白名单（审查 m9）：host 来自用户粘贴的回调 URL 参数，直接拼接为
/// ExchangeToken 端点——AuthCode + PKCE CodeVerifier 均属安全令牌，必须限定官方
/// API 域，防伪造回调把令牌发往任意第三方主机。host 口径与默认值
/// （OAUTH_EXCHANGE_URL，api.trae.com.cn 为主路径）一致。
const EXCHANGE_HOST_ALLOWLIST: [&str; 3] = ["api.trae.com.cn", "api.trae.cn", "api.trae.com"];

fn validate_exchange_host(host: &str) -> Result<(), String> {
    // 形如 "https://api.trae.com.cn"（可带路径/尾斜杠）；无 scheme 时按裸域处理
    let bare = host
        .split("://")
        .nth(1)
        .unwrap_or(host)
        .trim_end_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    let host_only = bare.rsplit('@').next().unwrap_or(bare).to_ascii_lowercase();
    let host_only = host_only.split(':').next().unwrap_or("");
    if EXCHANGE_HOST_ALLOWLIST.contains(&host_only) {
        Ok(())
    } else {
        Err(format!(
            "回调 URL 的 host 参数不在官方 API 域白名单内（{host_only}），已拒绝交换以防令牌外发"
        ))
    }
}

fn exchange_code(code: &str, verifier: Option<&str>, device_id: &str, host: &str, state: &AppState) -> Result<(String, String), String> {
    validate_exchange_host(host)?;
    let client_id = oauth_client().client_id.clone();
    let code_v = code.to_string();
    let verifier_v = verifier.unwrap_or("").to_string();
    let device_v = device_id.to_string();

    let mut variants: Vec<(String, String, serde_json::Value, bool)> = Vec::new();

    // issue #76：凭证按会话选定 device_id 匹配（DeviceInfo.DeviceID 与签名私钥必须
    // 同源）；匹配不到（无在途会话且回调粘贴等）回退首个凭证——历史行为
    let cred = find_cred_by_device(state, device_id);

    // 主变体（真实客户端形态）：DeviceInfo 对象 + IDEVersion，无 DeviceProof
    if let Some(ref cred) = cred {
        let pub_pem = crate::icube_auth::device_public_key_pem(&cred)
            .unwrap_or_default();
        let url = format!("{}/trae/api/v3/oauth/ExchangeToken", host.trim_end_matches('/'));
        variants.push((
            "ExchangeToken/DeviceInfo".into(),
            url,
            ureq::json!({
                "ClientID": client_id,
                "AuthCode": code_v,
                "CodeVerifier": verifier_v,
                "DeviceInfo": {
                    "DeviceID": cred.device_id,
                    "MachineID": cred.machine_id,
                    "PlatformCode": OAUTH_PAGE_PLATFORM_CODE,
                    "DeviceType": "PC",
                    "DeviceName": "",
                    "DeviceModel": "",
                    "ClientVersion": cred.app_version,
                    "DevicePublicKey": pub_pem,
                    "DeviceBrand": "",
                    "DeviceCPU": "",
                    "OSInfo": "",
                    "OSVersion": "",
                },
                "IDEVersion": cred.app_version,
            }),
            // 真实客户端 m("") 头形态：x-cloudide-token 必须带空串（F-70 实测缺失报 20403）
            true,
        ));
    }

    // 兜底：旧形态探测变体（DeviceProof 是 refreshToken 刷新场景的结构，AuthCode
    // 场景按逆向结论不应携带；保留以验证逆向结论，全部失败时错误码进 app.log）
    if let Some(ref cred) = cred {
        let proof_path_com = "/cloudide/api/v3/trae/oauth/ExchangeToken";
        for (fmt, tag_base, url) in [
            (
                crate::icube_auth::ProofSigFormat::P1363,
                "ExchangeToken/AuthCode+Proof",
                oauth_client().exchange_url.clone(),
            ),
            (
                crate::icube_auth::ProofSigFormat::Der,
                "ExchangeToken/AuthCode+Proof",
                oauth_client().exchange_url.clone(),
            ),
        ] {
            if let Ok(proof) = crate::icube_auth::device_proof(&cred, proof_path_com, &client_id, code, fmt) {
                variants.push((
                    format!("{}{}", tag_base, fmt.suffix()),
                    url.clone(),
                    ureq::json!({
                        "ClientID": client_id,
                        "AuthCode": code_v,
                        "CodeVerifier": verifier_v,
                        "DeviceID": cred.device_id,
                        "PlatformCode": OAUTH_PAGE_PLATFORM_CODE,
                        "DeviceProof": proof,
                    }),
                    true,
                ));
            }
        }
    }

    // 无 proof 兜底变体（旧形态对照）
    let mk = |tag: &str, auth_key: &str, url: String| {
        (
            tag.to_string(),
            url,
            ureq::json!({
                "ClientID": client_id,
                auth_key: code_v,
                "CodeVerifier": verifier_v,
                "DeviceID": device_v,
                "PlatformCode": OAUTH_PAGE_PLATFORM_CODE,
            }),
            false,
        )
    };
    variants.push(mk("ExchangeToken/AuthCode", "AuthCode", oauth_client().exchange_url.clone()));
    variants.push(mk("ExchangeToken/Code", "Code", oauth_client().exchange_url.clone()));

    let mut errs: Vec<String> = Vec::new();
    for (tag, url, payload, with_proof_header) in &variants {
        match try_exchange_variant(tag, url, payload.clone(), device_id, *with_proof_header, &state.data_dir) {
            Ok(t) => {
                fs_utils::app_log(&state.data_dir, &format!("[OAuth交换] 变体 {tag} 成功（协议固化前保留探测链）"));
                return Ok(t);
            }
            Err(e) => errs.push(format!("{tag}: {e}")),
        }
    }
    Err(format!("全部交换变体失败 → {}", errs.join(" | ")))
}

/// 本机 Trae 客户端 icube 设备凭证（进程内缓存；首次调用解析）。
/// 解析链：扫描本机 storage.json（桌面机真实凭证）。Web-only 容器无本机凭证时，
/// synthetic 身份由每次 OAuth 会话生成并按 uid 持久化；本函数只返回真实客户端
/// 凭证，防刷新/签到兜底到共享设备。data_dir 仅用于兼容既有进程级缓存注释。
fn icube_device_creds(_data_dir: &std::path::Path) -> &'static [crate::icube_auth::DeviceCredential] {
    static CREDS: std::sync::OnceLock<Vec<crate::icube_auth::DeviceCredential>> = std::sync::OnceLock::new();
    CREDS.get_or_init(|| {
        let extracted = crate::icube_auth::extract_device_credentials();
        if !extracted.is_empty() {
            return extracted;
        }
        // Web-only synthetic 身份按账号持久化，不再提供“全局首个凭证”作为刷新
        // 兜底。账号必须通过 device_map 命中自己的合成身份；未命中时返回空表，
        // 促使错误如实暴露，防止刷新/签到悄悄落回共享设备。
        Vec::new()
    })
}

/// 交换/刷新成功后回写上游归一化 BoundDeviceID（kv `oauth_device.bound_device_id`）：
/// 上游把本地声明 device_id 归一化为独立 BoundDeviceID 并与 Token 绑定，后续新端点
/// 刷新必须用它作 DeviceID（否则 20403 Token device not match）；值不变时跳过写盘。
fn persist_bound_device_id(data_dir: &std::path::Path, body: &serde_json::Value) {
    let Some(bound) = crate::fs_utils::dig(body, &["Result", "BoundDeviceID"])
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
    else {
        return;
    };
    let store = crate::store::db(data_dir);
    // R1 写回链 fail-closed（审查 M）：读失败或内容损坏（第三轮审查补：损坏折
    // Default 后整键写回 = 以「Default + 本次 bound_device_id」覆写，清掉已存的
    // machine_id/device_id）均放弃本次持久化；键缺失（首次）才按 Default 基线落盘
    let mut dev: OAuthDevice = match store.kv_get_raw_checked("oauth_device") {
        Ok(Some(raw)) => match serde_json::from_str(&raw) {
            Ok(d) => d,
            Err(e) => {
                fs_utils::app_log(
                    data_dir,
                    &format!("[OAuth] oauth_device 内容损坏（不可解析），放弃持久化 BoundDeviceID（防 Default+bound 整键覆写丢设备身份）：{e}"),
                );
                return;
            }
        },
        Ok(None) => OAuthDevice::default(),
        Err(e) => {
            fs_utils::app_log(
                data_dir,
                &format!("[OAuth] oauth_device 读基线失败，放弃持久化 BoundDeviceID（防整键覆写丢设备身份）：{e}"),
            );
            return;
        }
    };
    if dev.bound_device_id.as_deref() == Some(bound.as_str()) {
        return;
    }
    dev.bound_device_id = Some(bound.clone());
    let _ = store.kv_set("oauth_device", &dev);
    fs_utils::app_log(
        data_dir,
        &format!("[OAuth] 已持久化上游 BoundDeviceID={bound}（后续刷新优先用作 DeviceID）"),
    );
}

/// 单个交换变体尝试：脱敏日志（请求+响应全量）→ 设备头请求 → 火山信封错误解析 →
/// token 三级提取（容器精确键 → 全树深挖 → 键路径诊断）
fn try_exchange_variant(
    tag: &str,
    url: &str,
    payload: serde_json::Value,
    device_id: &str,
    with_proof_header: bool,
    data_dir: &std::path::Path,
) -> Result<(String, String), String> {
    {
        let mut masked = payload.clone();
        mask_sensitive(&mut masked);
        fs_utils::app_log(data_dir, &format!("[OAuth交换-请求:{tag}] {masked}"));
    }
    let mut req = exchange_agent()?
        .post(url)
        .set("content-type", "application/json")
        .set("accept", "*/*")
        // 设备头（F-70 情报：ExchangeToken 专属错误码 20403=Device not match /
        // 20405=Device proof required → 交换与设备绑定强相关，请求须携带设备标识）
        .set("x-device-id", device_id)
        .set("x-app-id", OAUTH_APP_ID)
        .set("x-platform-code", OAUTH_PAGE_PLATFORM_CODE);
    if with_proof_header {
        // F-70 实测：x-cloudide-token 必须为空字符串——带旧 token 报 20405，
        // 完全不带该头报 20403
        req = req.set("x-cloudide-token", "");
    }
    let resp = match req.send_json(payload) {
        Ok(r) => r,
        // 4xx/5xx：ureq 返回 Error::Status 且响应体仍可读——保留用于诊断
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(format!("请求失败: {e}")),
    };

    let body: serde_json::Value = match resp.into_json() {
        Ok(v) => v,
        Err(e) => return Err(format!("解析响应失败: {e}")),
    };
    {
        let mut masked = body.clone();
        mask_sensitive(&mut masked);
        fs_utils::app_log(data_dir, &format!("[OAuth交换-响应:{tag}] {masked}"));
    }

    // 火山引擎标准信封（2026-09-16 实测）：错误 ResponseMetadata.Error.{Code,Message,
    // StandardCode}；成功 ResponseMetadata + Result.{...}（对照 GetPCAuthCode 形态）
    if let Some((code, msg, std_code)) = volcano_error(&body) {
        if code != "0" {
            return Err(format!(
                "code={code}/{}: {}",
                std_code,
                if msg.is_empty() { "未知错误" } else { &msg }
            ));
        }
    }
    // 兼容旧解析（顶层 code/message 形态）
    let code_val = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
    if code_val != 0 {
        let msg = body.get("message").and_then(|v| v.as_str()).unwrap_or("未知错误");
        return Err(format!("code={code_val}: {msg}"));
    }

    // token 提取三级：Result/data/Data 容器精确键 → 全树深挖（键名变体大小写不敏感）→
    // 失败记键路径（脱敏不含值）
    const ACCESS_KEYS: &[&str] = &["AccessToken", "access_token", "token", "Jwt", "JWT"];
    const REFRESH_KEYS: &[&str] = &["RefreshToken", "refresh_token"];
    let container = body
        .get("Result")
        .or_else(|| body.get("data"))
        .or_else(|| body.get("Data"));
    if let Some(d) = container {
        let a = find_token_value(d, ACCESS_KEYS);
        let r = find_token_value(d, REFRESH_KEYS);
        if let (Some(a), Some(r)) = (a, r) {
            if !a.is_empty() && !r.is_empty() {
                persist_bound_device_id(data_dir, &body);
                return Ok((a, r));
            }
        }
    }
    match (
        find_token_value(&body, ACCESS_KEYS),
        find_token_value(&body, REFRESH_KEYS),
    ) {
        (Some(a), Some(r)) if !a.is_empty() && !r.is_empty() => {
            persist_bound_device_id(data_dir, &body);
            Ok((a, r))
        }
        _ => {
            let mut paths = Vec::new();
            collect_key_paths_public(&body, &mut paths);
            fs_utils::app_log(
                data_dir,
                &format!(
                    "[OAuth交换:{tag}] 响应未找到 Token 字段（无 Error 信封），响应键路径: {}",
                    paths.join(" | ")
                ),
            );
            Err("响应中未找到 AccessToken/RefreshToken 字段（键路径已记入 app.log）".to_string())
        }
    }
}

/// 火山引擎信封错误解析（2026-09-16 实测形态）：
/// `ResponseMetadata.Error.{Code,Message,StandardCode}`。
///
/// 定级红线（2026-10-06 缺陷修复）：`fs_utils::dig()` 是「按候选键名全树查找」而
/// **不是路径遍历**——写成 `dig(&body, &["ResponseMetadata", "Error", "Code"])` 时
/// 第一个键就命中 `ResponseMetadata` 对象，`as_i64()/as_str()` 双双 None → 字符串化
/// 得空串 → 判定 `!err_code.is_empty()` 恒假，**整个信封分支是死代码**。实测后果：
/// 20101（refresh token is invalid）被降级成「响应中未找到 AccessToken 字段」，并按
/// 「网络类，不计失效」计数，失效凭证永不置 `refresh_token_invalid`（既不提示重新
/// 登录，也不触发本地登录态恢复）。
///
/// 现改为两段式：先用 `dig` 按候选键名定位 `Error` 对象（兼容被 data/result 等任意
/// 包裹键包一层、或直接挂在顶层），再对 Error 对象逐字段严格取值。
/// 返回 `(code, message, standard_code)`；无信封或 Code 缺失时返回 None。
fn volcano_error(body: &serde_json::Value) -> Option<(String, String, String)> {
    let err = body
        .get("Error")
        .or_else(|| crate::fs_utils::path(body, &["ResponseMetadata", "Error"]))
        .or_else(|| crate::fs_utils::dig(body, &["Error"]))?;
    let code = err
        .get("Code")
        .map(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(|s| s.trim().to_string()))
                .unwrap_or_default()
        })
        .unwrap_or_default();
    if code.is_empty() {
        return None;
    }
    let field = |key: &str| -> String {
        err.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Some((code, field("Message"), field("StandardCode")))
}

/// refresh_token 失效判定：仅 `20101`（StandardCode 040012，Message
/// 「Token 无效：refresh token is invalid.」）是服务端对 refresh_token 的**明确否定**，
/// 采纳为 `server_rejected=true`（立即置 invalid + 停止逐变体探测）；其余信封码
/// （20403/20405 等设备与协议级问题）凭证可能仍有效，不当失效处理。
/// Message 兜底匹配大小写不敏感，防上游改码不改语义。
fn refresh_token_rejected(code: &str, message: &str) -> bool {
    code == "20101" || message.to_ascii_lowercase().contains("refresh token is invalid")
}

/// 脱敏红线（仅打码值不删结构）：键名含 token/jwt/secret/password/authcode/code/credential
/// 的字符串值替换为「前6位…(长度N)」——错误码为数字不受影响，诊断信息完整保留
fn mask_sensitive(v: &mut serde_json::Value) {
    const SENSITIVE: &[&str] = &[
        "token", "jwt", "secret", "password", "authcode", "credential", "verifier", "code",
    ];
    fn is_sensitive_key(k: &str) -> bool {
        let kl = k.to_ascii_lowercase();
        SENSITIVE.iter().any(|s| kl.contains(s))
    }
    fn mask_str(s: &str) -> String {
        // 审查修复：短纯数字串（≤12 位）为错误码等业务标识（如 Error.Code="20101"），
        // 打码会毁掉排障关键信息——豁免不打码；真实凭证（token/jwt 等）远长于此，不受影响
        if !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit()) {
            return s.to_string();
        }
        let head: String = s.chars().take(6).collect();
        format!("{head}…(len={})", s.chars().count())
    }
    match v {
        serde_json::Value::Object(m) => {
            for (k, val) in m.iter_mut() {
                if is_sensitive_key(k) {
                    if let Some(s) = val.as_str() {
                        if !s.is_empty() {
                            *val = serde_json::Value::String(mask_str(s));
                            continue;
                        }
                    }
                    if val.is_object() || val.is_array() {
                        continue; // Error.Code 等嵌套结构另走递归（数字 code 不打码）
                    }
                }
                mask_sensitive(val);
            }
        }
        serde_json::Value::Array(a) => {
            for x in a.iter_mut() {
                mask_sensitive(x);
            }
        }
        _ => {}
    }
}

/// 在 JSON 树中递归查找指定键（大小写不敏感）的首个非空字符串值（仅取值，不落日志）
fn find_token_value(v: &serde_json::Value, keys: &[&str]) -> Option<String> {    match v {
        serde_json::Value::Object(m) => {
            // 精确匹配优先，其次大小写不敏感
            for k in keys {
                if let Some(val) = m.get(*k).and_then(|x| x.as_str()) {
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
            for (mk, val) in m {
                if keys.iter().any(|k| k.eq_ignore_ascii_case(mk)) {
                    if let Some(s) = val.as_str() {
                        if !s.is_empty() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
            for val in m.values() {
                if let Some(found) = find_token_value(val, keys) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(a) => a.iter().find_map(|x| find_token_value(x, keys)),
        _ => None,
    }
}

/// 键路径收集（oauth.rs 本地版，脱敏：仅键名不含值）
fn collect_key_paths_public(v: &serde_json::Value, out: &mut Vec<String>) {
    fn rec(v: &serde_json::Value, prefix: &str, depth: usize, out: &mut Vec<String>) {
        if depth > 6 || out.len() >= 40 {
            return;
        }
        match v {
            serde_json::Value::Object(m) => {
                for (k, val) in m {
                    let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                    out.push(p.clone());
                    rec(val, &p, depth + 1, out);
                }
            }
            serde_json::Value::Array(a) => {
                for (i, x) in a.iter().enumerate().take(3) {
                    rec(x, &format!("{prefix}[{i}]"), depth + 1, out);
                }
            }
            _ => {}
        }
    }
    rec(v, "", 0, out)
}

/// refresh_token 换取 access_token 的失败详情：
/// server_rejected=true 表示服务端明确拒绝（旧形态数字 code != 0），refresh_token 已确定失效；
/// 网络/解析/错误信封等本地与协议级失败为 false，不应误标失效（B 判定收窄，app.log 实证
/// 旧协议对失效请求返回无 code/message 的异构响应，被 unwrap_or(-1) 误判为「未知错误」拒绝）
pub(crate) struct RefreshExchangeError {
    pub msg: String,
    pub server_rejected: bool,
}

/// 用 refresh_token 换取 access_token（JWT 刷新路径，2026-09-16 协议迁移）。
/// 与 OAuth 登录链路同源的固化协议：`${host}/trae/api/v3/oauth/ExchangeToken`
/// + DeviceProof 签名（签名原文 POST\n<path>\n<ClientID>\n<RefreshToken>\n<ts>\n<nonce>）
/// + x-cloudide-token: "" 空头，响应 Result.Token/Result.RefreshToken（火山信封）。
/// 旧协议（cloudide/api/v3/trae 端点 + ClientSecret 体）保留为兜底探测变体。
/// 成功返回 (access_token, Option<新 refresh_token>（可能轮换）, 原始响应体)
/// `device_id_override`：账号绑定的设备（issue #76）——device_map 条目或本次登录
/// 会话设备。命中凭证（本机客户端或 per-account synthetic）时用该凭证做
/// DeviceProof/DeviceID（刷新与登录同设备）；未命中（伪设备条目/存量共享设备/无凭证）
/// **不回退首个凭证**（PR #101 移除，防设备漂移），仅走无凭证旧协议变体如实报错；
/// 请求 DeviceID 仍走 kv bound_device_id → 本机设备（docker 既有 20403 修复口径）
pub(crate) fn exchange_token_refresh(
    state: &AppState,
    refresh_token: &str,
    device_id_override: Option<&str>,
) -> Result<(String, Option<String>, serde_json::Value), RefreshExchangeError> {
    let client_id = oauth_client().client_id.clone();
    // issue #76：按账号绑定设备匹配凭证。matched 只在「override 确实命中凭证
    //（本机客户端或 per-account synthetic）」时为 Some；未命中不再兜底首个凭证
    //（PR #101 移除），cred 与 matched 同值，未命中走无凭证变体如实报错
    let matched_cred = device_id_override.and_then(|d| find_cred_by_device(state, d));
    let cred = matched_cred.clone();
    let dev = load_or_create_oauth_device(state);
    let local_device_id = matched_cred
        .as_ref()
        .map(|c| c.device_id.clone())
        .unwrap_or_else(|| dev.device_id.clone());
    // 刷新 DeviceID 选择：账号绑定设备命中本机凭证时直接用该凭证 device_id
    //（与签名私钥同源，issue #76）；未命中时保持既有口径——新端点用交换成功后
    // 持久化的上游归一化 BoundDeviceID（20403 Token device not match），旧端点
    // 不校验，保持本地声明 id
    let bound_device_id = if matched_cred.is_some() {
        local_device_id.clone()
    } else {
        dev.bound_device_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| local_device_id.clone())
    };

    // 变体链（主→兜底）：固化协议 P1363/DER → 旧端点 P1363 → 旧协议（无凭证时唯一路径）
    let new_url = "https://api.trae.com.cn/trae/api/v3/oauth/ExchangeToken";
    let mut variants: Vec<(String, String, serde_json::Value, String, bool)> = Vec::new();
    if let Some(ref cred) = cred {
        for (fmt, url, sign_path) in [
            (
                crate::icube_auth::ProofSigFormat::P1363,
                new_url,
                "/trae/api/v3/oauth/ExchangeToken",
            ),
            (
                crate::icube_auth::ProofSigFormat::Der,
                new_url,
                "/trae/api/v3/oauth/ExchangeToken",
            ),
            (
                crate::icube_auth::ProofSigFormat::P1363,
                OAUTH_EXCHANGE_URL,
                "/cloudide/api/v3/trae/oauth/ExchangeToken",
            ),
        ] {
            let Ok(proof) =
                crate::icube_auth::device_proof(&cred, sign_path, &client_id, refresh_token, fmt)
            else {
                continue;
            };
            // proof 签名原文不含 device_id，请求 DeviceID 按端点选择不受签名影响
            let req_device_id = if url == new_url { &bound_device_id } else { &local_device_id };
            variants.push((
                format!("Refresh/Proof{}", fmt.suffix()),
                url.to_string(),
                ureq::json!({
                    "ClientID": client_id,
                    "RefreshToken": refresh_token,
                    "DeviceID": req_device_id,
                    "PlatformCode": OAUTH_PAGE_PLATFORM_CODE,
                    "DeviceProof": proof,
                }),
                req_device_id.clone(),
                true,
            ));
        }
    }
    // 旧协议兜底（保留至固化协议验证期结束）
    variants.push((
        "Refresh/Legacy".into(),
        oauth_client().exchange_url.clone(),
        ureq::json!({
            "ClientID": client_id,
            "RefreshToken": refresh_token,
            "ClientSecret": oauth_client().client_secret,
            "UserID": "",
        }),
        local_device_id.clone(),
        false,
    ));

    let mut last_err: Option<RefreshExchangeError> = None;
    for (tag, url, payload, device_id, with_proof_header) in &variants {
        match try_refresh_variant(tag, url, payload.clone(), device_id, *with_proof_header, &state.data_dir) {
            Ok(t) => return Ok(t),
            Err(e) => {
                // 旧形态数字 code != 0：服务端明确拒绝，立即采纳不再探测
                if e.server_rejected {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or(RefreshExchangeError {
        msg: "无可用刷新变体（本机未发现 Trae 设备凭证且旧协议未启用）".into(),
        server_rejected: false,
    }))
}

/// 单个刷新变体尝试：脱敏日志（请求+响应全量）→ 设备头请求 → 宽容解析。
/// 与 try_exchange_variant（AuthCode 场景）的差异：
/// - refresh_token 可能不轮换：响应缺 RefreshToken 视为成功（调用方保留旧值）
/// - 仅旧形态数字 code != 0 判为「服务端明确拒绝」（server_rejected=true）；
///   火山错误信封（20403/20405 等设备/协议错误）视为变体失败继续探测
fn try_refresh_variant(
    tag: &str,
    url: &str,
    payload: serde_json::Value,
    device_id: &str,
    with_proof_header: bool,
    data_dir: &std::path::Path,
) -> Result<(String, Option<String>, serde_json::Value), RefreshExchangeError> {
    {
        let mut masked = payload.clone();
        mask_sensitive(&mut masked);
        fs_utils::app_log(data_dir, &format!("[OAuth刷新-请求:{tag}] {masked}"));
    }
    let agent = match exchange_agent() {
        Ok(a) => a,
        Err(e) => {
            return Err(RefreshExchangeError {
                msg: e,
                server_rejected: false,
            })
        }
    };
    let mut req = agent
        .post(url)
        .set("content-type", "application/json")
        .set("accept", "*/*")
        .set("x-device-id", device_id)
        .set("x-app-id", OAUTH_APP_ID)
        .set("x-platform-code", OAUTH_PAGE_PLATFORM_CODE);
    if with_proof_header {
        // F-70 实测：x-cloudide-token 必须为空字符串
        req = req.set("x-cloudide-token", "");
    }
    let resp = match req.send_json(payload) {
        Ok(r) => r,
        // 4xx/5xx：ureq 返回 Error::Status 且响应体仍可读——保留用于诊断
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => {
            return Err(RefreshExchangeError {
                msg: format!("请求失败: {e}"),
                server_rejected: false,
            })
        }
    };
    let body: serde_json::Value = match resp.into_json() {
        Ok(v) => v,
        Err(e) => {
            return Err(RefreshExchangeError {
                msg: format!("解析响应失败: {e}"),
                server_rejected: false,
            })
        }
    };
    {
        let mut masked = body.clone();
        mask_sensitive(&mut masked);
        fs_utils::app_log(data_dir, &format!("[OAuth刷新-响应:{tag}] {masked}"));
    }

    // 火山信封错误分流（2026-10-06 缺陷修复）：
    // - 20101（refresh token is invalid）= 服务端对凭证的明确否定 → 采纳为 rejected，
    //   立即置 invalid 并停止逐变体探测（旧实现在此处恒不成立，见 volcano_error 注释）；
    // - 其余（20403 Device not match / 20405 Device proof required 等）属设备/协议级失败，
    //   凭证可能仍有效 → rejected=false，继续探测下一变体。
    if let Some((code, msg, std_code)) = volcano_error(&body) {
        if code != "0" {
            let rejected = refresh_token_rejected(&code, &msg);
            return Err(RefreshExchangeError {
                msg: format!(
                    "code={code}/{}: {}",
                    std_code,
                    if msg.is_empty() { "未知错误" } else { &msg }
                ),
                server_rejected: rejected,
            });
        }
    }
    // 旧形态数字 code：唯一可信的「服务端明确拒绝」信号（B 判定收窄——
    // 无 code 字段的异构响应不再被 unwrap_or(-1) 误判为拒绝）
    if let Some(c) = body.get("code").and_then(|v| v.as_i64()) {
        if c != 0 {
            let msg = body
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误");
            return Err(RefreshExchangeError {
                msg: format!("code={c}: {msg}"),
                server_rejected: true,
            });
        }
    }

    // token 提取：access 必须有（Result/data/Data 容器 → 全树深挖），refresh 可缺省
    const ACCESS_KEYS: &[&str] = &["AccessToken", "access_token", "token", "Jwt", "JWT"];
    const REFRESH_KEYS: &[&str] = &["RefreshToken", "refresh_token"];
    let access = find_token_value(&body, ACCESS_KEYS).filter(|s| !s.is_empty());
    let refresh = find_token_value(&body, REFRESH_KEYS).filter(|s| !s.is_empty());
    match access {
        Some(a) => {
            persist_bound_device_id(data_dir, &body);
            Ok((a, refresh, body))
        }
        None => {
            let mut paths = Vec::new();
            collect_key_paths_public(&body, &mut paths);
            fs_utils::app_log(
                data_dir,
                &format!(
                    "[OAuth刷新:{tag}] 响应未找到 Token 字段（无 Error 信封），响应键路径: {}",
                    paths.join(" | ")
                ),
            );
            Err(RefreshExchangeError {
                msg: "响应中未找到 AccessToken 字段（键路径已记入 app.log）".into(),
                server_rejected: false,
            })
        }
    }
}

/// UIDFusionInfo：服务端账号 UID 融合信息（issue #231）
/// 平台迁移账号：回调 URL userId 是旧 uid（OldUID），新签 JWT data.id 是融合后
/// 新 uid（NewUID），两者合法地不一致
#[derive(Debug, Clone, Default, PartialEq)]
struct UidFusionInfo {
    old_uid: Option<String>,
    new_uid: Option<String>,
    business_uid: Option<String>,
    platform_migrated: bool,
}

#[derive(Debug, Clone)]
struct UserInfo {
    user_id: String,
    user_name: String,
    fusion: Option<UidFusionInfo>,
}

/// 从 GetUserInfo 响应体解析 UIDFusionInfo（信封 data/result/Result 与字段
/// 大小写/蛇形命名多形态兼容；服务端未给出融合信息时返回 None）
fn parse_uid_fusion(body: &serde_json::Value) -> Option<UidFusionInfo> {
    const FUSION_KEYS: [&str; 3] = ["UIDFusionInfo", "UidFusionInfo", "uid_fusion_info"];
    let envelope = body
        .get("data")
        .or_else(|| body.get("result"))
        .or_else(|| body.get("Result"));
    let mut nodes: Vec<&serde_json::Value> = Vec::new();
    if let Some(env) = envelope {
        nodes.push(env);
        for k in FUSION_KEYS {
            if let Some(v) = env.get(k) {
                nodes.push(v);
            }
        }
    }
    nodes.push(body);
    for k in FUSION_KEYS {
        if let Some(v) = body.get(k) {
            nodes.push(v);
        }
    }

    let pick_str = |v: &serde_json::Value, keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| v.get(*k))
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };

    for node in nodes {
        let old_uid = pick_str(node, &["OldUID", "old_uid", "OldUid"]);
        let new_uid = pick_str(node, &["NewUID", "new_uid", "NewUid"]);
        let business_uid = pick_str(node, &["BusinessUID", "business_uid", "BusinessUid"]);
        let platform_migrated = ["PlatformMigrated", "platform_migrated"]
            .iter()
            .find_map(|k| node.get(*k))
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if old_uid.is_some() || new_uid.is_some() || business_uid.is_some() || platform_migrated {
            return Some(UidFusionInfo {
                old_uid,
                new_uid,
                business_uid,
                platform_migrated,
            });
        }
    }
    None
}

/// 融合组权威校验（issue #231）：服务端返回的融合 ID 组（OldUID/NewUID/BusinessUID，
/// 连同 JWT 解析 uid 本身）能否覆盖回调 uid 与 expect_uid——全覆盖即证实同属一组
/// 融合 ID，放行；服务端未给出融合信息或有任一 uid 不在组内则无法证实（拒绝，
/// 不轻信回调 URL 参数，保留防篡改安全边界）
fn uid_fusion_group_confirms(
    fusion: &UidFusionInfo,
    jwt_uid: &str,
    callback_uid: Option<&str>,
    expect_uid: Option<&str>,
) -> bool {
    let mut group: Vec<&str> = vec![jwt_uid];
    for v in [&fusion.old_uid, &fusion.new_uid, &fusion.business_uid] {
        if let Some(s) = v.as_deref().filter(|s| !s.is_empty()) {
            group.push(s);
        }
    }
    // 服务端必须确实给出了至少一个融合 ID，否则校验无据
    if group.len() == 1 {
        return false;
    }
    let in_group = |u: &str| group.iter().any(|g| *g == u);
    callback_uid.map(in_group).unwrap_or(true) && expect_uid.map(in_group).unwrap_or(true)
}

/// GetUserInfo：获取用户信息。
/// IDE 实测请求形态（issue #231）：请求头 x-cloudide-token: <raw_jwt>（无
/// Cloud-IDE-JWT 前缀），请求体 {"GetUIDFusionInfo": true}；响应信封
/// data / result / Result 均兼容
fn get_user_info(access_token: &str) -> Result<UserInfo, String> {
    let raw_token = access_token
        .strip_prefix("Cloud-IDE-JWT ")
        .or_else(|| access_token.strip_prefix("Bearer "))
        .unwrap_or(access_token)
        .trim();

    let resp = exchange_agent()?
        .post("https://api.trae.com.cn/cloudide/api/v3/trae/GetUserInfo")
        .set("x-cloudide-token", raw_token)
        .set("content-type", "application/json")
        .set("accept", "*/*")
        .send_json(ureq::json!({"GetUIDFusionInfo": true}))
        .map_err(|e| format!("GetUserInfo 请求失败: {}", e))?;

    let body: serde_json::Value =
        resp.into_json().map_err(|e| format!("解析响应失败: {}", e))?;

    let data = body
        .get("data")
        .or_else(|| body.get("result"))
        .or_else(|| body.get("Result"))
        .ok_or("响应中缺少 data 字段")?;

    let user_id = data
        .get("user_id")
        .or_else(|| data.get("UserID"))
        .or_else(|| data.get("userId"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let user_name = data
        .get("name")
        .or_else(|| data.get("user_name"))
        .or_else(|| data.get("userName"))
        .or_else(|| data.get("nickname"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let fusion = parse_uid_fusion(&body);

    Ok(UserInfo {
        user_id,
        user_name,
        fusion,
    })
}

/// 登录 URL 设备品牌参数（x_device_brand，对齐真实客户端 telemetry 命名）：
/// Windows 读 COMPUTERNAME；非 Windows（docker/Linux 部署）回退 HOSTNAME 或
/// /etc/hostname，最终兜底 Windows-PC——URL 其余参数本就伪装 Windows 客户端
///（x_device_type=windows 等），兜底保持同一伪装口径
fn login_page_hostname() -> String {
    #[cfg(target_os = "windows")]
    {
        return std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows-PC".into());
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "Windows-PC".into())
    }
}

/// 取 uid 尾 6 位用于报错辨认，避免完整 uid 出现在提示中（B3 移植）
fn tail6(s: &str) -> String {
    s.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect()
}

/// UID 融合改名后的标签/分组绑定同步迁移（issue #231 后续审查 M7，2026-12-01
/// 移植 main 98d6c44f）：账号原位改名（旧 uid → 新 uid）后，account_tags /
/// group_members 仍挂旧 uid——成为孤儿绑定，会被 tags 孤儿自愈当「指向已删除
/// 账号」静默清理（用户标签/分组配置丢失）。此处持 group_defs_lock 同步迁移：
/// 标签并集去重（新 uid 已有绑定时也不丢任一侧）；分组同组幂等跳过。失败降级
/// 落日志不阻断登录（孤儿自愈仍会兜底清理，最坏丢绑定不影响登录态）。
fn rekey_uid_bindings(state: &AppState, old_uid: &str, new_uid: &str) {
    let store = crate::store::db(&state.data_dir);
    let result = (|| -> Result<(), String> {
        // 全程持 group_defs_lock（与 tags/groups/account_tags 写入口互斥防丢改）。
        // 内部走原始 SQL：不得调用 commands 层 account_tags_set_inner 等持
        // group_defs_lock 的入口（std Mutex 不可重入，会自死锁）；store 层
        // account_tags_* helpers 取的是独立叶子锁 ACCOUNT_TAGS_LOCK，持本锁调用
        // 它们合法但不必要——统一原始 SQL 与上游保持同构
        let _defs_guard = state
            .group_defs_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        store.with_conn(|c| {
            // ── 标签绑定：account_tags 行文档表（pk=uid, data=tag_ids JSON 数组）──
            let old_tags: Option<String> = c
                .query_row(
                    "SELECT data FROM account_tags WHERE pk = ?1",
                    [old_uid],
                    |r| r.get(0),
                )
                .ok();
            if let Some(data) = old_tags {
                let ids: Vec<String> = serde_json::from_str(&data).unwrap_or_default();
                if !ids.is_empty() {
                    let new_tags: Vec<String> = c
                        .query_row(
                            "SELECT data FROM account_tags WHERE pk = ?1",
                            [new_uid],
                            |r| r.get::<_, String>(0),
                        )
                        .ok()
                        .and_then(|d| serde_json::from_str(&d).ok())
                        .unwrap_or_default();
                    let mut merged = new_tags;
                    for id in ids {
                        if !merged.contains(&id) {
                            merged.push(id);
                        }
                    }
                    let data2 = serde_json::to_string(&merged).map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(e.into())
                    })?;
                    c.execute(
                        "INSERT INTO account_tags(pk, data, updated_at) VALUES(?1, ?2, datetime('now','localtime'))
                         ON CONFLICT(pk) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
                        rusqlite::params![new_uid, data2],
                    )?;
                }
                c.execute("DELETE FROM account_tags WHERE pk = ?1", [old_uid])?;
            }
            // ── 分组成员：group_members 表（uid 主键，单账号至多一行）。新 uid
            // 已有任何分组归属时保留新绑定并删旧行；仅查同组冲突不够——新 uid
            // 在别的分组时 UPDATE 会违反主键使迁移失败，且 with_conn 无事务包裹，
            // 前面已提交的标签迁移成为部分应用。冲突时以新登录态为准（用户
            // 主动发起的登录所代表的账号归属优先于历史旧行）。
            let groups: Vec<String> = {
                let mut stmt = c.prepare("SELECT group_id FROM group_members WHERE uid = ?1")?;
                let rows = stmt.query_map([old_uid], |r| r.get::<_, String>(0))?;
                rows.filter_map(Result::ok).collect()
            };
            if !groups.is_empty() {
                let new_bound: i64 = c.query_row(
                    "SELECT COUNT(*) FROM group_members WHERE uid = ?1",
                    [new_uid],
                    |r| r.get(0),
                )?;
                if new_bound > 0 {
                    c.execute("DELETE FROM group_members WHERE uid = ?1", [old_uid])?;
                } else {
                    c.execute(
                        "UPDATE group_members SET uid = ?1, updated_at = datetime('now','localtime') WHERE uid = ?2",
                        rusqlite::params![new_uid, old_uid],
                    )?;
                }
            }
            Ok(())
        })
    })();
    if let Err(e) = result {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "OAuth 登录：UID 融合改名后标签/分组绑定迁移失败（旧 uid 尾号 {}，孤儿自愈兜底，不影响登录）: {e}",
                tail6(old_uid),
            ),
        );
    }
}

/// OAuth 登录闭环：解析回调 → 换取 accessToken → 获取用户信息 → 保存账号
// async：内含最多两次 120s 超时的串行网络请求（exchange_token/get_user_info），同步命令会冻结 UI（审查修复）
// Web 化（ADR-3）：runtime 参数已删除，池热重载改走 crate::api_server::runtime::reload_pools_after_change
pub fn oauth_login(
    state: &AppState,
    callback_url: String,
    account_name: Option<String>,
    group_id: Option<String>,
    // 重新登录模式：指定目标账号 uid。授权账号 uid 与之不一致时拒绝落库，
    // 防止浏览器里登错账号导致凭证合到其他账号/误新增
    expect_uid: Option<String>,
) -> Result<OAuthLoginResult, String> {
    // 副作用基线：`bound_device_id` 在 token 交换内部即被持久化
    // （`persist_bound_device_id` 深埋在交换/刷新闭包内无法延后到 uid 校验之后），
    // 故 uid 校验不通过时必须回滚该全局 kv——否则浏览器登错账号会把**他人**的
    // 设备指纹写成本机全局回退值，污染后续全部账号的刷新链路
    // （20403 Token device not match）。
    // B3 移植审查修正：无条件读基线（原仅重登模式读）——回调 uid 与 JWT 不一致
    // 的拒绝分支同样走回滚，普通登录若按 None 基线回滚会把既有合法设备绑定
    // 误清成 None。kv 读为 SQLite 本地内存级，无网络开销
    let bound_before = {
        let dev: OAuthDevice = crate::store::db(&state.data_dir).kv_get("oauth_device");
        dev.bound_device_id
    };

    // 1. 解析回调 URL
    let callback_info = oauth_parse_callback(state, callback_url)?;

    // 本次登录会话设备（回调签发时选定，回调解析已透传；极端场景下缺失则重选）。
    // 登录 URL 参数 / ExchangeToken DeviceInfo / 刷新交换 / device_map 回写全链路同源。
    let login_device_id = callback_info
        .device_id
        .clone()
        .unwrap_or_else(|| select_login_device(state).0);

    // 2. 如果回调中没有 accessToken，则用 refresh_token 换取
    // 此处 refresh_token 刚从 OAuth 回调取得（非存量失效凭证），
    // server_rejected 分支仅转为错误信息，不涉及生命周期标记。
    // 失败详情（错误码/信封 message）必须透出：轮转排查（issue #76）依赖
    // 20403/20405/20101 的区分，统一文案会掩盖根因
    let (access_token, new_refresh_token, exchange_body) =
        if let Some(ref at) = callback_info.access_token {
            (at.clone(), None, serde_json::Value::Null)
        } else {
            match exchange_token_refresh(state, &callback_info.refresh_token, Some(&login_device_id))
            {
                Ok((a, r, b)) => (a, r, b),
                Err(e) => return Err(format!("refresh_token 交换失败：{}", e.msg)),
            }
        };

    // P1（issue #201）：登录交换响应若携带 refresh_token 过期时间则落库，与刷新路径
    //（accounts.rs ExchangeToken 写回）同源提取（兼容秒/毫秒时间戳），消除
    // refresh_token_expires_at=None 盲区——惰性门的 rt 临期续命判定依赖该字段
    // 审查补充（issue #201 复审#1）：key 列表源自 Buddy/Qoder 跨平台类推，无 Trae
    // 侧抓包对照证据；dig 未命中时落一条响应顶层键清单日志（掩码由 log 前置链路
    // 处理，此处仅列键名不含值），便于用真实日志实测校准 key 列表
    let refresh_token_expires_at = crate::fs_utils::dig(
        &exchange_body,
        &[
            "RefreshExpireAt",
            "refresh_token_expires_at",
            "refresh_expires_at",
            "refreshTokenExpiresAt",
            "refresh_expires_at_ms",
        ],
    )
    .and_then(|v| v.as_i64())
    .map(|exp| if exp > 10_000_000_000 { exp / 1000 } else { exp })
    // 0/负值/离谱大值（信封错误字段误入候选键）原样落库会让惰性判定恒真 →
    // 每轮强制刷新凭证（IDE 互踢冲突面扩大）；非法值丢弃保持 None 盲区语义
    .filter(|exp| *exp > 0 && *exp < 4_102_444_800); // 4102444800 = 2100-01-01
    if refresh_token_expires_at.is_none() && exchange_body.is_object() {
        let top_keys: Vec<&str> = exchange_body
            .as_object()
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        if !top_keys.is_empty() {
            fs_utils::app_log(
                &state.data_dir,
                &format!("[OAuth登录-exchange键清单] 未命中 rt 过期字段，响应顶层键: {top_keys:?}"),
            );
        }
    }

    // 3. 规范化 JWT 格式
    let jwt = if access_token.starts_with("Cloud-IDE-JWT ") {
        access_token.clone()
    } else {
        format!("Cloud-IDE-JWT {}", access_token)
    };

    // 4. 解析 JWT 获取 user_id
    // B3 移植（审查 2026-10-13）：以 JWT 解析值为权威 uid——回调 URL 参数可被
    // 用户粘贴/构造篡改，此前 URL 参数优先，构造 userId=<目标uid> + 他人 code
    // 即可把他人凭证写入目标账号。JWT 由授权服务签发不可篡改；两者并存且不一致
    // 时拒绝，仅 JWT 有值或 URL 参数恰好一致才放行
    let jwt_info = jwt::parse(&jwt);
    let jwt_uid = jwt_info
        .user_id
        .clone()
        .ok_or_else(|| "无法从 JWT 中解析 user_id".to_string())?;
    let callback_uid = callback_info
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // expect_uid 先 trim，空串视为未指定（前端对空输入曾回传 Some("")，导致重登必
    // 失败）；uid 权威性已由上方 JWT 校验保证，此处仅比对目标账号
    let expect_uid_norm = expect_uid.as_deref().map(str::trim).filter(|s| !s.is_empty());
    // 口径一致（回调 uid / expect_uid 均与 JWT uid 一致或缺省）时零额外请求直接放行
    let cb_mismatch = callback_uid.map(|c| c != jwt_uid).unwrap_or(false);
    let expect_mismatch = expect_uid_norm.map(|e| e != jwt_uid).unwrap_or(false);
    // 融合校验路径中顺手取到的服务端用户名，供第 5 步免二次请求复用
    let mut verified_user_name: Option<String> = None;

    // docker 适配（B3 移植语义保留）：拒绝路径回滚设备绑定副作用 + 清理在途会话
    //（上游直接 return Err 无回滚；bound_device_id 是全局 kv，不回滚会让登错账号的
    // 设备指纹污染全体账号的后续刷新；陈旧 PKCE verifier 不得残留到下次登录）
    let rollback_rejected_login = || {
        // 在途会话状态清理与 oauth_device 读取解耦（第四轮审查 M）：下方读失败/
        // 内容损坏 early-return 不得跳过本段——陈旧 PKCE verifier/loginTrace 残留
        // 会弱化下次登录的 CSRF 比对、误拒新回调、并让 code 兑换拿到旧 verifier。
        // 原语义即无条件清理（与 kv_set 成败无关），提前不改变行为
        {
            let mut guard = LAST_OAUTH_STATE.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }
        let store = crate::store::db(&state.data_dir);
        // R1 写回链 fail-closed（审查 M）：读失败或内容损坏（第三轮审查补）均放弃
        // 回滚——损坏折 Default 会以「Default + bound_before」整键覆写清掉已存设备
        // 身份。回滚是 best-effort，放弃（留痕人工核对，与既有 kv_set 失败留痕同口径）
        let mut dev: OAuthDevice = match store.kv_get_raw_checked("oauth_device") {
            Ok(Some(raw)) => match serde_json::from_str(&raw) {
                Ok(d) => d,
                Err(e) => {
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!("[OAuth] uid 校验拒绝，oauth_device 内容损坏（不可解析），放弃回滚 BoundDeviceID（需人工核对 kv oauth_device）: {e}"),
                    );
                    return;
                }
            },
            Ok(None) => OAuthDevice::default(),
            Err(e) => {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("[OAuth] uid 校验拒绝，oauth_device 读基线失败，放弃回滚 BoundDeviceID（防整键覆写丢设备身份，需人工核对）: {e}"),
                );
                return;
            }
        };
        if dev.bound_device_id != bound_before {
            dev.bound_device_id = bound_before;
            if let Err(e) = store.kv_set("oauth_device", &dev) {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("[OAuth] uid 校验拒绝，回滚 BoundDeviceID 失败（需人工核对 kv oauth_device）: {e}"),
                );
            }
        }
    };

    if cb_mismatch || expect_mismatch {
        // issue #231：平台迁移（UID 融合）账号的回调 userId 携带旧 uid（OldUID），
        // 服务端刚签发的 JWT data.id 是融合后的新 uid（NewUID），此前一律按「回调
        // 被篡改」拒绝导致 OAuth 登录失败。现仅在口径不一致时用刚换到的服务端签发
        // jwt 调 GetUserInfo({"GetUIDFusionInfo": true}) 取服务端权威 UIDFusionInfo
        //（OldUID/NewUID/BusinessUID/PlatformMigrated）：证实 cb_uid 与 jwt_uid 同属
        // 一组融合 ID（且 expect_uid 也在同组）即放行；查询失败或无法证实仍拒绝——
        // 不轻信回调 URL 参数，保留防篡改安全边界
        // 不一致方取值优先回调 uid，回调缺省时（仅重登防呆触发）用 expect_uid
        let mismatch_uid = callback_uid.or(expect_uid_norm);
        match get_user_info(&jwt) {
            Ok(info) => {
                let fusion = info.fusion.clone().unwrap_or_default();
                if uid_fusion_group_confirms(&fusion, &jwt_uid, callback_uid, expect_uid_norm) {
                    verified_user_name = Some(info.user_name.clone());
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!(
                            "OAuth 登录：UID 融合校验通过（服务端权威）jwt uid 尾号 {}，回调 uid 尾号 {}，OldUID 尾号 {}，NewUID 尾号 {}，PlatformMigrated={}",
                            tail6(&jwt_uid),
                            callback_uid.map(tail6).unwrap_or_else(|| "-".into()),
                            fusion.old_uid.as_deref().map(tail6).unwrap_or_else(|| "-".into()),
                            fusion.new_uid.as_deref().map(tail6).unwrap_or_else(|| "-".into()),
                            fusion.platform_migrated,
                        ),
                    );
                    // 服务端已迁移 uid：库内旧 uid 账号原位改名到融合后新 uid，让下方
                    // 合并路径复用原条目（避免迁移账号每次重登重复新增）；已存在同新
                    // uid 条目时不改名（合并路径自然落在新条目上）
                    let stale_uids: Vec<&str> = [
                        fusion.old_uid.as_deref(),
                        fusion.business_uid.as_deref(),
                        callback_uid,
                        expect_uid_norm,
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty() && *s != jwt_uid.as_str())
                    .collect();
                    if !stale_uids.is_empty() {
                        let mut accounts = crate::vault::load_accounts(state);
                        if !accounts
                            .accounts
                            .iter()
                            .any(|a| a.user_id.as_deref() == Some(jwt_uid.as_str()))
                        {
                            let mut renamed: Option<String> = None;
                            for acct in accounts.accounts.iter_mut() {
                                let hit = acct
                                    .user_id
                                    .as_deref()
                                    .filter(|uid| stale_uids.contains(uid))
                                    .map(str::to_string);
                                if let Some(old) = hit {
                                    acct.user_id = Some(jwt_uid.clone());
                                    renamed = Some(old);
                                    break;
                                }
                            }
                            if let Some(old) = renamed {
                                crate::vault::save_accounts(state, &mut accounts)?;
                                // M7（2026-12-01 移植 main 98d6c44f）：同步迁移旧 uid 的
                                // 标签/分组绑定——孤儿自愈会把未迁移的旧绑定当「指向
                                // 已删除账号」清理掉
                                rekey_uid_bindings(state, &old, &jwt_uid);
                                fs_utils::app_log(
                                    &state.data_dir,
                                    &format!(
                                        "OAuth 登录：服务端已将账号 uid 尾号 {} 迁移融合为尾号 {}，库内原条目已原位更新 uid（凭证随后由本次登录刷新）",
                                        tail6(&old),
                                        tail6(&jwt_uid)
                                    ),
                                );
                            }
                        }
                    }
                } else {
                    rollback_rejected_login();
                    return Err(format!(
                        "回调 URL 中的账号 uid（尾号 {}）与凭证 JWT 解析结果（尾号 {}）不一致，\
                         且服务端 UIDFusionInfo 无法证实两者同属一组融合 ID，已拒绝——\
                         请确认回调 URL 完整未被修改（若为行内重新登录，请确认浏览器中登录的是目标账号）",
                        mismatch_uid.map(tail6).unwrap_or_default(),
                        tail6(&jwt_uid)
                    ));
                }
            }
            Err(e) => {
                rollback_rejected_login();
                return Err(format!(
                    "回调 URL 中的账号 uid（尾号 {}）与凭证 JWT 解析结果（尾号 {}）不一致，\
                     且 GetUserInfo 融合校验失败（{e}），已拒绝——请确认回调 URL 完整未被修改后重试",
                    mismatch_uid.map(tail6).unwrap_or_default(),
                    tail6(&jwt_uid)
                ));
            }
        }
    }
    let user_id = jwt_uid;

    // 4.5 issue #76 次因修复：新 JWT 绑定本次登录设备，立即回写 device_map——
    // 签到/积分查询经 get_device_for/resolve_device 取该设备，x-device-id 与 JWT
    // 同源（此前不回写，签到路径派生另一台伪设备，新 JWT 严格校验指纹时被拒）
    writeback_oauth_device(state, &user_id, &login_device_id);
    // Web-only 每登录会话合成身份：成功拿到 uid 后落为该账号身份，供后续刷新
    // DeviceProof 使用。删除账号时同步移除，重新 OAuth 即生成新设备。
    if let Some(cred) = take_pending_login_device(state, &login_device_id) {
        if let Err(e) = persist_account_synthetic_device(state, &user_id, &cred) {
            fs_utils::app_log(&state.data_dir, &format!("OAuth: 账号合成设备身份持久化失败: {e}"));
        }
    }

    // 5. 尝试获取用户名
    let name = account_name
        .or(callback_info.user_name.clone())
        .or(verified_user_name.filter(|s| !s.is_empty()))
        .or_else(|| {
            // 尝试调用 GetUserInfo
            get_user_info(&jwt)
                .map(|info| {
                    if info.user_name.is_empty() {
                        info.user_id
                    } else {
                        info.user_name
                    }
                })
                .ok()
        })
        .unwrap_or_else(|| {
            // 按字符截取（字节切片在多字节 UTF-8 边界处会 panic）
            let head: String = user_id.chars().take(8).collect();
            format!("账号_{head}")
        });

    // 6. 确定最终的 refresh_token（优先使用 ExchangeToken 返回的新 token）
    let final_refresh_token = new_refresh_token
        .unwrap_or_else(|| callback_info.refresh_token.clone());

    // 7. 检查账号是否已存在（同 uid 视为同一服务端账号，合并更新而非新增，issue #80）
    let mut accounts = crate::vault::load_accounts(state);
    let merged_existing_name = accounts
        .accounts
        .iter()
        .position(|a| a.user_id.as_deref() == Some(&user_id))
        .map(|idx| accounts.accounts[idx].name.clone());
    if let Some(existing_name) = merged_existing_name.clone() {
        // 已存在：更新 JWT 和 refresh_token
        let acct = accounts
            .accounts
            .iter_mut()
            .find(|a| a.user_id.as_deref() == Some(&user_id))
            .unwrap();
        acct.jwt = jwt.clone();
        acct.refresh_token = Some(final_refresh_token.clone());
        acct.updated_at = Some(fs_utils::now_iso());
        // 重新 OAuth 登录拿到新 token：生命周期计数清零、失效标记解除（F-78 批次 3）
        acct.refresh_token_fails = 0;
        acct.refresh_token_invalid = false;
        // 旧 refresh_token 已被替换，此前按旧 token 估算的到期时间不再成立；
        // 残留会让「即将过期」徽标误报（下一次刷新成功会重新回写）
        acct.refresh_token_expires_at = None;
        // 合并路径同属「OAuth 登录成功更新凭证」，auth_saved_at 与新账号/刷新成功路径对齐刷新
        acct.auth_saved_at = Some(fs_utils::now_iso());
        // P1（issue #201）：登录交换响应携带的 rt 过期时间落库（None 时保留旧值不覆盖；
        // 上方既有重置保证无新值时清除陈旧估算）
        if refresh_token_expires_at.is_some() {
            acct.refresh_token_expires_at = refresh_token_expires_at;
        }
        crate::vault::save_accounts(state, &mut accounts)?;

        // 日志必须指向实际被更新的账号名（existing_name），而非本次登录输入的新名，
        // 避免同名不同手机号场景下被误读为「覆盖/串号」（issue #80）
        if existing_name == name {
            fs_utils::app_log(
                &state.data_dir,
                &format!("OAuth 登录：更新已有账号 [{existing_name}] jwt + refresh_token"),
            );
        } else {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "OAuth 登录：uid={user_id} 与已有账号 [{existing_name}] 相同，本次登录名 [{name}] 视为同一服务端账号，已更新 [{existing_name}] 的 jwt + refresh_token（未新增账号）"
                ),
            );
        }
    } else {
        // 新账号
        accounts.accounts.push(RawAccount {
            name: name.clone(),
            user_id: Some(user_id.clone()),
            jwt: jwt.clone(),
            refresh_token: Some(final_refresh_token.clone()),
            added_at: Some(fs_utils::now_iso()),
            updated_at: Some(fs_utils::now_iso()),
            dc_id: None,
            // P1（issue #201）：登录交换响应携带的 rt 过期时间随新账号一并落库
            refresh_token_expires_at,
            refresh_token_fails: 0,
            refresh_token_invalid: false,
            // 凭证最近落盘时间（F-78 批次 3 收尾，对齐 Buddy auth_saved_at）
            auth_saved_at: Some(fs_utils::now_iso()),
        });
        crate::vault::save_accounts(state, &mut accounts)?;

        fs_utils::app_log(
            &state.data_dir,
            &format!("OAuth 登录：新增账号 [{}] user_id={}", name, user_id),
        );
    }

    // 所选分组统一在账号落库后应用（新增/合并路径对齐，issue #80）：用户在登录界面
    // 明确选择分组时同步写入 membership（合并路径此前静默丢弃所选分组）；
    // 未选分组时保持原分组不变。
    if let Some(g) = group_id {
        // 持 group_defs_lock：membership RMW 与并发分组增删/导入互斥防丢更新；
        // invalidate 在锁 drop 后执行
        let _defs = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut groups: crate::models::GroupsFile =
            crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
        groups.membership.insert(user_id.clone(), g);
        crate::store::docs::groups_save(&crate::store::db(&state.data_dir), &groups)?;
        drop(_defs);
        // 成员关系变更 → Key 组/标签展开索引失效（与其余全部写路径对齐，
        // 不依赖 TTL 5s 兜底）
        crate::api_server::org_index::invalidate(&state.data_dir);
    }

    // 重新登录拿到新凭证 → 运行中 API 池热重载（全量重建，覆盖单点回填管不到的
    // 陈旧快照：SessionDead 禁用 / 冷却 / 积分 / 新账号缺失；服务未运行时 no-op）
    crate::api_server::runtime::reload_pools_after_change(state);

    // 登录闭环完成：清理在途会话（PKCE verifier / 会话设备不再有效）。
    // 单槽结构限制：并发双开登录仍互踩（后签发覆盖先签发），但清理后至少
    // 不残留陈旧 verifier 供下次登录误用；回调重放由 AuthCode 服务端单次有效兜底。
    // CAS 清理（docker 批审查修复）：仅当在途会话仍是本回调对应会话（state 一致）
    // 才清空——原无条件清空在分钟级交换窗口内会把并发新签发的登录会话一并清掉，
    // 新回调落入无会话兜底、失去 CSRF/PKCE 校验防线。
    // 粘贴兜底路径（回调发起时无会话，login_trace_id=None）同样不清（对抗审查修复）：
    // 分钟级交换窗口内他人已签发新会话时，原 (Some, None)=>true 分支会把新会话清掉，
    // 恰好绕过本 CAS 修复目标——粘贴兜底本就无会话可清，残留（若有）由新会话签发
    // 时覆盖写入（oauth_get_login_url 整体 *guard = Some）自然收敛
    {
        let mut guard = LAST_OAUTH_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let same_session = match (&*guard, callback_info.login_trace_id.as_deref()) {
            (Some(pending), Some(trace)) => pending.state == trace,
            // 回调发起时无在途会话（重启后粘贴兜底）：无可比对的会话身份，不清理
            // ——宁留残留（被下次签发覆盖）勿误杀并发新会话
            (Some(_), None) => false,
            (None, _) => false,
        };
        if same_session {
            *guard = None;
        } else {
            fs_utils::app_log(
                &state.data_dir,
                "OAuth 登录收尾：在途会话非本回调对应会话（已被新登录覆盖或粘贴兜底），跳过清理（CAS 保护并发会话）",
            );
        }
    }

    Ok(OAuthLoginResult {
        user_id: user_id.clone(),
        name,
        jwt,
        refresh_token: final_refresh_token,
        has_refresh_token: true,
        merged: merged_existing_name.is_some(),
        existing_name: merged_existing_name,
    })
}

#[cfg(test)]
mod oauth_tests {
    use super::*;

    /// 选择绑定数最少的凭证下标（并列取凭证表序靠前者，保证同状态选择稳定）。
    /// 生产路径已内联进 select_rotation_index（叠加负面标记过滤），此处仅供测试
    fn select_credential_index(
        creds: &[crate::icube_auth::DeviceCredential],
        counts: &std::collections::HashMap<String, usize>,
    ) -> Option<usize> {
        creds
            .iter()
            .enumerate()
            .min_by_key(|(i, c)| (counts.get(&c.device_id).copied().unwrap_or(0), *i))
            .map(|(i, _)| i)
    }

    /// 定级回归（2026-10-06 缺陷）：app.log 实测响应形态必须被识别为 code=20101，
    /// 且判为「服务端明确拒绝」——旧实现对同一响应恒判「无 Error 信封」，
    /// 失效凭证被记成「网络类不计失效」，永不置 refresh_token_invalid。
    #[test]
    fn volcano_error_reads_response_metadata_envelope() {
        let body = serde_json::json!({
            "ResponseMetadata": {
                "Action": "",
                "Error": {
                    "Code": "20101",
                    "Data": {"__Message.error": "refresh token is invalid"},
                    "Message": "Token 无效：refresh token is invalid.",
                    "StandardCode": "040012"
                },
                "RequestId": "",
                "TraceID": "00000000000000000000000000000000"
            }
        });
        let (code, msg, std_code) = volcano_error(&body).expect("信封必须被识别");
        assert_eq!(code, "20101");
        assert_eq!(std_code, "040012");
        assert!(refresh_token_rejected(&code, &msg));
    }

    /// 数字形态 code（部分端点返回 i64 而非字符串）同样识别；
    /// 且设备/协议级错误码不得判为凭证失效（凭证可能仍有效，应继续探测下一变体）
    #[test]
    fn volcano_error_accepts_numeric_code_without_credential_rejection() {
        let body = serde_json::json!({
            "ResponseMetadata": {"Error": {"Code": 20403, "Message": "Token device not match."}}
        });
        let (code, msg, _) = volcano_error(&body).expect("信封必须被识别");
        assert_eq!(code, "20403");
        assert!(!refresh_token_rejected(&code, &msg));
    }

    /// 顶层 Error / 信封键包裹的 Error 均可识别（抗包裹层变动）
    #[test]
    fn volcano_error_tolerates_wrapping() {
        let flat = serde_json::json!({"Error": {"Code": "20101", "Message": "refresh token is invalid"}});
        assert_eq!(volcano_error(&flat).map(|(c, _, _)| c), Some("20101".to_string()));
        let wrapped = serde_json::json!({"data": {"Error": {"Code": "20101"}}});
        assert_eq!(volcano_error(&wrapped).map(|(c, _, _)| c), Some("20101".to_string()));
    }

    /// 成功信封不得误判为失败；code=0 由调用方按「非 0 才算错误」过滤
    #[test]
    fn volcano_error_ignores_success_envelope() {
        let ok = serde_json::json!({
            "ResponseMetadata": {"Action": ""},
            "Result": {"Token": "x", "RefreshToken": "y"}
        });
        assert!(volcano_error(&ok).is_none());
        let zero = serde_json::json!({"ResponseMetadata": {"Error": {"Code": "0"}}});
        assert_eq!(volcano_error(&zero).map(|(c, _, _)| c), Some("0".to_string()));
    }

    /// Message 兜底匹配（上游改码不改语义）：大小写不敏感命中「refresh token is invalid」
    #[test]
    fn refresh_token_rejected_matches_message_case_insensitively() {
        assert!(refresh_token_rejected("99999", "Token Invalid: Refresh Token Is Invalid."));
        assert!(!refresh_token_rejected("20405", "Device proof required."));
        assert!(!refresh_token_rejected("0", ""));
    }

    // ── issue #76：凭证轮转选择 ──────────────────────────────────────────────

    fn mk_cred(device_id: &str) -> crate::icube_auth::DeviceCredential {
        crate::icube_auth::DeviceCredential {
            device_id: device_id.to_string(),
            private_key_pem: String::new(),
            machine_id: format!("machine-{device_id}"),
            app_version: "0.0.0".into(),
            source_app: "test".into(),
        }
    }

    fn mk_entry(device_id: &str) -> DeviceEntry {
        DeviceEntry {
            device_id: device_id.to_string(),
            market_user_id: None,
            session_id: None,
        }
    }

    /// 绑定计数口径：凭证命中计该凭证；伪设备条目与无条目账号计入首个凭证
    ///（历史 OAuth 登录/刷新恒用首个凭证，服务端绑定在它）
    #[test]
    fn credential_binding_counts_pseudo_and_missing_fall_back_to_first() {
        let creds = vec![mk_cred("111"), mk_cred("222")];
        let map: DeviceMap = DeviceMap::from([
            ("u1".to_string(), mk_entry("111")),
            ("u2".to_string(), mk_entry("222")),
            ("u3".to_string(), mk_entry("999888888888888")), // 伪设备（derive/代理捕获）
        ]);
        // u4 无条目
        let uids = vec![
            Some("u1".into()),
            Some("u2".into()),
            Some("u3".into()),
            Some("u4".into()),
        ];
        let counts = credential_binding_counts(&creds, &map, &uids);
        assert_eq!(counts.get("111"), Some(&3)); // u1 + u3（伪设备）+ u4（无条目）归首凭证
        assert_eq!(counts.get("222"), Some(&1));
    }

    /// 轮转目标：绑定数最少的凭证；并列取表序靠前者（同状态选择稳定）
    #[test]
    fn select_credential_prefers_least_bound_and_stable_on_tie() {
        let creds = vec![mk_cred("111"), mk_cred("222"), mk_cred("333")];
        let map: DeviceMap = DeviceMap::from([
            ("u1".to_string(), mk_entry("111")),
            ("u2".to_string(), mk_entry("111")),
            ("u3".to_string(), mk_entry("222")),
        ]);
        let uids = vec![Some("u1".into()), Some("u2".into()), Some("u3".into())];
        let counts = credential_binding_counts(&creds, &map, &uids);
        assert_eq!(select_credential_index(&creds, &counts), Some(2)); // 333 零绑定

        // 全零计数（新装环境）：取首个，不漂移
        let empty = std::collections::HashMap::new();
        assert_eq!(select_credential_index(&creds, &empty), Some(0));
    }

    /// 无凭证时选择返回 None（调用方回落 kv 兜底设备）
    #[test]
    fn select_credential_without_creds_is_none() {
        let creds: Vec<crate::icube_auth::DeviceCredential> = Vec::new();
        let counts = std::collections::HashMap::new();
        assert_eq!(select_credential_index(&creds, &counts), None);
        let counts2 = credential_binding_counts(&creds, &DeviceMap::new(), &[]);
        assert!(counts2.is_empty());
    }

    /// issue #270：本地计数为 0 但已被负面标记（服务端确认绑定超限）的凭证跳过，
    /// 全部凭证被标记 → None（调用方走 synthetic 生成路径）；未标记凭证仍按
    /// 最小绑定数选择（并列取表序靠前者）
    #[test]
    fn rotation_index_skips_saturated_credential() {
        let creds = vec![mk_cred("111"), mk_cred("222")];
        let counts = credential_binding_counts(&creds, &DeviceMap::new(), &[]);
        let mut sat = std::collections::HashSet::new();
        // 无标记：全零计数取首个（同状态稳定）
        assert_eq!(select_rotation_index(&creds, &counts, &sat), Some(0));
        // 111 被标记（服务端确认超限）→ 跳过取 222（即使本地计数同为 0）
        sat.insert("111".to_string());
        assert_eq!(select_rotation_index(&creds, &counts, &sat), Some(1));
        // 全部被标记 → None（synthetic 兜底）
        sat.insert("222".to_string());
        assert_eq!(select_rotation_index(&creds, &counts, &sat), None);
    }

    /// issue #270：被标记凭证不参与最小绑定数比较，候选内仍取剩余最小者
    ///（docker select_login_device 语义：轮转恒有产出，除非全部被标记）——
    /// 333 被标记后选 222（计 1）而非 111（计 2），依次标记最终 None
    #[test]
    fn rotation_index_still_rotates_among_remaining_after_skip() {
        let creds = vec![mk_cred("111"), mk_cred("222"), mk_cred("333")];
        let map: DeviceMap = DeviceMap::from([
            ("u1".to_string(), mk_entry("111")),
            ("u2".to_string(), mk_entry("111")),
            ("u3".to_string(), mk_entry("222")),
        ]);
        let uids = vec![Some("u1".into()), Some("u2".into()), Some("u3".into())];
        let counts = credential_binding_counts(&creds, &map, &uids);
        let mut sat = std::collections::HashSet::new();
        sat.insert("333".to_string()); // 零绑定的 333 被标记：不回落它，选 222
        assert_eq!(select_rotation_index(&creds, &counts, &sat), Some(1));
        sat.insert("222".to_string());
        assert_eq!(select_rotation_index(&creds, &counts, &sat), Some(0));
        sat.insert("111".to_string());
        assert_eq!(select_rotation_index(&creds, &counts, &sat), None);
    }

    // ── issue #231：UID 融合校验（平台迁移账号 OAuth 登录）──────────────────

    /// 大写 Result 信封 + UIDFusionInfo 嵌套节点（IDE 实测形态）可解析
    #[test]
    fn parse_uid_fusion_reads_uppercase_result_envelope() {
        let body = serde_json::json!({
            "ResponseMetadata": {"Action": ""},
            "Result": {
                "UserID": "7000001",
                "UIDFusionInfo": {
                    "OldUID": "1000001",
                    "NewUID": "7000001",
                    "BusinessUID": "7000001",
                    "PlatformMigrated": true
                }
            }
        });
        let f = parse_uid_fusion(&body).expect("必须解析出融合信息");
        assert_eq!(f.old_uid.as_deref(), Some("1000001"));
        assert_eq!(f.new_uid.as_deref(), Some("7000001"));
        assert_eq!(f.business_uid.as_deref(), Some("7000001"));
        assert!(f.platform_migrated);
    }

    /// 小写 data 信封 + 蛇形字段名兼容
    #[test]
    fn parse_uid_fusion_reads_lowercase_data_and_snake_fields() {
        let body = serde_json::json!({
            "data": {"uid_fusion_info": {"old_uid": "1000001", "new_uid": "7000001"}}
        });
        let f = parse_uid_fusion(&body).expect("必须解析出融合信息");
        assert_eq!(f.old_uid.as_deref(), Some("1000001"));
        assert_eq!(f.new_uid.as_deref(), Some("7000001"));
        assert!(!f.platform_migrated);
    }

    /// 无融合信息时返回 None（正常未迁移账号）
    #[test]
    fn parse_uid_fusion_none_when_absent() {
        assert!(parse_uid_fusion(&serde_json::json!({"Result": {"UserID": "1"}})).is_none());
        assert!(parse_uid_fusion(&serde_json::json!({})).is_none());
    }

    /// 迁移账号：jwt 新 uid + 回调旧 uid / expect 旧 uid 均在融合组内 → 放行；
    /// 任一 uid 不在组内 → 拒绝（防篡改边界保留）
    #[test]
    fn fusion_confirms_migrated_ids_and_rejects_outsiders() {
        let f = UidFusionInfo {
            old_uid: Some("old".into()),
            new_uid: Some("new".into()),
            business_uid: None,
            platform_migrated: true,
        };
        assert!(uid_fusion_group_confirms(&f, "new", Some("old"), None));
        assert!(uid_fusion_group_confirms(&f, "new", Some("old"), Some("old")));
        assert!(uid_fusion_group_confirms(&f, "new", None, Some("old")));
        // 回调 uid 与融合组无关 → 拒绝
        assert!(!uid_fusion_group_confirms(&f, "new", Some("attacker"), None));
        // 重登目标不在融合组内 → 拒绝
        assert!(!uid_fusion_group_confirms(&f, "new", Some("old"), Some("other")));
    }

    /// 服务端未给出融合信息 → 无法证实，一律拒绝
    #[test]
    fn fusion_rejects_when_no_fusion_info() {
        let f = UidFusionInfo::default();
        assert!(!uid_fusion_group_confirms(&f, "new", Some("old"), None));
        assert!(!uid_fusion_group_confirms(&f, "new", None, Some("old")));
    }

    fn tmp_state(tag: &str) -> (std::path::PathBuf, AppState) {
        let d = std::env::temp_dir().join(format!("twa_oauth_rekey_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let state = AppState {
            data_dir: d.clone(),
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            events: std::sync::Arc::new(std::sync::Mutex::new(None)),
        };
        (d, state)
    }

    /// M7 绑定迁移回归（2026-12-01 移植 main 98d6c44f）：标签并集迁移 + 分组原位改 uid
    #[test]
    fn rekey_migrates_tags_and_group_membership() {
        let (dir, state) = tmp_state("rekey");
        let store = crate::store::db(&state.data_dir);
        crate::store::docs::account_tags_set(&store, "old", &["t1".into(), "t2".into()]).unwrap();
        crate::store::docs::account_tags_set(&store, "new", &["t2".into(), "t3".into()]).unwrap();
        store
            .with_conn(|c| c.execute("INSERT INTO group_members(uid, group_id) VALUES('old','g1')", []))
            .unwrap();
        rekey_uid_bindings(&state, "old", "new");
        let map = crate::store::docs::account_tags_map(&store);
        // 标签并集去重（旧 t1/t2 + 新 t2/t3 → t1/t2/t3），旧行删除
        assert_eq!(map.get("new"), Some(&vec!["t2".into(), "t3".into(), "t1".into()]));
        assert!(map.get("old").map(|v| v.is_empty()).unwrap_or(true), "旧 uid 标签行应删除");
        let gid: String = store
            .with_conn(|c| {
                c.query_row("SELECT group_id FROM group_members WHERE uid = 'new'", [], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(gid, "g1", "分组归属应原位迁到新 uid");
        let n: i64 = store
            .with_conn(|c| c.query_row("SELECT COUNT(*) FROM group_members WHERE uid = 'old'", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(n, 0, "旧 uid 分组行应删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 冲突回归（审查修复）：新 uid 已在**别的**分组时不得 UPDATE 违反主键——
    /// 保留新绑定删旧行（此前仅查同组冲突，跨组冲突使迁移报错且标签迁移部分应用）
    #[test]
    fn rekey_group_conflict_cross_group_keeps_new_binding() {
        let (dir, state) = tmp_state("rekey_conflict");
        let store = crate::store::db(&state.data_dir);
        crate::store::docs::account_tags_set(&store, "old", &["t1".into()]).unwrap();
        store
            .with_conn(|c| {
                c.execute("INSERT INTO group_members(uid, group_id) VALUES('old','g1'),('new','g2')", [])
            })
            .unwrap();
        rekey_uid_bindings(&state, "old", "new");
        // 不报错（失败会落 app_log 但测试断言终态）：新 uid 保留 g2，旧 uid 行删除
        let (old_n, new_gid): (i64, String) = store
            .with_conn(|c| {
                let o = c.query_row("SELECT COUNT(*) FROM group_members WHERE uid = 'old'", [], |r| r.get(0))?;
                let g = c.query_row("SELECT group_id FROM group_members WHERE uid = 'new'", [], |r| r.get(0))?;
                Ok((o, g))
            })
            .unwrap();
        assert_eq!(old_n, 0, "旧 uid 分组行应删除（不得残留孤儿行）");
        assert_eq!(new_gid, "g2", "新 uid 既有分组归属保留");
        let map = crate::store::docs::account_tags_map(&store);
        assert_eq!(map.get("new"), Some(&vec!["t1".into()]), "标签迁移不受分组冲突影响");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
