//! Trae 池图片资源上传（cloud_agent 多模态输入适配）
//!
//! 官方 Trae CN 客户端发图流程（3 步）：
//! 1. POST `/api/ide/v1/get_resource_upload_url` 申请上传地址与 TOS 存储信息；
//! 2. PUT 图片字节到 upload_host（带 Authorization 与 Content-CRC32）；
//! 3. POST `/api/ide/v1/commit_resource_upload_result` 提交上传结果；
//! 最终拿到 `override_resource_id || store_uri` 作为 `image_id`，在
//! cloud_agent `user_input.messages` 中以 `{"type":"image","image_id":"..."}`
//! 下发。网关侧把 OpenAI `image_url` / `input_image` 按同流程转成 image_id，
//! 避免 Trae 池图片只能被降级成 "[image]" 文本占位。

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{APP_ID, IDE_VERSION, IDE_VERSION_CODE};

/// IDE 资源上传接口域名（与模型列表同步接口同域，2026-12 实测）
const IDE_API_HOST: &str = "https://api5-normal.mchost.guru";
const EP_GET_UPLOAD_URL: &str = "/api/ide/v1/get_resource_upload_url";
const EP_COMMIT_UPLOAD: &str = "/api/ide/v1/commit_resource_upload_result";
/// 单张图片上限（对齐客户端图片上传大小限制）
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const UPLOAD_TIMEOUT_SECS: u64 = 30;
/// 同一账号同一图片复用 image_id 的 TTL（秒）
const IMAGE_ID_CACHE_TTL_SECS: i64 = 3600;
const IMAGE_ID_CACHE_MAX: usize = 256;

static IMAGE_ID_CACHE: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();

/// 图片源文本（data URL / http(s) URL）→ 稳定短哈希键（避免把超长 data URL 作为 key）
pub fn image_key(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.trim().as_bytes());
    let digest = hasher.finalize();
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// 从 OpenAI content（字符串或 content parts 数组）提取图片地址
pub fn extract_image_urls(content: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Value::Array(parts) = content else {
        return out;
    };
    for p in parts {
        let typ = p.get("type").and_then(Value::as_str).unwrap_or("");
        let url = match typ {
            "image_url" | "input_image" | "image" => p
                .get("image_url")
                .and_then(|v| {
                    v.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| v.get("url").and_then(Value::as_str).map(|s| s.to_string()))
                })
                .or_else(|| p.get("url").and_then(Value::as_str).map(|s| s.to_string())),
            _ => None,
        };
        if let Some(u) = url {
            let u = u.trim().to_string();
            if !u.is_empty() {
                out.push(u);
            }
        }
    }
    out
}

/// 收集请求体中所有消息的图片地址（按出现顺序去重，键为 [`image_key`]）
pub fn collect_body_images(body: &[u8]) -> Vec<String> {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let Some(msgs) = v.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in msgs {
        for u in extract_image_urls(m.get("content").unwrap_or(&Value::Null)) {
            if seen.insert(image_key(&u)) {
                out.push(u);
            }
        }
    }
    out
}

/// 请求体是否包含图片输入（对冲竞速跳过判据：图片资源归属主账号，跨账号重建不安全）
pub fn body_has_images(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    v.get("messages")
        .and_then(Value::as_array)
        .map(|msgs| {
            msgs.iter()
                .any(|m| !extract_image_urls(m.get("content").unwrap_or(&Value::Null)).is_empty())
        })
        .unwrap_or(false)
}

/// 单账号图片上传结果：成功映射（key→image_id）与失败说明
pub struct UploadReport {
    pub ids: HashMap<String, String>,
    pub errors: Vec<String>,
}

/// 为指定账号上传请求体中的全部图片（带账号级 TTL 缓存复用 image_id）
pub fn upload_images_for_account(
    body: &[u8],
    jwt: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
) -> UploadReport {
    let urls = collect_body_images(body);
    let mut report = UploadReport {
        ids: HashMap::new(),
        errors: Vec::new(),
    };
    if urls.is_empty() {
        return report;
    }
    for url in urls {
        let key = image_key(&url);
        if let Some(id) = cache_get(uid, &key) {
            report.ids.insert(key, id);
            continue;
        }
        match decode_image_source(&url).and_then(|img| {
            upload_one(&img, jwt, uid, device_id, machine_id)
        }) {
            Ok(id) => {
                cache_put(uid, &key, &id);
                report.ids.insert(key, id);
            }
            Err(e) => {
                let brief: String = url.chars().take(48).collect();
                report.errors.push(format!("{brief}…: {e}"));
            }
        }
    }
    report
}

// ==================== 上传实现 ====================

struct DecodedImage {
    bytes: Vec<u8>,
    mime: String,
}

fn decode_image_source(src: &str) -> Result<DecodedImage, String> {
    let s = src.trim();
    if let Some(rest) = s.strip_prefix("data:") {
        let (meta, data) = rest
            .split_once(',')
            .ok_or_else(|| "data URL 缺少逗号分隔符".to_string())?;
        let mime_raw = meta.split(';').next().unwrap_or("").trim().to_lowercase();
        let is_base64 = meta
            .split(';')
            .any(|p| p.trim().eq_ignore_ascii_case("base64"));
        if !is_base64 {
            return Err("仅支持 base64 编码的 data URL".to_string());
        }
        let clean: String = data.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(clean.as_bytes())
            .map_err(|e| format!("base64 解码失败: {e}"))?;
        if bytes.is_empty() {
            return Err("图片内容为空".to_string());
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "图片超过 {}MB 上限",
                MAX_IMAGE_BYTES / 1024 / 1024
            ));
        }
        let mime = sniff_image_mime(&bytes).unwrap_or_else(|| {
            if is_valid_image_mime(&mime_raw) {
                mime_raw.clone()
            } else {
                "image/png".to_string()
            }
        });
        Ok(DecodedImage { bytes, mime })
    } else if s.starts_with("http://") || s.starts_with("https://") {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(15))
            .build();
        let resp = agent
            .get(s)
            .call()
            .map_err(|e| format!("下载图片失败: {e}"))?;
        let mut buf = Vec::new();
        resp.into_reader()
            .take((MAX_IMAGE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取图片字节失败: {e}"))?;
        if buf.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "图片超过 {}MB 上限",
                MAX_IMAGE_BYTES / 1024 / 1024
            ));
        }
        if buf.is_empty() {
            return Err("下载到的图片内容为空".to_string());
        }
        let mime = sniff_image_mime(&buf).unwrap_or_else(|| "image/png".to_string());
        Ok(DecodedImage { bytes: buf, mime })
    } else {
        Err("不支持的图片地址（仅支持 data URL / http(s) URL）".to_string())
    }
}

fn api_post_json(
    path: &str,
    body: &Value,
    jwt: &str,
    device_id: &str,
    machine_id: &str,
) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(UPLOAD_TIMEOUT_SECS))
        .build();
    let req = apply_ide_headers(
        agent.post(&format!("{IDE_API_HOST}{path}")),
        jwt,
        device_id,
        machine_id,
    );
    let resp = req.send_json(body.clone()).map_err(|e| match e {
        ureq::Error::Status(code, r) => {
            let text = r.into_string().unwrap_or_default();
            format!(
                "HTTP {code}: {}",
                text.chars().take(200).collect::<String>()
            )
        }
        other => format!("请求失败: {other}"),
    })?;
    let text = resp.into_string().unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(json!({"code": 0}));
    }
    serde_json::from_str::<Value>(&text).map_err(|e| {
        format!(
            "响应 JSON 解析失败: {e}（{}）",
            text.chars().take(120).collect::<String>()
        )
    })
}

fn apply_ide_headers(
    req: ureq::Request,
    jwt: &str,
    device_id: &str,
    machine_id: &str,
) -> ureq::Request {
    let jwt_raw = jwt.trim();
    let jwt_clean = jwt_raw
        .strip_prefix("Cloud-IDE-JWT ")
        .or_else(|| jwt_raw.strip_prefix("Bearer "))
        .unwrap_or(jwt_raw)
        .trim();
    req.set("Content-Type", "application/json")
        .set("Request-Traffic-Type", "prod")
        .set("User-Agent", "TraeClient/TTNet")
        .set("x-app-id", APP_ID)
        .set("x-app-version", IDE_VERSION)
        .set("x-app-version-code", IDE_VERSION_CODE)
        .set("x-bridge-transport", "aha")
        .set("x-device-brand", "CREFG-XX")
        .set("x-device-cpu", "Intel")
        .set("x-device-id", device_id)
        .set("x-device-type", "windows")
        .set("x-ide-token", jwt_clean)
        .set("x-ide-version", IDE_VERSION)
        .set("x-ide-version-code", IDE_VERSION_CODE)
        .set("x-ide-version-type", "stable")
        .set("x-lgw-req-sdk-type", "3")
        .set("x-machine-id", machine_id)
        .set("x-os-version", "Windows 11 Home China")
        .set("package-type", "stable_cn")
        .set("x-lscbd-aid", "787976")
        .set("x-lscbd-platform", "windows")
        .set("app-version", IDE_VERSION)
        .set("x-ss-dp", "787976")
}

/// 兼容 `{code, data}` 包装与裸数据两种响应结构
fn unwrap_api_data(v: &Value) -> Result<&Value, String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = v
                .get("message")
                .or_else(|| v.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return Err(format!("code={code} message={msg}"));
        }
    }
    Ok(v.get("data")
        .filter(|d| !d.is_null())
        .unwrap_or(v))
}

fn upload_one(
    img: &DecodedImage,
    jwt: &str,
    _uid: &str,
    device_id: &str,
    machine_id: &str,
) -> Result<String, String> {
    let (w, h) = image_dimensions(&img.bytes).unwrap_or((0, 0));
    let name = format!(
        "{}_{}x{}.trae",
        uuid::Uuid::new_v4().to_string().replace('-', ""),
        w,
        h
    );
    let mut prep_body = json!({
        "targets": [name],
        "biz_type": "image",
    });
    if w > 0 && h > 0 {
        prep_body["scale_param"] = json!({"width": w, "height": h});
    }
    let prep_resp = api_post_json(EP_GET_UPLOAD_URL, &prep_body, jwt, device_id, machine_id)?;
    let data = unwrap_api_data(&prep_resp)?.clone();
    let upload_host = data
        .get("upload_hosts")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "上传地址响应缺少 upload_hosts".to_string())?;
    let store_info = data
        .get("store_infos")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| "上传地址响应缺少 store_infos".to_string())?;
    let store_uri = store_info
        .get("store_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "上传地址响应缺少 store_uri".to_string())?
        .to_string();
    let auth = store_info
        .get("auth")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let override_id = store_info
        .get("override_resource_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let session_key = data
        .get("session_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let base = if upload_host.starts_with("http://") || upload_host.starts_with("https://") {
        upload_host.to_string()
    } else {
        format!("https://{upload_host}")
    };
    let put_url = format!(
        "{}/{}",
        base.trim_end_matches('/'),
        store_uri.trim_start_matches('/')
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(UPLOAD_TIMEOUT_SECS))
        .build();
    let mut req = agent
        .put(&put_url)
        .set("Content-Type", &img.mime)
        .set("Content-CRC32", &crc32_hex(&img.bytes));
    if !auth.is_empty() {
        req = req.set("Authorization", &auth);
    }
    let resp = req.send_bytes(&img.bytes).map_err(|e| match e {
        ureq::Error::Status(code, r) => {
            let text = r.into_string().unwrap_or_default();
            format!(
                "上传 PUT 失败 HTTP {code}: {}",
                text.chars().take(160).collect::<String>()
            )
        }
        other => format!("上传 PUT 请求失败: {other}"),
    })?;
    let _ = resp.into_string();

    if !session_key.is_empty() {
        let commit = json!({
            "oids": [store_uri],
            "success_oids": [store_uri],
            "session_key": session_key,
            "biz_type": "image",
        });
        // 提交响应可能为空体或 {code:0}；commit 失败不阻断上传结果——
        // 资源已 PUT 成功，image_id 仍可用（与官方客户端行为一致），仅降级保留可用性
        if let Err(_e) =
            api_post_json(EP_COMMIT_UPLOAD, &commit, jwt, device_id, machine_id)
                .and_then(|resp| unwrap_api_data(&resp).map(|_| ()))
        {
            // 无日志上下文时静默忽略；图片上传失败由调用方统一降级告警
        }
    }
    Ok(if !override_id.is_empty() {
        override_id
    } else {
        store_uri
    })
}

// ==================== 缓存 ====================

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cache_key(uid: &str, key: &str) -> String {
    format!("{uid}|{key}")
}

fn cache_get(uid: &str, key: &str) -> Option<String> {
    let map = IMAGE_ID_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_unix();
    guard.retain(|_, (_, ts)| now - *ts < IMAGE_ID_CACHE_TTL_SECS);
    guard
        .get(&cache_key(uid, key))
        .map(|(id, _)| id.clone())
}

fn cache_put(uid: &str, key: &str, id: &str) {
    let map = IMAGE_ID_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_unix();
    guard.retain(|_, (_, ts)| now - *ts < IMAGE_ID_CACHE_TTL_SECS);
    if guard.len() >= IMAGE_ID_CACHE_MAX {
        guard.clear();
    }
    guard.insert(cache_key(uid, key), (id.to_string(), now));
}

// ==================== 图片嗅探 / 尺寸 / CRC32 ====================

fn is_valid_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    )
}

fn sniff_image_mime(bytes: &[u8]) -> Option<String> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png".to_string());
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg".to_string());
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif".to_string());
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".to_string());
    }
    None
}

/// 轻量读取常见图片格式宽高（仅用于上传参数，解析失败返回 None）
fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    if bytes.len() >= 10 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                i += 2;
                continue;
            }
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if i + 4 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if matches!(
                marker,
                0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD
                    | 0xCE
                    | 0xCF
            ) && i + 9 <= bytes.len()
            {
                let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            if seg_len < 2 {
                break;
            }
            i += 2 + seg_len;
        }
    }
    if bytes.len() >= 30 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" => {
                let w = 1
                    + (bytes[24] as u32
                        | ((bytes[25] as u32) << 8)
                        | ((bytes[26] as u32) << 16));
                let h = 1
                    + (bytes[27] as u32
                        | ((bytes[28] as u32) << 8)
                        | ((bytes[29] as u32) << 16));
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            b"VP8 " => {
                let bits = u32::from_le_bytes([bytes[26], bytes[27], bytes[28], bytes[29]]);
                let w = bits & 0x3FFF;
                let h = (bits >> 16) & 0x3FFF;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            b"VP8L" => {
                if bytes.len() >= 25 && bytes[20] == 0x2F {
                    let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                    let w = (bits & 0x3FFF) + 1;
                    let h = ((bits >> 14) & 0x3FFF) + 1;
                    if w > 0 && h > 0 {
                        return Some((w, h));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn crc32_hex(data: &[u8]) -> String {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    format!("{:08x}", !crc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32_hex(b"123456789"), "cbf43926");
    }

    #[test]
    fn extract_image_urls_handles_openai_and_responses_shapes() {
        let content = json!([
            {"type": "text", "text": "看图"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
            {"type": "image_url", "image_url": "https://example.com/a.png"},
            {"type": "input_image", "image_url": "data:image/jpeg;base64,BBB"},
            {"type": "input_text", "text": "忽略"}
        ]);
        let urls = extract_image_urls(&content);
        assert_eq!(
            urls,
            vec![
                "data:image/png;base64,AAA".to_string(),
                "https://example.com/a.png".to_string(),
                "data:image/jpeg;base64,BBB".to_string(),
            ]
        );
    }

    #[test]
    fn collect_body_images_dedupes_same_image() {
        let body = serde_json::to_vec(&json!({
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "a"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}
                ]},
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,BBB"}}
                ]}
            ]
        }))
        .unwrap();
        let urls = collect_body_images(&body);
        assert_eq!(urls.len(), 2);
        assert!(body_has_images(&body));
        let text_only = serde_json::to_vec(&json!({
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        assert!(!body_has_images(&text_only));
    }

    #[test]
    fn png_dimensions_detected() {
        let mut png = vec![0u8; 33];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&640u32.to_be_bytes());
        png[20..24].copy_from_slice(&480u32.to_be_bytes());
        assert_eq!(image_dimensions(&png), Some((640, 480)));
        assert_eq!(sniff_image_mime(&png).as_deref(), Some("image/png"));
    }

    #[test]
    fn unwrap_api_data_handles_wrapped_and_raw() {
        let wrapped = json!({"code": 0, "data": {"upload_hosts": ["h"]}});
        assert_eq!(unwrap_api_data(&wrapped).unwrap()["upload_hosts"][0], "h");
        let raw = json!({"upload_hosts": ["h"]});
        assert_eq!(unwrap_api_data(&raw).unwrap()["upload_hosts"][0], "h");
        let bad = json!({"code": 1001, "message": "invalid token"});
        assert!(unwrap_api_data(&bad).unwrap_err().contains("1001"));
    }
}
