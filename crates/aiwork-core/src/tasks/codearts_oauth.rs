//! CodeArts（华为云码道）新式 IAM OAuth：PKCE(S256) + ES256 DPoP + STS token 交换。
//!
//! 参考真实 CodeArts 插件与社区实现（yuweihao17/codearts、dsh-codearts-auth）：
//! - 授权：`https://codearts.huaweicloud.com/portal/authorize`，本地 127.0.0.1 回调收 `code`；
//! - 换凭据：`https://sts.cn-north-4.myhuaweicloud.com/v1/oauth2/tokens`，
//!   每次 token 请求都用一把 P-256 私钥签 DPoP JWS（htm=POST, htu=token url）；
//! - 响应含临时 AK/SK + security_token + refresh_token，到期前静默续期（同 verifier/DPoP key）。
//!
//! 本模块只做纯逻辑（URL 构造 / JWS 签发 / token 解析 / 续期），授权链接下发与
//! 手动粘贴换取在 commands/codearts/oauth.rs。所有安全随机走
//! `random_hex`（CSPRNG，OsRng 不可用即 panic，见 commands/oauth.rs 留档）。

use base64::Engine as _;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use sha2::Digest as _;
use serde_json::{json, Value};

use super::codearts_common::{CodeartsCreds, TRANSIENT_ERR_TAG};

/// OAuth client id（等于插件 URI scheme，逆向自真实 IDE 扩展）。
pub const CLIENT_ID: &str = "codearts-agent";
/// 本地回调路径（端口由回环服务器决定，固定 ≥10000）。
pub const REDIRECT_PATH: &str = "/oauth/callback";
/// 授权门户。
pub const PORTAL_AUTHORIZE_BASE: &str = "https://codearts.huaweicloud.com/portal/authorize";
pub const PORTAL_LOGIN_BASE: &str = "https://codearts.huaweicloud.com/portal/login";
/// STS token 端点。
pub const STS_TOKEN_ENDPOINT: &str = "https://sts.cn-north-4.myhuaweicloud.com/v1/oauth2/tokens";
/// 插件标识（逆向自真实 IDE 扩展）。
const LOGIN_PLUGIN_NAME: &str = "snap_AIIDE";
const LOGIN_PLUGIN_VERSION: &str = "5.2.0";

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::URL_SAFE_NO_PAD;

fn b64url(data: &[u8]) -> String {
    B64.encode(data)
}

/// PKCE 对：verifier = CSPRNG 64 hex；challenge = BASE64URL(SHA256(verifier))。
pub fn pkce_pair() -> Result<(String, String), String> {
    // docker 版 random_hex 熵池不可用即 panic（CSPRNG 系统级故障），不再返回 Result
    let verifier = crate::commands::oauth::random_hex(64);
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    Ok((verifier.clone(), b64url(&digest)))
}

/// 生成 DPoP ES256(P-256) 私钥，返回 PKCS#8 PEM（明文唯一驻留 vault）。
pub fn generate_dpop_key() -> Result<String, String> {
    // 32 字节 CSPRNG 种子（64 个 hex 字符）→ SigningKey
    let seed_hex = crate::commands::oauth::random_hex(64);
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = u8::from_str_radix(&seed_hex[i * 2..i * 2 + 2], 16)
            .map_err(|e| format!("DPoP 密钥种子解码失败: {e}"))?;
    }
    let signing = SigningKey::from_bytes((&seed).into())
        .map_err(|e| format!("DPoP 密钥生成失败: {e}"))?;
    Ok(signing
        .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
        .map_err(|e| format!("DPoP 私钥编码失败: {e}"))?
        .to_string())
}

/// 从 PEM 恢复公钥 JWK（ES256 protected header 用）。
fn public_jwk(signing: &SigningKey) -> Value {
    let point = signing.verifying_key().to_encoded_point(false);
    let bytes = point.as_bytes();
    // 未压缩点：04 || x(32) || y(32)
    let x = if bytes.len() >= 65 { &bytes[1..33] } else { &[] };
    let y = if bytes.len() >= 65 { &bytes[33..65] } else { &[] };
    json!({
        "kty": "EC",
        "crv": "P-256",
        "x": b64url(x),
        "y": b64url(y),
    })
}

/// 签 DPoP JWS（ES256）。header ~ {"alg":"ES256","typ":"dpop+jwt","jwk":pub}，
/// payload = {htm,htu,iat,jti}；签名 = base64url(raw r||s)（JWS ES256 格式）。
pub fn sign_dpop_jws(dpop_key_pem: &str, htm: &str, htu: &str) -> Result<String, String> {
    let signing = SigningKey::from_pkcs8_pem(dpop_key_pem)
        .map_err(|e| format!("DPoP 私钥解析失败: {e}"))?;
    let header = json!({
        "alg": "ES256",
        "typ": "dpop+jwt",
        "jwk": public_jwk(&signing),
    });
    let iat = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // jti 为一次性防重放标识（不承担密钥强度）：熵池故障按 Err 上抛而非 panic——
    // 本函数被网关 codearts_identity 热路径调用，panic 会中止 axum 请求任务（客户端
    // 收连接中断而非结构化错误），与 commands/oauth.rs 的 panic 决策面（cmd_bridge
    // spawn_blocking 捕获兜底）不同（1.7.0 审查修复）
    let jti = {
        use rand::RngCore;
        let mut bytes = [0u8; 16];
        rand::rngs::OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|e| format!("DPoP jti 生成失败（系统熵池不可用）: {e}"))?;
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let payload = json!({ "htm": htm, "htu": htu, "iat": iat, "jti": jti });
    let signing_input = format!(
        "{}.{}",
        b64url(header.to_string().as_bytes()),
        b64url(payload.to_string().as_bytes())
    );
    let sig: Signature = signing.sign(signing_input.as_bytes());
    Ok(format!("{}.{}", signing_input, b64url(&sig.to_bytes())))
}

/// 构造 portal 授权 URL（参数镜像真实 IDE 扩展）。
pub fn build_authorize_url(port: u16, ticket_id: &str, code_challenge: &str) -> String {
    format!(
        "{PORTAL_AUTHORIZE_BASE}?theme=2&locale=zh-cn\
         &uri_scheme={CLIENT_ID}&client_id={CLIENT_ID}&port={port}\
         &code_challenge={code_challenge}&code_challenge_method=SHA-256\
         &ticket_id={ticket_id}&plugin-name={LOGIN_PLUGIN_NAME}&plugin-version={LOGIN_PLUGIN_VERSION}"
    )
}

/// 授权成功后的 portal 结果页 URL（回调服务器重定向到它）。
pub fn portal_result_url(ok: bool) -> String {
    format!(
        "{PORTAL_LOGIN_BASE}?login_succeed={}&uri_scheme={CLIENT_ID}&locale=zh-cn",
        if ok { "true" } else { "false" }
    )
}

/// 解析华为云 STS security_token（自编码二进制），提取 (user_id, domain_id)。
///
/// STS 颁发的临时凭据 security_token 是自描述的：每字节编码为 2 个字母（a-p，
/// 字符 → nibble = c - 'a'）。明文布局（esdk-obs-browserjs 口径）：
/// `version(1B) + policy_len(2B BE) + policy(policy_len) + project_id(32) +
/// domain_id(32) + user_id(32) + start_time(8B) + end_time(8B)`。
/// 华为云 IAM domain_id/user_id 恒为 32 位小写 hex，据此自适应校验：
/// 头部长度 / 是否含 project_id 段在不同 STS 版本间有差异，逐候选偏移扫描，
/// 命中「两个连续 32 字节 hex 段」即认定身份区。非自编码格式或未命中返回空。
/// user_id 全 0（agency token）时只回 domain_id。
pub fn identity_from_security_token(token: &str) -> (String, String) {
    // 双假设解码：① a-p 自编码（OBS SDK 口径）；② base64url（新版 STS 可能
    // 直接下发 base64 编码的 policy 结构）。解码后统一走身份区扫描。
    for raw in [decode_ap_encoded(token), decode_b64url(token)].into_iter().flatten() {
        if let Some(hit) = scan_identity(&raw) {
            return hit;
        }
    }
    (String::new(), String::new())
}

/// a-p 自编码：每字节 = 2 个字母，nibble = 字符 - 'a'。
fn decode_ap_encoded(token: &str) -> Option<Vec<u8>> {
    let t = token.as_bytes();
    if t.len() % 2 != 0 || t.len() < 2 * 83 {
        return None;
    }
    let mut raw = Vec::with_capacity(t.len() / 2);
    for pair in t.chunks_exact(2) {
        let hi = pair[0].wrapping_sub(b'a');
        let lo = pair[1].wrapping_sub(b'a');
        if hi > 15 || lo > 15 {
            return None;
        }
        raw.push((hi << 4) | lo);
    }
    Some(raw)
}

/// base64url（含标准 base64 变体容错）解码。
fn decode_b64url(token: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    if token.len() < 111 {
        return None;
    }
    let cleaned = token.trim_end_matches('=');
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cleaned)
        .ok()
        .or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned).ok())
        .filter(|r| r.len() >= 83)
}

/// 在解码后的字节流里扫描身份区：候选起点（policy_len 3B/2B 头 ± project 段）
/// 处找「domain 32 位 hex 非全零 + 相邻 32B」结构，返回 (user_id, domain_id)。
fn scan_identity(raw: &[u8]) -> Option<(String, String)> {
    let is_hex32 = |r: &[u8]| r.len() == 32 && r.iter().all(|&b| b.is_ascii_hexdigit());
    let is_zero32 = |r: &[u8]| r.iter().all(|&b| b == b'0');
    let mut candidates = Vec::new();
    if raw.len() >= 3 {
        let plen = ((raw[1] as usize) << 8) | raw[2] as usize;
        candidates.push(3 + plen); // 3B 头 + policy
        candidates.push(3 + plen + 32); // 3B 头 + policy + project_id
    }
    if raw.len() >= 2 {
        let plen = ((raw[0] as usize) << 8) | raw[1] as usize;
        candidates.push(2 + plen); // 2B 头变体
        candidates.push(2 + plen + 32);
    }
    for &base in &candidates {
        // 需要至少 domain(32)+user(32) 连续可读
        if base.checked_add(64).map(|e| e > raw.len()).unwrap_or(true) {
            continue;
        }
        let dom = &raw[base..base + 32];
        let usr = &raw[base + 32..base + 64];
        // domain 必须 32 位 hex（非全 0），user 允许全 0（agency）
        if is_hex32(dom) && !is_zero32(dom) {
            let domain = String::from_utf8_lossy(dom).into_owned();
            let user = if is_hex32(usr) && !is_zero32(usr) {
                String::from_utf8_lossy(usr).into_owned()
            } else {
                String::new()
            };
            return Some((user, domain));
        }
    }
    None
}

/// 解析 STS token 响应为统一凭据。extra 携带换 token 用的 verifier / dpop key。
/// STS 凭据字段：`credentials.{access_key_id,secret_access_key,security_token,expiration}`。
pub fn credential_from_token(token: &Value, verifier: &str, dpop_key_pem: &str) -> Result<CodeartsCreds, String> {
    // 字段缺失属上游响应结构异常（网关降级/接口变更），打暂态标记交调度器冷却重试——
    // 重试无解的 refresh_token 被拒类错误走 HTTP 4xx 分支（无前缀→永久失效），
    // 两条路径语义互不重叠。密钥本体损坏（DPoP 签名失败）在调用方无标，保持永久语义。
    let c = token
        .get("credentials")
        .ok_or_else(|| format!("{TRANSIENT_ERR_TAG} STS 响应缺少 credentials 字段"))?;
    let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let ak = s("access_key_id");
    let sk = s("secret_access_key");
    if ak.is_empty() || sk.is_empty() {
        return Err(format!("{TRANSIENT_ERR_TAG} STS 凭据缺少 access_key_id/secret_access_key"));
    }
    // expiration 可能是 RFC3339 或毫秒时间戳；统一为 Unix 秒
    let expires_at = parse_expiration(c.get("expiration"))
        .or_else(|| parse_expiration(token.get("expiration")))
        .unwrap_or(0);
    let refresh_token = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(CodeartsCreds {
        ak,
        sk,
        security_token: s("security_token"),
        expires_at,
        refresh_token,
        code_verifier: verifier.to_string(),
        dpop_key_pem: dpop_key_pem.to_string(),
        credential_source: "oauth".into(),
    })
}

/// 静默续期：用 refresh_token + 原 code_verifier / DPoP key 换一组新凭据。
/// 复用同一 verifier 与 DPoP 私钥（STS 要求与首次登录一致）。
pub fn refresh_credential(creds: &CodeartsCreds) -> Result<CodeartsCreds, String> {
    if creds.refresh_token.is_empty() || creds.code_verifier.is_empty() || creds.dpop_key_pem.is_empty() {
        return Err("CodeArts 凭据缺少续期材料（refresh_token/verifier/DPoP key）".into());
    }
    let dpop = sign_dpop_jws(&creds.dpop_key_pem, "POST", STS_TOKEN_ENDPOINT)?;
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", CLIENT_ID)
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", &creds.refresh_token)
        .append_pair("code_verifier", &creds.code_verifier)
        .finish();
    let agent = crate::tasks::http_agent(30);
    // STS token 端点只认 DPoP 头；发 Authorization 会被当 AK/SK 解析而 401（APIGW.0301）
    let resp = agent
        .post(STS_TOKEN_ENDPOINT)
        .set("DPoP", &dpop)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(&body)
        .map_err(|e| match e {
            ureq::Error::Status(code, r) => {
                let text = r.into_string().unwrap_or_default();
                // 408/429/5xx = 网关/服务端暂时故障（断流/限流/抖动）：打暂态标签，
                // ensure_fresh_creds 按暂态语义交调度器冷却重试，不误判永久失效。
                // 其余 4xx（refresh_token 被拒 invalid_grant 等）保持无前缀，
                // 由上层按永久失效处理（重试无解，需重新登录）。
                if code == 408 || code == 429 || code >= 500 {
                    format!(
                        "{TRANSIENT_ERR_TAG} CodeArts 续期失败（HTTP {code}）：{}",
                        text.chars().take(200).collect::<String>()
                    )
                } else {
                    format!("CodeArts 续期失败（HTTP {code}）：{}", text.chars().take(200).collect::<String>())
                }
            }
            // 网络抖动（断网/DNS/超时）：必须打暂态标记——否则旧凭据恰好已过期时
            // ensure_fresh_creds 会把本次失败误升级为 NEEDS_RELOGIN（永久失效），
            // 一个健康账号因一次网络抖动被判死。HTTP 4xx（refresh_token 被拒）
            // 保持无前缀，由上层按永久失效处理。
            other => format!("{TRANSIENT_ERR_TAG} CodeArts 续期网络错误：{other}"),
        })?;
    // HTTP 200 但 body 非 JSON（中间盒/网关拦截页返回 HTML）：属上游暂时异常，
    // 必须打暂态标记——否则旧凭据恰好已过期时 ensure_fresh_creds 会把本次失败
    // 误升级为 NEEDS_RELOGIN（永久失效），健康账号因一次网关错误页被判死。
    let token: Value = resp
        .into_json()
        .map_err(|e| format!("{TRANSIENT_ERR_TAG} 续期响应解析失败：{e}"))?;
    let mut next = credential_from_token(&token, &creds.code_verifier, &creds.dpop_key_pem)?;
    // STS 可能不返回新 refresh_token，沿用旧的
    if next.refresh_token.is_empty() {
        next.refresh_token = creds.refresh_token.clone();
    }
    Ok(next)
}

fn parse_expiration(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => {
            let x = n.as_i64()?;
            Some(if x > 10_000_000_000 { x / 1000 } else { x })
        }
        Some(Value::String(s)) => {
            if let Ok(x) = s.parse::<i64>() {
                return Some(if x > 10_000_000_000 { x / 1000 } else { x });
            }
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|d| d.timestamp())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_is_s256_shape() {
        let (v, c) = pkce_pair().unwrap();
        assert_eq!(v.len(), 64);
        assert!(!c.is_empty() && !c.contains('=') && !c.contains('+'));
        assert_eq!(c, b64url(&sha2::Sha256::digest(v.as_bytes())));
    }

    #[test]
    fn dpop_jws_has_three_segments_and_es256_header() {
        let pem = generate_dpop_key().unwrap();
        let jws = sign_dpop_jws(&pem, "POST", STS_TOKEN_ENDPOINT).unwrap();
        let parts: Vec<&str> = jws.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value = serde_json::from_slice(&B64.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["typ"], "dpop+jwt");
        let payload: Value = serde_json::from_slice(&B64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(payload["htm"], "POST");
        assert_eq!(payload["htu"], STS_TOKEN_ENDPOINT);
    }

    #[test]
    fn token_response_parsed_to_oauth_creds() {
        let token = json!({
            "credentials": {
                "access_key_id": "AK", "secret_access_key": "SK",
                "security_token": "ST", "expiration": "2026-11-18T12:00:00Z"
            },
            "refresh_token": "RT"
        });
        let c = credential_from_token(&token, "verifier", "dpop-pem").unwrap();
        assert_eq!(c.ak, "AK");
        assert_eq!(c.sk, "SK");
        assert_eq!(c.security_token, "ST");
        assert_eq!(c.refresh_token, "RT");
        assert!(c.is_oauth());
        assert!(c.expires_at > 0);
    }

    #[test]
    fn security_token_identity_decode_roundtrip() {
        // 按布局手工构造 token：3B 头 + 160B 策略 + project(32) + domain(32) + user(32) + 16B 时间
        let domain = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaab1"; // 32 位 hex 形态
        let user = "cccccccccccccccccccccccccccccccd";
        let mut raw: Vec<u8> = vec![1, 0, 160]; // version=1, policy_len=160
        raw.extend(vec![0x7b; 160]); // policy 体（占位任意字节）
        raw.extend(b"0000000000000000000000000000p001"); // project 32
        raw.extend(domain.as_bytes());
        raw.extend(user.as_bytes());
        raw.extend(vec![0u8; 16]); // 起止时间戳
        let token: String = raw.iter().map(|b| {
            let (hi, lo) = (b >> 4, b & 0x0f);
            [(b'a' + hi) as char, (b'a' + lo) as char].into_iter().collect::<String>()
        }).collect();
        let (u, d) = identity_from_security_token(&token);
        assert_eq!(d, domain);
        assert_eq!(u, user);
    }

    #[test]
    fn security_token_identity_rejects_non_encoded_or_short() {
        // 非 a-p 编码（含其它字符）应拒绝
        assert_eq!(identity_from_security_token("zzzz"), (String::new(), String::new()));
        // 过短应拒绝
        assert_eq!(identity_from_security_token("abcd"), (String::new(), String::new()));
        // domain 段非 hex 应拒绝（防策略体误切）
        let mut raw: Vec<u8> = vec![1, 0, 8];
        raw.extend(vec![0x7b; 8]);
        raw.extend(b"not-hex-not-hex-not-hex-not-hx");
        raw.extend(vec![0u8; 64]);
        let t: String = raw.iter().map(|b| {
            let (hi, lo) = (b >> 4, b & 0x0f);
            [(b'a' + hi) as char, (b'a' + lo) as char].into_iter().collect::<String>()
        }).collect();
        assert_eq!(identity_from_security_token(&t), (String::new(), String::new()));
    }

    #[test]
    fn security_token_all_zero_user_yields_domain_only() {
        let domain = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaab2";
        let mut raw: Vec<u8> = vec![1, 0, 16];
        raw.extend(vec![0x7b; 16]);
        raw.extend(vec![b'0'; 32]); // project 全 0
        raw.extend(domain.as_bytes());
        raw.extend(vec![b'0'; 32]); // user 全 0（agency）
        raw.extend(vec![0u8; 16]);
        let t: String = raw.iter().map(|b| {
            let (hi, lo) = (b >> 4, b & 0x0f);
            [(b'a' + hi) as char, (b'a' + lo) as char].into_iter().collect::<String>()
        }).collect();
        let (u, d) = identity_from_security_token(&t);
        assert_eq!(d, domain);
        assert!(u.is_empty());
    }
}
