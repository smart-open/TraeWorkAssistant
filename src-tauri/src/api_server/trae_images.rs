//! Trae cloud_agent 图片上传：把请求里的 image_url 转成账号维度的 image_id。
//!
//! cloud_agent 的 `user_input.messages` 支持 `{type:"text"}` 与 `{type:"image",image_id}`；
//! image_id 需走 Trae IDE 资源上传三段式（申请上传地址 → PUT → commit），且是账号维度资源。
//! 这里按 `(uid, url_hash)` 缓存 1 小时；换号重试时每个账号独立上传。上传失败仅降级为文本占位。

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const IDE_API_BASE: &str = "https://api5-normal.mchost.guru";
const GET_UPLOAD_URL_PATH: &str = "/api/ide/v1/get_resource_upload_url";
const COMMIT_UPLOAD_PATH: &str = "/api/ide/v1/commit_resource_upload_result";
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const CACHE_TTL_SECS: u64 = 3600;

struct CacheEntry {
    image_id: String,
    expires: Instant,
}

fn image_cache() -> &'static Mutex<HashMap<(String, String), CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(uid: &str, hash: &str) -> Option<String> {
    let mut g = image_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = g.get(&(uid.to_string(), hash.to_string())) {
        if e.expires > Instant::now() {
            return Some(e.image_id.clone());
        }
        g.remove(&(uid.to_string(), hash.to_string()));
    }
    None
}

fn cache_put(uid: &str, hash: &str, image_id: &str) {
    let mut g = image_cache().lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|_, v| v.expires > Instant::now());
    g.insert(
        (uid.to_string(), hash.to_string()),
        CacheEntry { image_id: image_id.to_string(), expires: Instant::now() + Duration::from_secs(CACHE_TTL_SECS) },
    );
}

/// URL 的短 hash（SHA-256 前 16 字节 = 32 hex），作为提取/缓存键。
pub fn url_hash(url: &str) -> String {
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    let out = h.finalize();
    out.iter().take(16).map(|b| format!("{:02x}", b)).collect()
}

/// content block 中取图片地址：兼容 image_url 的对象/字符串、input_image、url 字段。
pub fn image_block_url(b: &Value) -> Option<String> {
    let typ = b.get("type").and_then(Value::as_str).unwrap_or("");
    if typ != "image_url" && typ != "input_image" && typ != "image" {
        return None;
    }
    let candidates = [b.get("image_url"), b.get("url"), b.get("image_url").and_then(|v| v.get("url"))];
    for c in candidates.iter().flatten() {
        if let Some(s) = c.as_str() {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
        if let Some(s) = c.get("url").and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
    }
    None
}

/// 按请求中出现的顺序提取去重后的图片（hash, url）。
pub fn image_refs_from_messages(msgs: &[Value]) -> Vec<(String, String)> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, String)> = Vec::new();
    for m in msgs {
        if let Some(arr) = m.get("content").and_then(Value::as_array) {
            for b in arr {
                if let Some(url) = image_block_url(b) {
                    let h = url_hash(&url);
                    if seen.insert(h.clone()) {
                        out.push((h, url));
                    }
                }
            }
        }
    }
    out
}

pub fn body_has_images(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return false; };
    let msgs = v.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    !image_refs_from_messages(&msgs).is_empty()
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

fn sniff_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) { "image/png" }
    else if bytes.starts_with(&[0xFF, 0xD8]) { "image/jpeg" }
    else if bytes.starts_with(b"GIF8") { "image/gif" }
    else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" { "image/webp" }
    else { "application/octet-stream" }
}

fn image_dims(bytes: &[u8]) -> (u32, u32) {
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (w, h);
    }
    if bytes.len() >= 10 && bytes.starts_with(b"GIF8") {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return (w, h);
    }
    if bytes.len() >= 4 && bytes.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF { i += 1; continue; }
            let marker = bytes[i + 1];
            if marker == 0xD8 || marker == 0xD9 { i += 2; continue; }
            if i + 3 >= bytes.len() { break; }
            let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if seg_len < 2 { break; }
            if (marker >= 0xC0 && marker <= 0xC3) || (marker >= 0xC5 && marker <= 0xC7) || (marker >= 0xC9 && marker <= 0xCB) || (marker >= 0xCD && marker <= 0xCF) {
                if i + 8 < bytes.len() {
                    let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                    let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                    return (w, h);
                }
            }
            i += 2 + seg_len;
        }
        return (0, 0);
    }
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" => {
                let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
                let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
                return (w, h);
            }
            b"VP8 " => {
                if bytes.len() >= 30 && bytes[23..26] == [0x9d, 0x01, 0x2a] {
                    let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
                    let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
                    return (w, h);
                }
            }
            _ => {}
        }
    }
    (0, 0)
}

/// 读原图：data URL（仅 base64）解码；http(s) 下载；上限 20MB。返回 (bytes, mime)。
fn load_image_bytes(agent: &ureq::Agent, url: &str) -> Result<(Vec<u8>, String), String> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, payload) = rest.split_once(',').ok_or("data URL 缺少逗号")?;
        if !meta.to_lowercase().contains(";base64") { return Err("data URL 不是 base64 编码".into()); }
        let mime = meta.split(';').next().unwrap_or("").trim();
        let cleaned: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD.decode(cleaned).map_err(|e| format!("base64 解码失败: {e}"))?;
        if bytes.len() > MAX_IMAGE_BYTES { return Err("图片超过 20MB 上限".into()); }
        let mime = if mime.is_empty() || mime == "application/octet-stream" { sniff_mime(&bytes).to_string() } else { mime.to_string() };
        return Ok((bytes, mime));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("不支持的图片地址类型".into());
    }
    let resp = agent.get(url).call().map_err(|e| format!("下载图片失败: {e}"))?;
    let ctype = resp.header("content-type").unwrap_or("").split(';').next().unwrap_or("").trim().to_string();
    let mut buf: Vec<u8> = Vec::new();
    resp.into_reader().take((MAX_IMAGE_BYTES + 1) as u64).read_to_end(&mut buf).map_err(|e| format!("读取图片失败: {e}"))?;
    if buf.len() > MAX_IMAGE_BYTES { return Err("图片超过 20MB 上限".into()); }
    if buf.is_empty() { return Err("图片内容为空".into()); }
    let mime = if ctype.starts_with("image/") { ctype } else { sniff_mime(&buf).to_string() };
    Ok((buf, mime))
}

fn ide_request(mut req: ureq::Request, jwt: &str, device_id: &str, machine_id: &str) -> ureq::Request {
    let token = jwt.trim();
    let token = token.strip_prefix("Cloud-IDE-JWT ").or_else(|| token.strip_prefix("Bearer ")).unwrap_or(token).trim();
    req = req
        .set("x-ide-token", token)
        .set("x-app-id", super::APP_ID)
        .set("x-app-version", super::IDE_VERSION)
        .set("x-app-version-code", super::IDE_VERSION_CODE)
        .set("x-ide-version", super::IDE_VERSION)
        .set("x-ide-version-code", super::IDE_VERSION_CODE)
        .set("x-ide-version-type", "stable")
        .set("x-bridge-transport", "aha")
        .set("x-device-id", device_id)
        .set("x-machine-id", machine_id)
        .set("User-Agent", "TraeClient/TTNet")
        .set("Request-Traffic-Type", "prod")
        .set("package-type", "stable_cn");
    req
}

fn resp_json(resp: ureq::Response, what: &str) -> Result<Value, String> {
    let txt = resp.into_string().map_err(|e| format!("{what} 读取响应失败: {e}"))?;
    let v: Value = serde_json::from_str(&txt).map_err(|e| format!("{what} 响应非 JSON: {e}; body={}", &txt[..txt.len().min(240)]))?;
    if let Some(code) = v.get("code") {
        let ok = code.as_i64().map_or(code.as_str() == Some("0"), |n| n == 0);
        if !ok { return Err(format!("{what} 业务失败: {}", &txt[..txt.len().min(300)])); }
    }
    Ok(v)
}

fn upload_one(agent: &ureq::Agent, data_dir: &Path, bytes: &[u8], mime: &str, jwt: &str, device_id: &str, machine_id: &str) -> Result<String, String> {
    let (w, h) = image_dims(bytes);
    let uuid = uuid::Uuid::new_v4().simple().to_string();
    let target = if w > 0 && h > 0 { format!("{uuid}_{w}x{h}.trae") } else { format!("{uuid}.trae") };
    let mut start_body = json!({ "targets": [target], "biz_type": "image" });
    if w > 0 && h > 0 { start_body["scale_param"] = json!({ "width": w, "height": h }); }
    let url = format!("{IDE_API_BASE}{GET_UPLOAD_URL_PATH}");
    let resp = ide_request(agent.post(&url).set("Content-Type", "application/json"), jwt, device_id, machine_id)
        .send_json(start_body)
        .map_err(|e| format!("get_resource_upload_url 请求失败: {e}"))?;
    let root = resp_json(resp, "get_resource_upload_url")?;
    let data = root.get("data").unwrap_or(&root);
    let host = data.pointer("/upload_hosts/0").and_then(Value::as_str).ok_or("响应缺少 upload_hosts[0]")?;
    let store_uri = data.pointer("/store_infos/0/store_uri").and_then(Value::as_str).ok_or("响应缺少 store_uri")?;
    let auth = data.pointer("/store_infos/0/auth").and_then(Value::as_str).unwrap_or("");
    let override_id = data.pointer("/store_infos/0/override_resource_id").and_then(Value::as_str).unwrap_or("");
    let session_key = data.get("session_key").and_then(Value::as_str).unwrap_or("");
    let base = if host.starts_with("http://") || host.starts_with("https://") { host.trim_end_matches('/').to_string() } else { format!("https://{}", host.trim_end_matches('/')) };
    let put_url = format!("{}/{}", base, store_uri.trim_start_matches('/'));
    let crc = format!("{:08x}", crc32(bytes));
    let mut put = agent.put(&put_url)
        .set("Content-Type", mime)
        .set("Content-CRC32", &crc);
    if !auth.is_empty() { put = put.set("Authorization", auth); }
    put.send_bytes(bytes).map_err(|e| format!("PUT 图片失败: {e}"))?;
    // commit：有 session_key 才需要；失败不阻断（资源已上传，image_id 可用）
    if !session_key.is_empty() {
        let commit = json!({ "oids": [store_uri], "success_oids": [store_uri], "session_key": session_key, "biz_type": "image" });
        let url = format!("{IDE_API_BASE}{COMMIT_UPLOAD_PATH}");
        match ide_request(agent.post(&url).set("Content-Type", "application/json"), jwt, device_id, machine_id).send_json(commit) {
            Ok(r) => { if let Err(e) = resp_json(r, "commit_resource_upload_result") { crate::fs_utils::app_log(data_dir, &format!("[trae_images] commit 警告: {e}")); } }
            Err(e) => { crate::fs_utils::app_log(data_dir, &format!("[trae_images] commit 请求警告: {e}")); }
        }
    }
    Ok(if !override_id.is_empty() { override_id.to_string() } else { store_uri.to_string() })
}

fn image_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_write(Duration::from_secs(60))
        .timeout_read(Duration::from_secs(60))
        .build()
}

/// 为当前账号上传请求里的全部图片，返回 hash → image_id（仅成功项）。
/// 同一账号同 URL 1 小时内走缓存；网络/解析失败只记日志并跳过该图。
pub fn prepare_images_for_account(body: &[u8], data_dir: &Path, jwt: &str, uid: &str, device_id: &str, machine_id: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return out; };
    let msgs = v.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let refs = image_refs_from_messages(&msgs);
    if refs.is_empty() { return out; }
    let agent = image_agent();
    for (hash, url) in refs {
        if let Some(id) = cache_get(uid, &hash) {
            out.insert(hash, id);
            continue;
        }
        let result = (|| -> Result<String, String> {
            let (bytes, mime) = load_image_bytes(&agent, &url)?;
            upload_one(&agent, data_dir, &bytes, &mime, jwt, device_id, machine_id)
        })();
        match result {
            Ok(id) => {
                crate::fs_utils::app_log(data_dir, &format!("[trae_images] 图片已上传 uid={uid} hash={} image_id={id}", &hash[..hash.len().min(12)]));
                cache_put(uid, &hash, &id);
                out.insert(hash, id);
            }
            Err(e) => {
                crate::fs_utils::app_log(data_dir, &format!("[trae_images] 图片上传失败，降级文本占位 uid={uid} hash={}: {e}", &hash[..hash.len().min(12)]));
            }
        }
    }
    out
}