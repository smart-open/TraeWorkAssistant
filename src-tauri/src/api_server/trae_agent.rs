//! Trae cloud_agent（create_agent_task）通道支持层（issue #277，2026-12-23 线上探针验证）。
//!
//! 旧 `/api/agent/v3/llm_utils_chat` 端点被上游 4011/429 端点级限制（#277 维护者
//! 确认为服务端通道升级，与账号健康度无关）；官方 Trae CN 3.4.x 客户端已改走
//! `POST /api/agent/v3/create_agent_task`（cloud_agent），请求体经 AES-256-GCM
//! 加密（明文 JSON 实测返回 400 `base64 decode failed`，#277 贡献者报告的
//! 「明文可用」已被本仓探针证伪）。
//!
//! 加密方案（trae2api-hub v1.13.0，本仓 Python 探针逐字段复现验证）：
//! - BASE_KEY = 32 字节 hex 全局常量（所有账号共用，非账号级）；
//! - 每请求随机 8 字节 salt，key = BASE_KEY 前 8 字节 ⊕ salt ‖ BASE_KEY 后 24 字节；
//!   salt hex 即请求头 `X-Request-Pin`（16 字符）；
//! - nonce 12 字节随机；AAD = `X-Requested-At`（unix 秒 ASCII）；
//! - 请求体 = base64(nonce ‖ ciphertext ‖ tag)。
//!
//! BASE_KEY 解析优先级（用户指定）：环境配置页手动录入（settings.trae_agent_base_key）
//! ＞ 环境变量 `TRAE_AGENT_BASE_KEY` ＞ 本地客户端自动提取（harness.dll 扫描回填）；
//! 全部失败回退内置 key（上游换版后可能失效，UI 给出指引提示）。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// cloud_agent 端点（官方 Trae CN 3.4.x 客户端实测）
pub const EP_AGENT_TASK: &str = "/api/agent/v3/create_agent_task";
/// cloud_agent 版本头（#277：3.4.42 / 20261217；与旧 llm_utils_chat 的 0.1.50/20260811
/// 常量分离——models_sync/trae_reconcile 等旁路端点仍依赖旧常量）
pub const AGENT_V3_VERSION: &str = "3.4.42";
pub const AGENT_V3_VERSION_CODE: &str = "20261217";
/// 协议版本：必须精确 "v3" 才命中服务端 prompt 模板
/// （v4/v5 → 8000001 no user input prompt template，2026-12-23 负向探针实证）
pub const AGENT_PROTOCOL_VERSION: &str = "v3";
/// BASE_KEY 环境变量覆盖口（上游换版时全体账号同时失效的快速换 key 通道）
pub const BASE_KEY_ENV: &str = "TRAE_AGENT_BASE_KEY";
/// 内置 BASE_KEY（2026-12-23 线上探针验证可用；上游换版后需经手动/环境变量/自动提取覆盖）
pub const DEFAULT_BASE_KEY_HEX: &str =
    "6195f24ca4d430f8a4833de7db8dac37d148a084e7464a351ffa68585c16b955";
/// settings kv 中手动录入键的字段名（Trae · 环境配置页）
pub const BASE_KEY_SETTINGS_FIELD: &str = "trae_agent_base_key";
/// 全部解析路径失败时的 UI 指引文案
pub const BASE_KEY_GUIDANCE: &str = "未找到 Agent 通道 BASE_KEY：可在下方输入框手动录入（64 位 hex），或设置环境变量 TRAE_AGENT_BASE_KEY。获取方式：点击「自动获取」从本机 Trae CN 客户端提取，或从客户端安装目录 resources/app/modules/ai-agent/harness.dll 中查找 64 位 hex 常量。当前回退使用内置 key（上游换版后可能失效）。";

/// harness.dll 相对探测路径（官方客户端安装布局）
const HARNESS_DLL_RELPATHS: &[&str] = &[
    "resources/app/modules/ai-agent/harness.dll",
    "resources/app.asar.unpacked/modules/ai-agent/harness.dll",
    "resources/modules/ai-agent/harness.dll",
];
/// 递归搜索深度与候选上限（防异常大目录全量遍历）
const HARNESS_SEARCH_MAX_DEPTH: usize = 4;
const KEY_CANDIDATE_CAP: usize = 16;
/// 手动键 kv 读取缓存 TTL（热路径每请求解析 BASE_KEY，避免逐请求读 sqlite）
const MANUAL_KEY_TTL: Duration = Duration::from_secs(10);

/// BASE_KEY 来源（UI 徽标 + 可观测）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// 环境配置页手动录入
    Manual,
    /// 环境变量 TRAE_AGENT_BASE_KEY
    Env,
    /// 本地客户端自动提取（harness.dll 扫描）
    Auto,
    /// 内置常量兜底
    Builtin,
}

impl KeySource {
    pub fn as_str(self) -> &'static str {
        match self {
            KeySource::Manual => "manual",
            KeySource::Env => "env",
            KeySource::Auto => "auto",
            KeySource::Builtin => "builtin",
        }
    }
}

/// 校验并解析 64 位 hex BASE_KEY（容忍 0x 前缀与首尾空白；长度/字符不符返回 None，
/// 调用侧视为「未配置」继续走下一级）
pub fn parse_key_hex(s: &str) -> Option<[u8; 32]> {
    let t = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&t[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn key_masked(hex: &str) -> String {
    let t = hex.trim();
    if t.len() <= 12 {
        return t.to_string();
    }
    format!("{}…{}", &t[..8], &t[t.len() - 4..])
}

// ==================== BASE_KEY 三级解析 ====================

static MANUAL_CACHE: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
static AUTO_KEY: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// 手动键缓存读取（TTL 10s；settings 保存后最迟 10s 生效，无需命令旁路失效）
fn manual_key_cached(data_dir: &std::path::Path) -> Option<String> {
    let cache = MANUAL_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = guard.as_ref() {
            if at.elapsed() < MANUAL_KEY_TTL {
                let v = v.clone();
                return (!v.is_empty()).then_some(v);
            }
        }
    }
    // kv 单行读取（store::db 池化句柄；空 settings/缺字段 → 空串哨兵，同样缓存，
    // 防未配置场景逐请求读库）
    let settings: serde_json::Value = crate::store::db(data_dir).kv_get("app_settings");
    let v = settings
        .get(BASE_KEY_SETTINGS_FIELD)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), v.clone()));
    (!v.is_empty()).then_some(v)
}

/// 自动提取键写入（commands 层「自动获取」成功后调用；None = 清除）
pub fn set_auto_key(key: Option<String>) {
    let slot = AUTO_KEY.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = key;
}

fn auto_key_cached() -> Option<String> {
    let slot = AUTO_KEY.get_or_init(|| Mutex::new(None));
    slot.lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .filter(|s| !s.is_empty())
}

/// BASE_KEY 解析（优先级：手动 > 环境变量 > 自动提取 > 内置兜底；任一级格式非法
/// 视为未配置继续降级，绝不因坏输入中断请求链路）
pub fn resolve_base_key(data_dir: &std::path::Path) -> ([u8; 32], KeySource, String) {
    if let Some(s) = manual_key_cached(data_dir) {
        if let Some(k) = parse_key_hex(&s) {
            return (k, KeySource::Manual, s);
        }
    }
    if let Ok(v) = std::env::var(BASE_KEY_ENV) {
        if let Some(k) = parse_key_hex(&v) {
            return (k, KeySource::Env, v);
        }
    }
    if let Some(s) = auto_key_cached() {
        if let Some(k) = parse_key_hex(&s) {
            return (k, KeySource::Auto, s);
        }
    }
    (
        parse_key_hex(DEFAULT_BASE_KEY_HEX).expect("内置 BASE_KEY 常量必须合法"),
        KeySource::Builtin,
        DEFAULT_BASE_KEY_HEX.to_string(),
    )
}

// ==================== AES-256-GCM 请求体加密 ====================

/// 一次加密产出的完整信封（请求体 + 配套请求头值）
pub struct EncryptedRequest {
    /// base64(nonce ‖ ciphertext ‖ tag)
    pub body_b64: String,
    /// salt hex（X-Request-Pin，16 字符）
    pub pin: String,
    /// unix 秒（X-Requested-At，同时是 GCM AAD）
    pub requested_at: String,
    /// unix 毫秒（X-Requested-At-Ms）
    pub requested_at_ms: String,
}

/// 每请求随机 salt/nonce：rand 未入依赖，uuid v4（122 随机位）派生——
/// salt 取 16 字节的前 8 字节，nonce 取另一 uuid 的前 12 字节
fn random_bytes(n: usize) -> Vec<u8> {
    let u = uuid::Uuid::new_v4();
    u.as_bytes()[..n.min(16)].to_vec()
}

/// AES-256-GCM 加密：key = BASE_KEY[:8] ⊕ salt ‖ BASE_KEY[8:]；AAD = unix 秒 ASCII；
/// 输出 base64(nonce ‖ ct ‖ tag)。2026-12-23 线上探针全链路验证（三模型出字）。
pub fn encrypt_body(key: &[u8; 32], plaintext: &[u8]) -> Result<EncryptedRequest, String> {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{Aes256Gcm, Nonce};
    use base64::Engine;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .map_err(|e| format!("系统时钟异常: {e}"))?;
    let requested_at_ms = now_ms.to_string();
    let requested_at = (now_ms / 1000).to_string();

    let salt = random_bytes(8);
    let mut session_key = [0u8; 32];
    for i in 0..8 {
        session_key[i] = key[i] ^ salt[i];
    }
    session_key[8..].copy_from_slice(&key[8..]);

    let nonce_bytes = random_bytes(12);
    let cipher = Aes256Gcm::new((&session_key).into());
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad: requested_at.as_bytes(),
            },
        )
        .map_err(|e| format!("AES-GCM 加密失败: {e}"))?;
    // aes-gcm 0.10 encrypt 产出 = ciphertext ‖ tag(16B)
    let mut packed = nonce_bytes;
    packed.extend_from_slice(&ct);
    Ok(EncryptedRequest {
        body_b64: base64::engine::general_purpose::STANDARD.encode(&packed),
        pin: salt.iter().map(|b| format!("{b:02x}")).collect(),
        requested_at,
        requested_at_ms,
    })
}

// ==================== conversation_id 派生 ====================

/// conversation_id 稳定派生（uuid v4 形态）：cloud_agent 的 conversation_id 与账号
/// 绑定（换号沿用旧 id 会触发级联风控，#277 调研结论），而 prepare 按账号逐请求
/// 重建——同账号 + 同首条用户文本 → 稳定 id（上游 KV/prompt cache 可复用），
/// 换号自动换 id。sha256("agentv3|uid|首条user文本") 前 16 字节 + v4 版本/变体位。
pub fn derive_conversation_id(uid: &str, first_user_text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("agentv3|{uid}|{first_user_text}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 10
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

// ==================== 本地客户端自动提取 ====================

/// harness.dll 定位：先试官方布局相对路径，未命中再限制深度递归搜索
/// `<exe_dir>/resources` 下名为 harness.dll 的文件（最多 5 个）
pub fn locate_harness_dll(exe: &str) -> Option<std::path::PathBuf> {
    let exe_path = std::path::Path::new(exe);
    let dir = exe_path.parent()?;
    for rel in HARNESS_DLL_RELPATHS {
        let p = dir.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    let resources = dir.join("resources");
    let mut found = Vec::new();
    collect_harness_dll(&resources, 0, &mut found);
    found.into_iter().next()
}

fn collect_harness_dll(dir: &std::path::Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
    if depth > HARNESS_SEARCH_MAX_DEPTH || out.len() >= 5 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_harness_dll(&p, depth + 1, out);
        } else if p.file_name().map_or(false, |n| n == "harness.dll") {
            out.push(p);
            if out.len() >= 5 {
                return;
            }
        }
    }
}

/// 从 harness.dll 二进制中扫描 64 位 hex ASCII 常量候选（BASE_KEY 形态）：
/// 前后邻字节均非 hex 字符（避免从更长 hex 串中截取），去重保序，截断至候选上限
pub fn scan_hex64_candidates(path: &std::path::Path) -> Vec<String> {
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let is_hex = |b: u8| b.is_ascii_hexdigit();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 64 <= data.len() {
        let win = &data[i..i + 64];
        if win.iter().all(|b| is_hex(*b))
            && (i == 0 || !is_hex(data[i - 1]))
            && (i + 64 == data.len() || !is_hex(data[i + 64]))
        {
            let s: String = String::from_utf8_lossy(win).to_lowercase();
            if !out.contains(&s) {
                out.push(s);
                if out.len() >= KEY_CANDIDATE_CAP {
                    break;
                }
            }
            i += 64;
        } else {
            i += 1;
        }
    }
    out
}

/// 自动提取：定位 harness.dll → 扫描候选。返回候选列表（调用侧取解析链选中的
/// 首个候选经探针验证，通过者经 set_auto_key 缓存生效——未通过验证的候选绝不
/// 进传输层解析链，防错误候选抢占内置兜底 key）；exe 未找到/dll 不存在/无候选
/// 给出可读错误
pub fn auto_extract(exe: &str) -> Result<Vec<String>, String> {
    let dll = locate_harness_dll(exe)
        .ok_or_else(|| format!("未在 Trae 客户端目录找到 harness.dll（exe: {exe}）"))?;
    let cands = scan_hex64_candidates(&dll);
    if cands.is_empty() {
        return Err(format!(
            "harness.dll（{}）中未扫描到 64 位 hex 候选，客户端可能已换版，请手动录入",
            dll.display()
        ));
    }
    Ok(cands)
}

// ==================== BASE_KEY 探针（零积分验证） ====================

/// BASE_KEY 真实性探针：用 `agent_version="v4"` 打 create_agent_task——
/// 加密层通过（key 正确）必返回业务码 8000001（prompt 模板缺失，post-crypto
/// pre-LLM，零积分消耗）；key 错误返回 HTTP 400 crypto decrypt failed。
/// 返回 Ok(()) = key 有效；Err(msg) = 无效或探针失败（网络错误等，msg 可读）。
pub fn probe_key(
    jwt: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
    key: &[u8; 32],
) -> Result<(), String> {
    let jwt = jwt.trim();
    let jwt = jwt.strip_prefix("Cloud-IDE-JWT ").unwrap_or(jwt).trim();
    let body = serde_json::json!({
        "conversation_id": uuid::Uuid::new_v4().to_string(),
        "session_id": uuid::Uuid::new_v4().to_string(),
        "user_id": uid,
        "agent_type": "solo_agent",
        "agent_id": "solo_agent",
        "agent_name": "solo_agent",
        "config_name": "glm-5.3-flash",
        "model_name": "glm-5.3-flash__dev",
        "function": "solo_agent",
        "config_source": 1,
        // 有意传 v4：加密正确时命中 8000001（零积分）；错误 key 在加密层即被拒
        "agent_version": "v4",
        "mode_type": 0,
        "access_type": 1,
        "device_id": device_id,
        "ide_version": AGENT_V3_VERSION,
        "user_input": {
            "id": uuid::Uuid::new_v4().simple().to_string()[..24].to_string(),
            "messages": [{ "type": "text", "text_content": "ping" }],
        },
        "render_context": {
            "variables": serde_json::json!({
                "user_input": "ping",
                "date": "1970-01-01",
                "workspace_path": "",
            })
            .to_string(),
        },
        "available_tool_list": [],
        "mcp_tool_list": [],
        "mcp_tool_name": {},
    });
    let plaintext = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let enc = encrypt_body(key, &plaintext)?;
    let url = format!("{}{}", super::AGENT_HOST, EP_AGENT_TASK);
    let resp = super::streaming_agent()
        .post(&url)
        .set("content-type", "application/json")
        .set("accept", "text/event-stream")
        .set("user-agent", "TraeClient/TTNet")
        .set("x-ide-token", jwt)
        .set("x-uid", uid)
        .set("x-device-id", device_id)
        .set("x-machine-id", machine_id)
        .set("x-device-type", "windows")
        .set("x-request-id", &format!("req_{}", uuid::Uuid::new_v4().simple()))
        .set("x-request-pin", &enc.pin)
        .set("x-requested-at", &enc.requested_at)
        .set("x-requested-at-ms", &enc.requested_at_ms)
        .set("x-app-id", super::APP_ID)
        .set("x-app-version", AGENT_V3_VERSION)
        .set("x-app-version-code", AGENT_V3_VERSION_CODE)
        .set("x-ide-version", AGENT_V3_VERSION)
        .set("x-ide-version-code", AGENT_V3_VERSION_CODE)
        .set("x-ide-version-type", "stable")
        .set("x-user-region", "CN")
        .set("x-harness", "1")
        .set("x-bridge-transport", "aha")
        .set("x-agent-host-type", "0")
        .send_string(&enc.body_b64)
        .map_err(|e| format!("探针请求失败: {e}"))?;
    let status = resp.status();
    let body_text = resp
        .into_string()
        .map_err(|e| format!("探针响应读取失败: {e}"))?;
    if status == 200 && body_text.contains("8000001") {
        return Ok(());
    }
    if body_text.contains("crypto decrypt failed")
        || body_text.contains("base64 decode failed")
        || body_text.contains("Signature invalid")
    {
        return Err("key 无效（上游加密层拒绝，非 8000001 形态）".to_string());
    }
    Err(format!(
        "探针返回非预期形态（HTTP {status}）：{}",
        &body_text.chars().take(200).collect::<String>()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_key_hex_accepts_valid_and_rejects_bad() {
        let k = parse_key_hex(DEFAULT_BASE_KEY_HEX).expect("内置 key 必须可解析");
        assert_eq!(k.len(), 32);
        assert_eq!(k[0], 0x61);
        // 0x 前缀与空白容忍
        assert!(parse_key_hex(&format!("  0x{DEFAULT_BASE_KEY_HEX} ")).is_some());
        // 长度/字符非法 → None（调用侧视为未配置降级）
        assert!(parse_key_hex("").is_none());
        assert!(parse_key_hex("abcd").is_none());
        assert!(parse_key_hex(&format!("{}zz", &DEFAULT_BASE_KEY_HEX[..62])).is_none());
        assert!(parse_key_hex(&"a".repeat(63)).is_none());
    }

    #[test]
    fn builtin_default_key_is_valid_hex() {
        assert!(parse_key_hex(DEFAULT_BASE_KEY_HEX).is_some());
    }

    #[test]
    fn key_masked_short_form() {
        // "…" 为多字节字符：按字符数计 8+1+4=13
        assert_eq!(key_masked(DEFAULT_BASE_KEY_HEX).chars().count(), 13);
    }

    /// conversation_id：同账号同文本稳定（prompt cache 复用前提）、换号/换文本即换、
    /// uuid v4 形态（版本/变体位正确）
    #[test]
    fn derive_conversation_id_stable_and_v4_form() {
        let a = derive_conversation_id("uid-1", "hello");
        assert_eq!(a, derive_conversation_id("uid-1", "hello"));
        assert_ne!(a, derive_conversation_id("uid-2", "hello"));
        assert_ne!(a, derive_conversation_id("uid-1", "world"));
        // uuid 形态：8-4-4-4-12，第三段版本位 4、第四段首字符 8/9/a/b
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert!(parts[2].starts_with('4'));
        assert!(matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b')));
    }

    /// 加密信封：pin = salt hex（16 字符）；密文可解密还原（roundtrip，AAD 一致性）；
    /// AAD 不匹配时解密失败
    #[test]
    fn encrypt_body_roundtrip_and_aad_binding() {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        use aes_gcm::{Aes256Gcm, Nonce};
        let key = parse_key_hex(DEFAULT_BASE_KEY_HEX).unwrap();
        let enc = encrypt_body(&key, b"hello agent v3").expect("加密必须成功");
        assert_eq!(enc.pin.len(), 16);
        let salt: Vec<u8> = (0..8)
            .map(|i| u8::from_str_radix(&enc.pin[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        let mut sk = [0u8; 32];
        // 会话密钥 = BASE_KEY 前 8 字节 ⊕ salt ‖ BASE_KEY 后 24 字节（与实现一致）
        sk[..8].copy_from_slice(
            &salt.iter().zip(key[..8].iter()).map(|(a, b)| a ^ b).collect::<Vec<u8>>(),
        );
        sk[8..].copy_from_slice(&key[8..]);
        use base64::Engine;
        let packed = base64::engine::general_purpose::STANDARD
            .decode(&enc.body_b64)
            .expect("body 必须是合法 base64");
        assert!(packed.len() > 12 + 16);
        let (nonce, ct) = packed.split_at(12);
        let cipher = Aes256Gcm::new((&sk).into());
        let pt = cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: enc.requested_at.as_bytes(),
                },
            )
            .expect("同 AAD 解密必须成功");
        assert_eq!(pt, b"hello agent v3");
        // AAD 换成错误时间戳 → 解密失败（AAD 绑定生效）
        assert!(cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: b"9999999999",
                },
            )
            .is_err());
    }

    #[test]
    fn scan_hex64_finds_isolated_constant() {
        let dir = std::env::temp_dir().join(format!("aiw_test_hex64_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake.dll");
        let key = "6195f24ca4d430f8a4833de7db8dac37d148a084e7464a351ffa68585c16b955";
        // 前后填充非 hex 字节，另混入一段 63 位（不足长）hex 串验证边界
        let content = format!(
            "\u{0}\u{1}padding-{key}-trailer\u{0}{}",
            "a".repeat(63)
        );
        std::fs::write(&path, content.as_bytes()).unwrap();
        let cands = scan_hex64_candidates(&path);
        assert_eq!(cands, vec![key.to_string()]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
