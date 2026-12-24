//! Trae cloud_agent 图片上传（PR #302 移植）：把请求里的 image_url 转成账号维度的
//! image_id（issue #277 链路补全）。
//!
//! cloud_agent 的 `user_input.messages` 支持 `{type:"text"}` 与
//! `{type:"image",image_id}` 混排；image_id 需走 Trae IDE 资源上传三段式
//! （get_resource_upload_url 申请地址 → PUT 带 Content-CRC32 → commit 上报），
//! 且是**账号维度**资源：换号重试时每个账号独立上传。
//!
//! 策略（与 PR #302 一致 + 本仓审查补强）：
//! - 按 `(uid, sha256(url)[:16])` 缓存 1 小时（同账号同图免重复上传）；
//! - data URL 仅 base64 解码；http(s) 下载前过 `wb_toolexec::url_allowed` SSRF
//!   校验（客户端可控 URL 的服务端出站），agent `redirects(0)` fail-closed；
//! - 20MB 上限；
//! - 上传失败仅落日志并降级为正文 `[image]` 文本占位，不阻断请求、不冷却账号。

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Trae IDE 资源上传 API（PR #302 实测形态）
const IDE_API_BASE: &str = "https://api5-normal.mchost.guru";
const GET_UPLOAD_URL_PATH: &str = "/api/ide/v1/get_resource_upload_url";
const COMMIT_UPLOAD_PATH: &str = "/api/ide/v1/commit_resource_upload_result";
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const CACHE_TTL_SECS: u64 = 3600;
/// 缓存条目数上限（审查加固：TTL 之外的无界防线——每条 ~200B，1h 窗口内
/// 大量唯一图片 URL 的内存上界控制在 ~2MB；超限整表清空代价仅为重传）
const MAX_IMAGE_CACHE_ENTRIES: usize = 10_000;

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
    if g.len() >= MAX_IMAGE_CACHE_ENTRIES {
        g.clear();
    }
    g.insert(
        (uid.to_string(), hash.to_string()),
        CacheEntry {
            image_id: image_id.to_string(),
            expires: Instant::now() + Duration::from_secs(CACHE_TTL_SECS),
        },
    );
}

/// URL 的短 hash（SHA-256 前 16 字节 = 32 hex），作为提取/缓存键。
pub fn url_hash(url: &str) -> String {
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    let out = h.finalize();
    out.iter().take(16).map(|b| format!("{:02x}", b)).collect()
}

/// content block 中取图片地址：兼容 image_url（对象/字符串）、input_image、image
/// 三类 type（PR #302 口径）；非图片块返回 None。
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

/// 请求体字节级图片预扫（审查修复 2026-12-24 D，无图热路径门控）：O(n) 扫描
/// "image" 子串，零分配零 JSON 解析——MB 级 body 的无图请求不再为图片门控整包
/// serde 解析。三种图片块 type（image_url/input_image/image）与字段名均含
/// "image" 子串，预扫不命中即必无图片块；误报（prompt 文本恰好含 "image" 一词）
/// 落入完整解析 body_has_images 不影响正确性。调用侧须以
/// `body_may_contain_images(&b) && body_has_images(&b)` 组合消费
pub fn body_may_contain_images(b: &[u8]) -> bool {
    const NEEDLE: &[u8; 5] = b"image";
    b.len() >= NEEDLE.len() && b.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

/// 请求体是否含图片块（对冲入口用：含图请求跳过首字对冲——image_id 归属主账号，
/// 对冲副号重建请求体会出现资源归属错乱）。调用方应置于大 body 短路之后，
/// 避免热路径无谓 JSON 解析。
pub fn body_has_images(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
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
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

/// 读原图：data URL（仅 base64）解码；http(s) 下载；上限 20MB。返回 (bytes, mime)。
fn load_image_bytes(agent: &ureq::Agent, url: &str) -> Result<(Vec<u8>, String), String> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, payload) = rest.split_once(',').ok_or("data URL 缺少逗号")?;
        if !meta.to_lowercase().contains(";base64") {
            return Err("data URL 不是 base64 编码".into());
        }
        // 声明 mime 不再读取（2026-12-24 M 加固：一律魔数嗅探，声明仅作参考丢弃）
        let cleaned: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .map_err(|e| format!("base64 解码失败: {e}"))?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err("图片超过 20MB 上限".into());
        }
        // 审查加固（2026-12-24 M）：声明 mime 仅作参考一律丢弃，按魔数嗅探——
        // image/svg+xml 可携带脚本、伪造 image/png 的任意字节不得直达上游资源
        // 存储；嗅探结果非 image/* 光栅类型（png/jpeg/gif/webp 之外）fail-closed
        // 拒收不上传
        let mime = sniff_mime(&bytes).to_string();
        if !matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
            return Err(format!("不支持的图片类型（嗅探 {mime}，仅 PNG/JPEG/GIF/WebP）"));
        }
        return Ok((bytes, mime));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("不支持的图片地址类型".into());
    }
    // 审查修复（SSRF 防护，审查 P2 纪律）：客户端可控 URL 的服务端出站下载，
    // 先过 wb_toolexec::url_allowed（WHATWG 解析精确识别 IPv4 变体/私网/环回/
    // 链路本地/localhost，fail-closed）；重定向由 image_agent redirects(0) 关闭
    super::wb_toolexec::url_allowed(url)?;
    let resp = agent.get(url).call().map_err(|e| format!("下载图片失败: {e}"))?;
    // 审查修复（四轮 B-L2，2026-12-24）：redirects(0) 下 3xx 以 Ok 返回——显式
    // 报「重定向被拒」，不再落入魔数嗅探失败分支误报「不支持的图片类型」误导
    // 排障（SSRF fail-closed 语义不变，仅归因可读）
    if (300..400).contains(&resp.status()) {
        return Err(format!(
            "图片地址重定向被拒绝（SSRF 防护，status={}）",
            resp.status()
        ));
    }
    // 声明 content-type 不再读取（2026-12-24 M 加固：一律魔数嗅探，声明仅作
    // 参考丢弃，伪造 image/* 头不构成绕过）
    let mut buf: Vec<u8> = Vec::new();
    resp.into_reader()
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取图片失败: {e}"))?;
    if buf.len() > MAX_IMAGE_BYTES {
        return Err("图片超过 20MB 上限".into());
    }
    if buf.is_empty() {
        return Err("图片内容为空".into());
    }
    // 审查加固（2026-12-24 M）：声明 content-type 仅作参考一律丢弃，按魔数嗅探
    // （同 data URL 分支口径）——伪造 image/png 的任意字节不得直达上游资源存储；
    // 非 image/* 光栅类型 fail-closed 拒收不上传
    let mime = sniff_mime(&buf).to_string();
    if !matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
        return Err(format!("不支持的图片类型（嗅探 {mime}，仅 PNG/JPEG/GIF/WebP）"));
    }
    Ok((buf, mime))
}

fn ide_request(
    mut req: ureq::Request,
    jwt: &str,
    device_id: &str,
    machine_id: &str,
) -> ureq::Request {
    let token = jwt.trim();
    let token = token
        .strip_prefix("Cloud-IDE-JWT ")
        .or_else(|| token.strip_prefix("Bearer "))
        .unwrap_or(token)
        .trim();
    req = req
        .set("x-ide-token", token)
        .set("x-app-id", super::APP_ID)
        .set("x-app-version", super::trae_agent::AGENT_V3_VERSION)
        .set("x-app-version-code", super::trae_agent::AGENT_V3_VERSION_CODE)
        .set("x-ide-version", super::trae_agent::AGENT_V3_VERSION)
        .set("x-ide-version-code", super::trae_agent::AGENT_V3_VERSION_CODE)
        .set("x-ide-version-type", "stable")
        .set("x-bridge-transport", "aha")
        .set("x-user-region", "CN")
        .set("x-device-id", device_id)
        .set("x-machine-id", machine_id)
        .set("User-Agent", "TraeClient/TTNet")
        .set("Request-Traffic-Type", "prod")
        .set("package-type", "stable_cn");
    req
}

fn resp_json(resp: ureq::Response, what: &str) -> Result<Value, String> {
    let txt = resp.into_string().map_err(|e| format!("{what} 读取响应失败: {e}"))?;
    // 审查修复：错误体按 UTF-8 字符边界截断（原字节切片在多字节错误体上 panic）
    let v: Value = serde_json::from_str(&txt)
        .map_err(|e| format!("{what} 响应非 JSON: {e}; body={}", trunc_utf8(&txt, 240)))?;
    if let Some(code) = v.get("code") {
        let ok = code.as_i64().map_or(code.as_str() == Some("0"), |n| n == 0);
        if !ok {
            return Err(format!("{what} 业务失败: {}", trunc_utf8(&txt, 300)));
        }
    }
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
fn upload_one(
    agent: &ureq::Agent,
    data_dir: &Path,
    bytes: &[u8],
    mime: &str,
    jwt: &str,
    device_id: &str,
    machine_id: &str,
    deadline: std::time::Instant,
) -> Result<String, String> {
    // 三轮审查修复（A-M3，2026-12-24）：IMAGE_TOTAL_BUDGET 只在图片间检查，
    // 单图内部 get_upload_url + PUT + commit 三请求各挂 60s 总超时，慢滴上游
    // 最坏单图 ~180s 钉住轮换线程——步间超预算即放弃该图（外层降级文本占位）
    let budget_left = |what: &str| -> Result<(), String> {
        if std::time::Instant::now() >= deadline {
            return Err(format!("图片处理总预算耗尽（{what} 前）"));
        }
        Ok(())
    };
    budget_left("get_upload_url")?;
    let (w, h) = image_dims(bytes);
    let uuid = uuid::Uuid::new_v4().simple().to_string();
    let target = if w > 0 && h > 0 {
        format!("{uuid}_{w}x{h}.trae")
    } else {
        format!("{uuid}.trae")
    };
    let mut start_body = json!({ "targets": [target], "biz_type": "image" });
    if w > 0 && h > 0 {
        start_body["scale_param"] = json!({ "width": w, "height": h });
    }
    let url = format!("{IDE_API_BASE}{GET_UPLOAD_URL_PATH}");
    let resp = ide_request(
        agent.post(&url).set("Content-Type", "application/json"),
        jwt,
        device_id,
        machine_id,
    )
    .send_json(start_body)
    .map_err(|e| format!("get_resource_upload_url 请求失败: {e}"))?;
    let root = resp_json(resp, "get_resource_upload_url")?;
    let data = root.get("data").unwrap_or(&root);
    let host = data
        .pointer("/upload_hosts/0")
        .and_then(Value::as_str)
        .ok_or("响应缺少 upload_hosts[0]")?;
    let store_uri = data
        .pointer("/store_infos/0/store_uri")
        .and_then(Value::as_str)
        .ok_or("响应缺少 store_uri")?;
    let auth = data.pointer("/store_infos/0/auth").and_then(Value::as_str).unwrap_or("");
    let override_id = data
        .pointer("/store_infos/0/override_resource_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_key = data.get("session_key").and_then(Value::as_str).unwrap_or("");
    let base = if host.starts_with("http://") || host.starts_with("https://") {
        host.trim_end_matches('/').to_string()
    } else {
        format!("https://{}", host.trim_end_matches('/'))
    };
    let put_url = format!("{}/{}", base, store_uri.trim_start_matches('/'));
    // 二轮审查修复（SSRF 对称加固，2026-12-24）：上传 PUT 目标 host 来自上游
    // get_resource_upload_url 响应（半可信），与下载侧 url_allowed 同口径
    // fail-closed——上游响应被污染时可把带 Authorization 头的 PUT 引向内网
    super::wb_toolexec::url_allowed(&put_url)?;
    budget_left("PUT 上传")?;
    let crc = format!("{:08x}", crc32(bytes));
    let mut put = agent
        .put(&put_url)
        .set("Content-Type", mime)
        .set("Content-CRC32", &crc);
    if !auth.is_empty() {
        put = put.set("Authorization", auth);
    }
    // 五轮审查修复（B-M1）：PUT 响应状态校验——image_agent redirects(0) 下 3xx
    // 以 Ok 返回（与下载侧同形态），上游半可信 upload_hosts 重定向时资源实际
    // 未落盘，此前响应整体丢弃会继续 commit 上报无效 image_id 且无日志可排障；
    // 与下载侧 3xx 显式拒绝口径对称。4xx/5xx 由 ureq Err 路径覆盖，此处不会到达
    let put_resp = put.send_bytes(bytes).map_err(|e| format!("PUT 图片失败: {e}"))?;
    if (300..400).contains(&put_resp.status()) {
        return Err(format!(
            "PUT 上传重定向被拒绝（SSRF 防护，status={}）",
            put_resp.status()
        ));
    }
    // commit：有 session_key 才需要；失败不阻断（资源已上传，image_id 可用）
    if !session_key.is_empty() {
        // 三轮审查修复（A-M3）：确认步骤前超预算则跳过 commit（commit 本就是
        // 失败不阻断的尽力确认，跳过不影响资源可用性），image_id 照常返回
        if budget_left("commit").is_ok() {
            let commit = json!({
                "oids": [store_uri],
                "success_oids": [store_uri],
                "session_key": session_key,
                "biz_type": "image",
            });
            let url = format!("{IDE_API_BASE}{COMMIT_UPLOAD_PATH}");
            match ide_request(
                agent.post(&url).set("Content-Type", "application/json"),
                jwt,
                device_id,
                machine_id,
            )
            .send_json(commit)
            {
                Ok(r) => {
                    if let Err(e) = resp_json(r, "commit_resource_upload_result") {
                        crate::fs_utils::app_log(data_dir, &format!("[trae_images] commit 警告: {e}"));
                    }
                }
                Err(e) => {
                    crate::fs_utils::app_log(data_dir, &format!("[trae_images] commit 请求警告: {e}"));
                }
            }
        }
    }
    Ok(if !override_id.is_empty() {
        override_id.to_string()
    } else {
        store_uri.to_string()
    })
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
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if marker == 0xD8 || marker == 0xD9 {
                i += 2;
                continue;
            }
            // 审查修复（2026-12-24 L）：无长度段标记不计长度直接跳过——0x01 TEM、
            // 0xD0-0xD7 RSTn 后继字节不是段长度，按 seg_len 误读会把游标错位到
            // 随机位置，可能提前 break 返回 (0,0)
            if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                i += 2;
                continue;
            }
            if i + 3 >= bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if seg_len < 2 {
                break;
            }
            if (0xC0..=0xC3).contains(&marker)
                || (0xC5..=0xC7).contains(&marker)
                || (0xC9..=0xCB).contains(&marker)
                || (0xCD..=0xCF).contains(&marker)
            {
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

/// 单请求图片数量上限（M2 审查修复）：image_refs 无上限时最坏发生
/// 「轮换次数 × N 图 × 20MB」的下载+上传放大——超限部分不上传，payload 侧
/// 对未上传图片降级 `[image]` 文本占位
const MAX_IMAGES_PER_REQUEST: usize = 8;

/// 单请求图片处理总预算（M3 审查修复）：单次操作各有超时但整体无上限，慢滴
/// 服务端可让轮换阻塞线程近乎无限期挂起——超时后剩余图片降级占位，请求收敛
const IMAGE_TOTAL_BUDGET: Duration = Duration::from_secs(90);

fn image_agent() -> ureq::Agent {
    // 审查修复（SSRF 补强，对齐 wb_toolexec 惯例）：redirects(0)——图片下载 URL
    // 与上传响应的 302 均可被引导至内网地址（盲探测面），且跨宿主重定向可能
    // 携带 x-ide-token/Authorization 头外泄；302 一律 fail-closed 明示失败
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_write(Duration::from_secs(60))
        .timeout_read(Duration::from_secs(60))
        // 二轮审查修复 M1（2026-12-24）：单请求总超时 60s 硬上界——原仅 per-read
        // 60s，慢滴服务端（每 59s 发 1 字节）可让单张 20MB 图片下载持续数小时，
        // IMAGE_TOTAL_BUDGET 90s 只在图片间检查对此完全失效，轮换线程被钉死在
        // spawn_blocking 上。总超时后单请求最坏 60s，超预算图片走既有 [image]
        // 占位降级（与「请求收敛」设计承诺一致；合法慢速大图降占位属可接受代价）
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build()
}

/// 字节上限的 UTF-8 安全截断（不切在多字节字符中间，防 panic）
fn trunc_utf8(s: &str, max_bytes: usize) -> &str {
    let mut end = 0usize;
    for (i, c) in s.char_indices() {
        if i + c.len_utf8() > max_bytes {
            break;
        }
        end = i + c.len_utf8();
    }
    &s[..end]
}

/// 为当前账号上传请求里的全部图片，返回 hash → image_id（仅成功项）。
/// 同一账号同 URL 1 小时内走缓存；网络/解析失败只记日志并跳过该图
/// （payload 侧降级为正文 `[image]` 文本占位）。
pub fn prepare_images_for_account(
    body: &[u8],
    data_dir: &Path,
    jwt: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return out;
    };
    let msgs = v.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let refs = image_refs_from_messages(&msgs);
    if refs.is_empty() {
        return out;
    }
    let agent = image_agent();
    let started = std::time::Instant::now();
    let mut uncached_seen = 0usize;
    for (hash, url) in refs {
        // 缓存命中零成本（二轮审查修复）：先查缓存再判上限/预算——数量上限与
        // 总时长预算只应约束「下载+上传」的资源放大，已缓存图片不受其误伤
        if let Some(id) = cache_get(uid, &hash) {
            out.insert(hash, id);
            continue;
        }
        // M2/M3 审查修复：数量上限与总时长预算——超限部分不上传，
        // payload 侧对未上传图片降级 `[image]` 文本占位（请求收敛不放大）
        if uncached_seen >= MAX_IMAGES_PER_REQUEST {
            // 审查修复（四轮 B-L5）：轮换循环内每账号各调一次本函数，超限日志
            // 按 key 去重防单请求最多 MAX_ROTATE 条同文
            crate::fs_utils::app_log_once(
                data_dir,
                "trae_images_over_max",
                &format!(
                    "[trae_images] 未缓存图片数量超上限 {MAX_IMAGES_PER_REQUEST}，剩余图片降级文本占位 uid={uid}"
                ),
            );
            break;
        }
        if started.elapsed() > IMAGE_TOTAL_BUDGET {
            crate::fs_utils::app_log_once(
                data_dir,
                "trae_images_over_budget",
                &format!(
                    "[trae_images] 图片处理总预算 {}s 超时，剩余图片降级文本占位 uid={uid}",
                    IMAGE_TOTAL_BUDGET.as_secs()
                ),
            );
            break;
        }
        uncached_seen += 1;
        let result = (|| -> Result<String, String> {
            let (bytes, mime) = load_image_bytes(&agent, &url)?;
            upload_one(
                &agent,
                data_dir,
                &bytes,
                &mime,
                jwt,
                device_id,
                machine_id,
                started + IMAGE_TOTAL_BUDGET,
            )
        })();
        match result {
            Ok(id) => {
                crate::fs_utils::app_log(
                    data_dir,
                    &format!(
                        "[trae_images] 图片已上传 uid={uid} hash={} image_id={id}",
                        &hash[..hash.len().min(12)]
                    ),
                );
                cache_put(uid, &hash, &id);
                out.insert(hash, id);
            }
            Err(e) => {
                crate::fs_utils::app_log(
                    data_dir,
                    &format!(
                        "[trae_images] 图片上传失败，降级文本占位 uid={uid} hash={}: {e}",
                        &hash[..hash.len().min(12)]
                    ),
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CRC32 标准测试向量："123456789" → 0xCBF43926
    #[test]
    fn t01_crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    /// 魔数 sniff：PNG/JPEG/GIF/WEBP 与兜底
    #[test]
    fn t02_sniff_mime() {
        assert_eq!(sniff_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]), "image/png");
        assert_eq!(sniff_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(sniff_mime(b"GIF89a"), "image/gif");
        let mut webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ".to_vec();
        webp.resize(30, 0);
        assert_eq!(sniff_mime(&webp), "image/webp");
        assert_eq!(sniff_mime(b"not an image"), "application/octet-stream");
    }

    /// url_hash：稳定 + 对不同 URL 不同
    #[test]
    fn t03_url_hash_stable() {
        let a = url_hash("data:image/png;base64,AAAA");
        assert_eq!(a, url_hash("data:image/png;base64,AAAA"));
        assert_eq!(a.len(), 32);
        assert_ne!(a, url_hash("https://example.com/a.png"));
    }

    /// image_block_url：三类 type + 对象/字符串 image_url 形态；非图片块 None
    #[test]
    fn t04_image_block_url() {
        assert_eq!(
            image_block_url(&serde_json::json!({"type":"image_url","image_url":{"url":"https://a/b.png"}})),
            Some("https://a/b.png".to_string())
        );
        assert_eq!(
            image_block_url(&serde_json::json!({"type":"image_url","image_url":"https://a/b.png"})),
            Some("https://a/b.png".to_string())
        );
        assert_eq!(
            image_block_url(&serde_json::json!({"type":"input_image","url":"https://a/b.png"})),
            Some("https://a/b.png".to_string())
        );
        assert_eq!(
            image_block_url(&serde_json::json!({"type":"image","url":"data:image/png;base64,AA"})),
            Some("data:image/png;base64,AA".to_string())
        );
        assert_eq!(image_block_url(&serde_json::json!({"type":"text","text":"hi"})), None);
        // 图片 type 但无 URL → None（不产出占位）
        assert_eq!(image_block_url(&serde_json::json!({"type":"image"})), None);
    }

    /// image_refs_from_messages：跨消息去重、保序、只看数组 content
    #[test]
    fn t05_image_refs_dedup_order() {
        let msgs = vec![
            serde_json::json!({"role":"user","content":"plain string"}),
            serde_json::json!({"role":"user","content":[
                {"type":"text","text":"看图"},
                {"type":"image_url","image_url":{"url":"https://a/1.png"}}
            ]}),
            serde_json::json!({"role":"user","content":[
                {"type":"image_url","image_url":{"url":"https://a/1.png"}},
                {"type":"image_url","image_url":{"url":"https://a/2.png"}}
            ]}),
        ];
        let refs = image_refs_from_messages(&msgs);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].1, "https://a/1.png");
        assert_eq!(refs[1].1, "https://a/2.png");
        // 与 image_block_url 的 hash 一致
        assert_eq!(refs[0].0, url_hash("https://a/1.png"));
    }

    /// body_has_images：含图 true、纯文本/坏 JSON false
    #[test]
    fn t06_body_has_images() {
        let with_img = serde_json::json!({"model":"m","messages":[
            {"role":"user","content":[{"type":"image_url","image_url":{"url":"https://a/1.png"}}]}
        ]});
        assert!(body_has_images(serde_json::to_vec(&with_img).unwrap().as_slice()));
        let no_img = serde_json::json!({"model":"m","messages":[{"role":"user","content":"hi"}]});
        assert!(!body_has_images(serde_json::to_vec(&no_img).unwrap().as_slice()));
        assert!(!body_has_images(b"not json"));
    }

    /// 审查修复：trunc_utf8 多字节字符边界不 panic（原 &txt[..min(240)] 在
    /// 中文错误体上会切进 UTF-8 序列中间 panic）
    #[test]
    fn t07_trunc_utf8_char_boundary() {
        // 纯 ASCII：语义等同字节截断
        assert_eq!(trunc_utf8("abcdefgh", 4), "abcd");
        // 中文三字节：240 字节边界内 80 个字符整，第 81 个整体丢弃不 panic
        let s = "中".repeat(100);
        assert_eq!(trunc_utf8(&s, 240).chars().count(), 80);
        // 空串与短串
        assert_eq!(trunc_utf8("", 240), "");
        assert_eq!(trunc_utf8("短", 240), "短");
    }

    /// 审查修复（SSRF）：http(s) 下载分支先过 url_allowed——私网/环回/
    /// localhost/IPv4 变体在发起网络请求前即拒绝（fail-closed）
    #[test]
    fn t08_load_image_ssrf_guard() {
        let agent = image_agent();
        for url in [
            "http://127.0.0.1/x.png",
            "http://localhost/x.png",
            "http://10.0.0.5/a.png",
            "http://192.168.1.2/a.png",
            "http://169.254.169.254/latest/meta-data",
            "http://0x7f000001/a.png",
            "http://2130706433/a.png",
            "ftp://example.com/a.png",
        ] {
            let err = load_image_bytes(&agent, url).unwrap_err();
            assert!(
                err.contains("SSRF") || err.contains("仅支持 http/https") || err.contains("不支持的图片地址类型"),
                "url={url} 应被 SSRF 校验拦截，实际错误: {err}"
            );
        }
    }

    /// 审查加固（2026-12-24 M）：声明 mime 一律魔数嗅探（声明仅作参考丢弃）——
    /// text/html 等任意声明不得原样进入上游资源存储
    #[test]
    fn t09_data_url_mime_whitelist_sniff_fallback() {
        use base64::Engine as _;
        let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        let agent = image_agent();
        // 声明 text/html → 嗅探纠正为 image/png
        let url = format!("data:text/html;base64,{b64}");
        let (_, mime) = load_image_bytes(&agent, &url).unwrap();
        assert_eq!(mime, "image/png");
        // 声明与实际魔数一致（image/png）→ 通过（mime 由嗅探产出，与声明一致）
        let url2 = format!("data:image/png;base64,{b64}");
        let (_, mime2) = load_image_bytes(&agent, &url2).unwrap();
        assert_eq!(mime2, "image/png");
    }

    /// 审查加固（2026-12-24 M）fail-closed：image/svg+xml（可携带脚本）与伪造
    /// image/png 的任意字节拒收不上传；真实光栅魔数 + 任意声明均通过
    #[test]
    fn t11_declared_mime_never_trusted_fail_closed() {
        use base64::Engine as _;
        let agent = image_agent();
        let b64 = base64::engine::general_purpose::STANDARD;
        // 真实 PNG 魔数 + image/png 声明 → 通过且 mime=image/png
        let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        let (_, mime) = load_image_bytes(
            &agent,
            &format!("data:image/png;base64,{}", b64.encode(png)),
        )
        .unwrap();
        assert_eq!(mime, "image/png");
        // image/svg+xml 声明 + SVG 文本（非光栅魔数）→ Err 拒收
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"></svg>"#;
        let err = load_image_bytes(
            &agent,
            &format!("data:image/svg+xml;base64,{}", b64.encode(svg)),
        )
        .unwrap_err();
        assert!(err.contains("不支持的图片类型"), "{err}");
        // 伪造 image/png 声明 + 任意非图片字节 → Err（声明不构成绕过）
        let junk = b"totally not an image payload";
        let err2 = load_image_bytes(
            &agent,
            &format!("data:image/png;base64,{}", b64.encode(junk)),
        )
        .unwrap_err();
        assert!(err2.contains("不支持的图片类型"), "{err2}");
    }

    /// 审查修复（2026-12-24 D）：body_may_contain_images 字节级预扫——三类图片
    /// 块 type 均含 "image" 子串命中；无图 body / 空 / 短于 needle 不命中；
    /// 误报（prompt 含 "image" 一词）true 后由 body_has_images 完整解析兜底
    #[test]
    fn t10_body_may_contain_images_prescan() {
        let with_img = serde_json::json!({"messages":[{"role":"user","content":[
            {"type":"image_url","image_url":{"url":"https://a/1.png"}}]}]});
        assert!(body_may_contain_images(serde_json::to_vec(&with_img).unwrap().as_slice()));
        let input_img = serde_json::json!({"messages":[{"content":[
            {"type":"input_image","url":"x"}]}]});
        assert!(body_may_contain_images(serde_json::to_vec(&input_img).unwrap().as_slice()));
        let no_img = serde_json::json!({"messages":[{"role":"user","content":"hi"}]});
        assert!(!body_may_contain_images(serde_json::to_vec(&no_img).unwrap().as_slice()));
        assert!(!body_may_contain_images(b""));
        assert!(!body_may_contain_images(b"imag"));
        // 误报路径：预扫 true → 完整解析 false（组合消费不改变正确性）
        let word_only = serde_json::json!({"messages":[{"content":"describe this image please"}]});
        let b4 = serde_json::to_vec(&word_only).unwrap();
        assert!(body_may_contain_images(&b4));
        assert!(!body_has_images(&b4));
    }

    /// 审查修复（2026-12-24 L）：JPEG 无长度段标记（RSTn/TEM）不计长度直接跳过
    /// ——SOF 前混入 RST0 + 填充字节，旧实现按 seg_len 误读跳过 SOF 返回 (0,0)
    #[test]
    fn t12_jpeg_lengthless_markers_skipped() {
        let mut j = vec![0xFF, 0xD8]; // SOI
        // RST0 + 填充字节（旧实现把 0x00AA 当段长度整段跳过 SOF）
        j.extend([0xFF, 0xD0, 0x00, 0xAA, 0xBB, 0xCC]);
        // TEM（无长度段标记）
        j.extend([0xFF, 0x01, 0x7F]);
        // SOF0：len=0x000B（1 分量），precision=8，h=32，w=64
        j.extend([0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x20, 0x00, 0x40, 0x01, 0x11, 0x00]);
        j.extend([0x00, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(image_dims(&j), (64, 32));
    }
}
