//! Trae 多账号签到单轮执行（原 src-python/auto_checkin.py 的 Rust 移植，逐函数对齐）：
//! - 直连 api.trae.cn（ureq 不读系统/环境代理，对齐 python NO_PROXY=* 绕代理约定）
//! - status 预检（已签跳过）→ claim（仅网络异常按 retry 次数重试，业务失败不重试）→
//!   错误分类（classify_error）→ 冷却落盘（account_cooldowns.json）
//! - 积分归属三层兜底（claim 奖励字段 → 复查余额差值 → 旧行为，纯函数单测覆盖）
//! - NDJSON 事件契约（checkin-progress 管线）：start {type,total} /
//!   account {index,user_id,name,status,code,message,credits,delta,error_type,cooldown_until} /
//!   done {type,ok,already,failed}
//! - 侧写文件与 python 完全一致：device_map.json（新条目确定性派生后落盘共享）、
//!   account_cooldowns.json、credits_history.json（90 天滚动）、checkin_summary.json（同日合并）、
//!   logs/checkin.log（摘要行追加）；另将 per-uid 最终状态按日落库 checkin_results
//!   （活动档期日历/趋势图数据源，调度器/CLI/UI 三路径统一覆盖）
//! 红线：jwt 不进日志/事件（事件仅含 user_id/name/status 等脱敏字段）。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::TimeZone;
use serde_json::{json, Value};

use crate::commands::accounts::derive_device;
use crate::commands::oauth::random_hex;
use crate::fs_utils;
use crate::jwt;
use crate::models::{CooldownEntry, DeviceEntry, RawAccount};
use crate::state::AppState;

use super::friendly_net_err;
use super::http_agent;

const SIGNIN_URL: &str = "https://api.trae.cn/trae/api/v2/ug/checkin_credits/claim";
const STATUS_URL: &str = "https://api.trae.cn/trae/api/v2/ug/checkin_credits/status";
/// JWT 剩余有效期低于该值（小时）时写入告警（对齐 python EXPIRY_WARN_HOURS）
const EXPIRY_WARN_HOURS: f64 = 24.0;
/// 网络异常重试间隔（对齐 python signin_with_retry 的 1s）
const RETRY_GAP: Duration = Duration::from_secs(1);

/// claim 响应中疑似「本次奖励」的候选字段（按优先级排列；data 层优先于顶层）。
/// 说明：status 顶层 credits 无法离线确证是「签到后余额」还是「可领奖励额度」，
/// 因此 delta 优先取 claim 响应自身的奖励字段（接口返回为准）。
const CLAIM_REWARD_KEYS: [&str; 10] = [
    "reward", "reward_credits", "claim_credits", "checkin_credits", "delta", "increase", "obtain",
    "gained", "credits", "amount",
];

/// 单轮结果（供命令层重试编排消费）：per-uid 最终状态。statuses: uid ->
/// success/already/fail（失败类型经事件 error_type 字段外传，命令层自建表登记）。
#[derive(Default)]
pub struct RoundOutcome {
    pub statuses: HashMap<String, &'static str>,
}

// ── HTTP 层（对齐 python _build_headers / _http_post）──────────────────────

/// 签到/状态接口共用请求头（按账号独立设备 id 与 session）。
/// 不发送 accept-encoding：ureq 未启用 gzip 特性，避免收到无法解压的压缩响应。
fn build_headers(jwt: &str, dev: &DeviceEntry) -> Vec<(String, String)> {
    let auth = if jwt.starts_with("Cloud-IDE-JWT ") {
        jwt.to_string()
    } else {
        format!("Cloud-IDE-JWT {}", jwt.trim())
    };
    vec![
        ("accept".into(), "*/*".into()),
        ("accept-language".into(), "zh-CN".into()),
        ("authorization".into(), auth),
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), "VSCode 1.107.1 (TRAE SOLO CN)".into()),
        ("x-market-client-id".into(), "VSCode 1.107.1".into()),
        (
            "x-market-user-id".into(),
            dev.market_user_id.clone().unwrap_or_default(),
        ),
        ("x-user-region".into(), "CN".into()),
        ("x-device-id".into(), dev.device_id.clone()),
        ("x-lgw-req-sdk-type".into(), "3".into()),
        ("package-type".into(), "stable_cn".into()),
        ("x-request-id".into(), random_hex(32)),
        ("x-lscbd-aid".into(), "787976".into()),
        ("x-lscbd-platform".into(), "windows".into()),
        ("app-version".into(), "0.1.45".into()),
        ("x-tt-trace-id".into(), format!("00-{}-01", random_hex(16))),
        (
            "vscode-sessionid".into(),
            dev.session_id.clone().unwrap_or_default(),
        ),
        ("sec-fetch-dest".into(), "empty".into()),
        ("sec-fetch-mode".into(), "no-cors".into()),
        ("sec-fetch-site".into(), "none".into()),
    ]
}

/// 统一 POST 入口 → (http_status, parsed, raw_text)。
/// status 0=网络异常（对齐 python timeout→0 / exception→-1 归一为 0，原文进 raw 供排查）。
fn http_post(
    agent: &ureq::Agent,
    jwt: &str,
    dev: &DeviceEntry,
    url: &str,
) -> (i32, Option<Value>, String) {
    let mut req = agent.post(url);
    for (k, v) in build_headers(jwt, dev) {
        req = req.set(&k, &v);
    }
    match req.send_string("{}") {
        Ok(resp) => {
            let raw = resp.into_string().unwrap_or_default();
            let parsed = serde_json::from_str(&raw).ok();
            (200, parsed, raw)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let raw = resp.into_string().unwrap_or_default();
            // 需求（2026-12-24）：非正确处理返回的响应详细信息落 app.log
            crate::fs_utils::log_upstream_response_detail(&format!("trae_checkin POST {url}"), code, &raw);
            let parsed = serde_json::from_str(&raw).ok();
            (code as i32, parsed, raw)
        }
        // 仅 DNS 解析失败在 agent 的 resolver 层自动重试（连接超时/拒连不经 resolver，
        // 由调用方外层重试兜底），此处仅做用户可见文案归一化（issue #209）
        Err(e) => (0, None, friendly_net_err(&e.to_string())),
    }
}

/// 设备标识解析（对齐 python get_device_for）：device_map.json 已有条目优先
/// （代理捕获/切换流程写入，与新 JWT 的设备指纹校验匹配），缺失时按 uid 确定性派生
///（与 python gen=2 同算法）并落盘共享给 device_proxy。
fn get_device_for(state: &AppState, uid: &str) -> DeviceEntry {
    // SQLite 化（P3）：device_map 表。
    // 整表读-改-写互斥（审查 P4/P5）：与 OAuth 登录回写等其他写方共锁，
    // 防并发整表覆盖丢他账号条目
    let _dm = crate::store::docs::DEVICE_MAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let store = crate::store::db(&state.data_dir);
    // R1 写回链 fail-closed（审查 M）：读失败折空表会让空基线参与整表覆写，
    // 清掉全部设备映射——读失败放弃插入与落盘，本次按派生设备兜底返回
    let map = match crate::store::docs::device_map_load_checked(&store) {
        Ok(m) => m,
        Err(e) => {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!("device_map 读基线失败，放弃设备映射写入（防空表整表覆写）：{e}"),
            );
            return derive_device(uid);
        }
    };
    if let Some(e) = map.get(uid) {
        if !e.device_id.is_empty() {
            return e.clone();
        }
    }
    let dev = derive_device(uid);
    let mut updated = map;
    updated.insert(uid.to_string(), dev.clone());
    let _ = crate::store::docs::device_map_save(&crate::store::db(&state.data_dir), &updated);
    dev
}

// ── status 预检 / claim（对齐 python status_check / _signin_request）────────

/// 「设备绑定数已达上限」类服务端错误特征（issue #76 转译 / issue #270 负面标记共用）：
/// 特征词必须是设备绑定上限消息的完整短语——「已达上限」「账户数量」单独出现
/// 是「使用额度已达上限」等非设备绑定类错误的子串，过宽会误判。
pub(crate) fn is_device_limit_message(message: &str) -> bool {
    let lower = message.to_lowercase();
    // 特征词 =「账户数量已达上限」且同现「绑定」（移植 main 8628629 收窄 + 兼容变体）：
    // 完整短语硬编码「的」会漏判上游「绑定账户数量已达上限」等无「的」变体，
    // 故拆为两词同现判断（docker 既有口径，勿改成 main 的硬编码短语）
    (message.contains("账户数量已达上限") && message.contains("绑定"))
        || lower.contains("device limit")
        || lower.contains("bound to this device")
}

/// 识别「设备绑定数已达上限」类服务端错误并转译为可操作引导（issue #76）：
/// 服务端按 device_id 统计账号绑定数，超限后该设备上新登录的账号能换到 token
/// 但使用类接口（签到/积分查询）全拒。命中特征词时在原文后追加解决路径，
/// 否则原样透传。未识别（上游改文案）时不影响原始错误可见性。
pub fn humanize_device_limit(message: &str) -> String {
    if !is_device_limit_message(message) {
        return message.to_string();
    }
    format!(
        "{message} —— 设备绑定数已达服务端上限：对本账号重新执行一次 OAuth 登录即可自动轮换到其他本机设备凭证，或在 Trae 客户端解绑不再使用的账号"
    )
}

/// 「设备当日已签」特征词判定（纯函数供单测）：仅作用于 claim 失败分支，
/// 成功响应不含「今日已经签到」，误伤面极小；中英文特征词均覆盖
fn is_device_signed_error(message: &str) -> bool {
    message.contains("今日已经签到")
        || message.contains("设备已签到")
        || message.contains("already checked in")
}

/// 识别「设备今日已签到」类服务端业务拒绝并转译为可操作引导（issue #110）：
/// 签到 claim 按设备（x-device-id）每日去重一次，同设备多账号时先签者消耗当日
/// 额度，后签者被拒——status 预检按账号口径仍显示「未签」，用户易误判为工具 bug。
/// 命中特征词时在原文后追加原因与解决路径，否则原样透传。
pub fn humanize_device_signed(message: &str) -> String {
    if !is_device_signed_error(message) {
        return message.to_string();
    }
    format!(
        "{message} —— 服务端按设备（而非账号）每日仅计一次签到，本机多个账号共用同一设备凭证时，先签到的账号消耗当日额度：对本账号重新执行一次 OAuth 登录可轮换到其他本机设备凭证（需本机装有多个 Trae 系客户端），或在另一台设备上签到"
    )
}

/// 「服务端拒绝认证」特征词判定（纯函数供单测，issue #128）：HTTP 200 + 业务码
/// （如 4014）拒绝的凭证级认证失败，服务端按凭证状态拒绝而非 401 吊销——重试无法
/// 恢复，需重走 OAuth。特征词取服务端完整短语（小写比对），过宽会误伤其他业务
/// 错误触发重新登录引导（对齐 #76 特征词窄口径教训）
fn is_auth_rejected_error(message: &str) -> bool {
    message.to_lowercase().contains("not able to authenticate you")
}

/// 识别「服务端拒绝认证」类错误并追加 Tip（issue #128）：命中特征词时在原文后
/// 追加错误详情说明与用户临时解决方案，否则原样透传。
/// Tip 随 message 流入事件/摘要/日志/前端，重试轮与调度器据此 error_type=AuthRejected 排除。
pub fn humanize_auth_rejected(message: &str) -> String {
    if !is_auth_rejected_error(message) {
        return message.to_string();
    }
    format!(
        "{message} —— Tip: 该账号登录凭证被 Trae 服务端拒绝认证（服务端侧认证失败，与工具版本升级无关，自动重试无法恢复）。临时方案：在账号管理对该账号重新执行一次 OAuth 登录，新凭证生效后签到即恢复"
    )
}

/// 签到/状态错误文案统一转译入口：设备绑定上限（issue #76）+ 设备当日已签（issue #110）
/// + 服务端拒绝认证（issue #128）
pub fn humanize_checkin_error(message: &str) -> String {
    humanize_auth_rejected(&humanize_device_signed(&humanize_device_limit(message)))
}

/// 「设备当日已签」冷却终点：明日 00:05（服务端按自然日去重，跨零点即解除；
/// 留 5 分钟时钟偏移余量）。解析失败回退 12h（对齐 PlanLimit 口径），下限 10 分钟
fn secs_until_next_checkin_reset() -> i64 {
    let now = chrono::Local::now();
    let next = (now.date_naive() + chrono::Duration::days(1))
        .and_hms_opt(0, 5, 0)
        .and_then(|n| chrono::Local.from_local_datetime(&n).single());
    match next {
        Some(t) => (t - now).num_seconds().max(600),
        None => 43_200,
    }
}

/// status 预检结果
struct StatusOutcome {
    ok: bool,
    checked_in: Option<bool>,
    credits: Option<i64>,
    message: String,
}

/// 预检今日是否已签。user_id 解析失败直接报错（与 python 一致，不发请求）。
fn status_check(
    state: &AppState,
    agent: &ureq::Agent,
    jwt: &str,
    user_id: Option<&str>,
) -> StatusOutcome {
    let none = |message: &str| StatusOutcome {
        ok: false,
        checked_in: None,
        credits: None,
        message: message.to_string(),
    };
    let Some(uid) = user_id else {
        return none("无法从 JWT 解析 user id");
    };
    let dev = get_device_for(state, uid);
    let (status, body, raw) = http_post(agent, jwt, &dev, STATUS_URL);
    if status == 0 {
        let msg = if raw.is_empty() { "网络异常".to_string() } else { raw };
        return none(&msg);
    }
    let Some(data) = body.filter(|b| b.is_object()) else {
        let head: String = raw.chars().take(200).collect();
        return StatusOutcome {
            ok: false,
            checked_in: None,
            credits: None,
            message: format!("非 JSON 响应: {head}"),
        };
    };
    let code = data.get("code").and_then(Value::as_i64);
    // 宽容解析（对齐 main 分支 12d051e 修复，F-49 dig 同口径）：checked_in / credits
    // 可能被 data 信封包裹，此前只读顶层，字段被包裹时恒为 None → 已签账号被判
    // 「未签」重复 claim、余额拿不到 → delta 联动失败，前端显示「积分+0」。
    // code 保持顶层口径（不深挖以免误伤嵌套业务对象里的通用错误码）。
    let checked_in = match find_payload_field(&data, "checked_in") {
        Some(v) if v.is_boolean() => v.as_bool(),
        Some(v) => v.as_f64().map(|f| f != 0.0),
        None => None,
    };
    let credits = find_payload_field(&data, "credits").and_then(as_int_tolerant);
    let msg = data.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    if code != Some(0) {
        // issue #270：命中设备绑定上限时把本次请求设备记入负面标记，OAuth 轮转跳过
        crate::commands::oauth::note_device_limit_hit(state, &dev.device_id, &msg);
        return StatusOutcome {
            ok: false,
            checked_in,
            credits,
            message: if msg.is_empty() { format!("HTTP {status}") } else { humanize_checkin_error(&msg) },
        };
    }
    StatusOutcome { ok: true, checked_in, credits, message: msg }
}

/// 底层签到请求 + 响应解析 → (ok, msg, code, http_status, data)。
/// data 为解析出的 JSON（网络异常/非 JSON 时 None），供奖励字段提取；
/// code=None 同时是传输层异常标记（signin_with_retry 据此重试；
/// 非 JSON 响应不把 HTTP 状态码塞进业务 code，防 classify_error 误判）。
#[allow(clippy::type_complexity)]
fn signin_request(
    state: &AppState,
    agent: &ureq::Agent,
    jwt: &str,
    user_id: Option<&str>,
) -> (bool, String, Option<i64>, i32, Option<Value>) {
    let Some(uid) = user_id else {
        return (false, "无法从 JWT 解析 user id".into(), None, 0, None);
    };
    let dev = get_device_for(state, uid);
    let (status, body, raw) = http_post(agent, jwt, &dev, SIGNIN_URL);
    if status == 0 {
        let msg = if raw.is_empty() { "网络异常".to_string() } else { raw };
        return (false, msg, None, 0, None);
    }
    match body.filter(|b| b.is_object()) {
        Some(data) => {
            let code = data.get("code").and_then(Value::as_i64);
            let raw_msg = data.get("message").and_then(Value::as_str).unwrap_or("");
            // issue #270：命中设备绑定上限时把本次请求设备记入负面标记，OAuth 轮转跳过
            crate::commands::oauth::note_device_limit_hit(state, &dev.device_id, raw_msg);
            let msg = if raw_msg.is_empty() {
                format!("HTTP {status}")
            } else {
                humanize_checkin_error(raw_msg)
            };
            (code == Some(0), msg, code, status, Some(data))
        }
        None => {
            let head: String = raw.chars().take(200).collect();
            (false, format!("HTTP {status}: 非 JSON 响应: {head}"), None, status, None)
        }
    }
}

/// 签到（含网络异常重试）：仅 code=None（传输层异常）按 retry 次数重试，业务失败不重试。
#[allow(clippy::type_complexity)]
fn signin_with_retry(
    state: &AppState,
    agent: &ureq::Agent,
    jwt: &str,
    user_id: Option<&str>,
    retry: u32,
) -> (bool, String, Option<i64>, i32, Option<Value>) {
    let mut last = (false, "无重试".to_string(), None, 0, None);
    for attempt in 0..=retry {
        last = signin_request(state, agent, jwt, user_id);
        if last.0 || last.2.is_some() {
            return last;
        }
        if attempt < retry {
            std::thread::sleep(RETRY_GAP);
        }
    }
    last
}

// ── 错误分类 / 冷却（对齐 python classify_error / save_cooldown）───────────

/// 根据 HTTP 状态码和业务码分类签到错误，返回 (error_type, cooldown_seconds)。
/// cooldown_seconds: -1=永久, 0=不冷却(仅记录错误计数), >0=冷却秒数
fn classify_error(http_status: i32, code: Option<i64>) -> (&'static str, i64) {
    if http_status == 200 && code == Some(1005) {
        return ("PlanLimit", 43_200);
    }
    if http_status == 429 {
        return ("SoftRate", 60);
    }
    if http_status == 401 {
        return ("SessionDead", -1);
    }
    if http_status == 404 {
        return ("NotFound", 60);
    }
    if (500..600).contains(&http_status) {
        return ("Server", 600);
    }
    if (400..500).contains(&http_status) {
        return ("Client", 600);
    }
    if code.is_some_and(|c| c != 0) {
        return ("BusinessError", 300);
    }
    ("Unknown", 0)
}

/// 写入/更新账号冷却状态到 account_cooldowns.json（语义对齐 python save_cooldown）。
/// Server/Client 类错误前 2 次仅计数不冷却（until=0），第 3 次起进入冷却。
fn save_cooldown(state: &AppState, uid: &str, error_type: &str, cooldown_seconds: i64, reason: &str) {
    // SQLite 化（P3）：account_cooldowns 表。
    // 整表读-改-写互斥（审查 P4）：与冷却清理命令等其他写方共锁，
    // 防并发整表覆盖丢冷却条目（丢条目 = 已冷却账号被重新探测连打上游）
    let _cd = crate::store::docs::ACCOUNT_COOLDOWNS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let store = crate::store::db(&state.data_dir);
    // R1 写回链 fail-closed（审查 M）：读失败折空表会让空基线整表覆写清掉全部
    // 冷却条目（已冷却账号被重新探测连打上游）——读失败放弃本次冷却写入
    let mut data = match crate::store::docs::account_cooldowns_load_checked(&store) {
        Ok(d) => d,
        Err(e) => {
            fs_utils::app_log(
                &state.data_dir,
                &format!("account_cooldowns 读基线失败，放弃本次冷却写入（防空表整表覆写）：{e}"),
            );
            return;
        }
    };
    if cooldown_seconds == 0 {
        data.cooldowns.remove(uid);
        data.updated_at = Some(fs_utils::now_iso());
        let _ = crate::store::docs::account_cooldowns_save(&store, &data);
        return;
    }
    // 取时统一（移植 main a64f0157..origin/main 批审查修复）：now 在分支前取一次
    // ——原 Server/Client 分支与 until 行各自取时，两次之间跨过次日 04:00 翻牌点时
    // until 会多锁几毫秒，与「取早」修复语义相悖（深夜白锁到 10:39）
    let now = chrono::Utc::now().timestamp();
    let entry = if cooldown_seconds == -1 {
        CooldownEntry { error_type: error_type.into(), until: 9_999_999_999, reason: reason.into(), error_count: 0 }
    } else if error_type == "Server" || error_type == "Client" {
        let count = data.cooldowns.get(uid).map(|e| e.error_count).unwrap_or(0) + 1;
        if count < 3 {
            CooldownEntry { error_type: error_type.into(), until: 0, reason: reason.into(), error_count: count }
        } else {
            CooldownEntry {
                error_type: error_type.into(),
                until: now + cooldown_seconds,
                reason: reason.into(),
                error_count: 0,
            }
        }
    } else {
        // PlanLimit 对齐池侧口径（移植 main a64f0157 审查问题8）：min(12h, 次日
        // 北京 04:00) 取早——深夜（如 22:39）命中 12h 会锁到次日 10:39，翻牌点
        //（额度次日 04:00 重置，pool.rs next_0400 同源固定 UTC+8）后仍被挡在冷却
        // 外白等；白天命中 12h 更早维持原时长。DeviceSigned 已单独拨明日 00:05
        // 不受影响。取时复用分支前统一 now（审查 L-5）：深夜边界下 until 不越过
        // 04:00 数毫秒
        let secs = if error_type == "PlanLimit" {
            cooldown_seconds.min(crate::api_server::pool::next_0400(now) - now)
        } else {
            cooldown_seconds
        };
        CooldownEntry {
            error_type: error_type.into(),
            until: now + secs,
            reason: reason.into(),
            error_count: 0,
        }
    };
    data.cooldowns.insert(uid.to_string(), entry);
    data.updated_at = Some(fs_utils::now_iso());
    let _ = crate::store::docs::account_cooldowns_save(&store, &data);
}

/// 清除账号冷却状态（签到成功后调用）
fn clear_cooldown(state: &AppState, uid: &str) {
    save_cooldown(state, uid, "", 0, "");
}

// ── 积分归属三层兜底（纯函数，便于单测）────────────────────────────────────

/// 宽容数值归一（对齐 python `_as_int`）：int / 整值 float / 纯数字串 → i64；
/// bool / 小数 / 非数字串 / null → None。负整数保留（由调用方按语义排除）。
fn as_int_tolerant(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                let f = n.as_f64()?;
                (f.fract() == 0.0).then_some(f as i64)
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                t.parse::<i64>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

// ── 响应宽容解析（信封字段下钻，对齐 python 12d051e / Rust F-49 dig 口径）──
// 官方响应的业务字段可能被 data/result/resp/response/info 等信封键包裹。
// 此前 status_check 只读顶层 checked_in/credits、parse_claim_reward 只下钻一层
// data，字段被包裹时恒取不到 → 已签账号被判「未签」、余额拿不到、delta 解析
// 失败，前端联动显示「积分+0」。

/// 信封包裹键（外层 → 内层依次下钻）
const PAYLOAD_WRAPPER_KEYS: [&str; 5] = ["data", "result", "resp", "response", "info"];
/// 下钻限深（防异常嵌套），对齐 F-49 dig 上限
const UNWRAP_MAX_DEPTH: usize = 8;

fn unwrap_walk<'a>(obj: &'a Value, depth: usize, scopes: &mut Vec<&'a Value>) {
    let Some(map) = obj.as_object() else { return };
    if depth > UNWRAP_MAX_DEPTH {
        return;
    }
    scopes.push(obj);
    for k in PAYLOAD_WRAPPER_KEYS {
        if let Some(child) = map.get(k).filter(|v| v.is_object()) {
            unwrap_walk(child, depth + 1, scopes);
        }
    }
}

/// 沿信封包裹键递归下钻，返回 [最外层, …, 最内层业务对象]（限深，纯函数；
/// serde_json Value 无环，无需去重）。
fn unwrap_scopes(data: &Value) -> Vec<&Value> {
    let mut scopes = Vec::new();
    unwrap_walk(data, 0, &mut scopes);
    scopes
}

/// 在各层 scope 查找 key（外层优先，保持顶层字段口径），命中即返回原始值。
fn find_payload_field<'a>(data: &'a Value, key: &str) -> Option<&'a Value> {
    unwrap_scopes(data).into_iter().find_map(|s| s.get(key))
}

/// 从 claim 响应 JSON 中提取本次签到奖励值（纯函数）。
/// 候选字段按「内层业务对象优先于顶层」在各信封层查找，仅接受正整数型数值
///（int / 整值 float / 数字串），排除 bool 与非正值；0 值占位字段（如奖励未发放
/// 时的 credits:0）跳过并继续向后查找，避免挡住真实奖励字段；无可用字段返回 None。
fn parse_claim_reward(data: Option<&Value>) -> Option<i64> {
    let d = data?;
    let mut scopes = unwrap_scopes(d);
    scopes.reverse(); // 内层业务对象优先于顶层兜底（与原「data 层优先」口径一致）
    for scope in scopes {
        for key in CLAIM_REWARD_KEYS {
            if let Some(n) = scope.get(key).and_then(as_int_tolerant) {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// 签到成功后解析 (final_credits, final_delta, source)（纯函数，recheck 可注入）。
/// 层1 claim 响应奖励字段优先：命中即作 delta，credits 沿用签到前余额；
/// 层2 claim 无奖励字段 → 复查 status 取当前余额，delta = 复查 - 签到前
///（credits_before 缺失不做复查；delta 为负或复查失败落入层3）；
/// 层3 保底旧行为：delta = credits_before、final_credits = credits_before。
/// source ∈ claim_reward / balance_diff / legacy，仅用于日志说明来源。
fn resolve_claim_credits(
    claim_data: Option<&Value>,
    credits_before: Option<i64>,
    mut recheck: Option<&mut dyn FnMut() -> (bool, Option<i64>)>,
) -> (Option<i64>, i64, &'static str) {
    // 层1：claim 响应奖励字段
    if let Some(reward) = parse_claim_reward(claim_data) {
        return (credits_before, reward, "claim_reward");
    }
    // 层2：签到后复查 status，用两次余额差求 delta（失败可容忍，不影响签到成功判定）
    if let (Some(before), Some(re)) = (credits_before, recheck.as_deref_mut()) {
        let (ok_r, credits_after) = re();
        if ok_r && credits_after.is_some_and(|c| c - before >= 0) {
            let after = credits_after.unwrap();
            return (Some(after), after - before, "balance_diff");
        }
    }
    // 层3：保底维持旧行为
    match credits_before {
        Some(c) => (Some(c), c, "legacy"),
        None => (None, 0, "legacy"),
    }
}

/// 把账号最新积分与本次新增写入 credits_history.json（按日期追加，90 天滚动裁剪）。
/// 前端积分看板/趋势图消费此文件。
fn save_credits_history(state: &AppState, user_id: &str, credits: i64, delta: i64) {
    // SQLite 化（P3）：credits_history 表（INSERT 追加 + 90 天滚动 DELETE）
    let store = crate::store::db(&state.data_dir);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let rec = crate::models::CreditRecord {
        date: today.clone(),
        user_id: user_id.to_string(),
        credits,
        delta,
    };
    if crate::store::docs::credits_history_append(&store, &[rec]).is_err() {
        return;
    }
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let _ = store.with_conn(|c| {
        c.execute("DELETE FROM credits_history WHERE date < ?1", [cutoff.as_str()]).map(|_| ())
    });
}

/// 保存签到结果摘要（同日合并，对齐 python save_summary_merged）：本轮未覆盖的账号
///（被桌面端跳过的已签账号）沿用当日旧记录，避免第二轮整份覆盖丢失「今日已签」状态。
/// 去重键 user_id 优先（同名账号不互吞）；旧记录无 user_id 时回退按 name 匹配。
fn save_summary_merged(state: &AppState, results: Vec<Value>, warnings: &[String]) {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut merged = results;
    let old: Value = crate::store::db(&state.data_dir).kv_get("checkin_summary");
    let old_time = old.get("time").and_then(Value::as_str).unwrap_or("");
    if let Some(old_results) = old.get("results").and_then(Value::as_array) {
        if old_time.starts_with(&today) {
            // 收集为owned串：new_uids/new_names 不能借用 merged（下方 push 需可变借用）
            let new_uids: HashSet<String> = merged
                .iter()
                .filter_map(|r| r.get("user_id").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            let new_names: HashSet<String> = merged
                .iter()
                .filter_map(|r| r.get("name").and_then(Value::as_str))
                .map(|s| s.to_string())
                .collect();
            for r in old_results {
                let uid = r.get("user_id").and_then(Value::as_str).unwrap_or("");
                let name = r.get("name").and_then(Value::as_str).unwrap_or("");
                let superseded = if !uid.is_empty() {
                    new_uids.contains(uid)
                } else {
                    new_names.contains(name)
                };
                if !superseded {
                    merged.push(r.clone());
                }
            }
        }
    }
    let total_ok = merged.iter().filter(|r| r.get("ok") == Some(&json!(true))).count();
    let already = merged
        .iter()
        .filter(|r| r.get("action") == Some(&json!("skip_already")))
        .count();
    let failed = merged.iter().filter(|r| r.get("ok") != Some(&json!(true))).count();
    let summary = json!({
        "time": chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        "results": merged,
        "total_ok": total_ok,
        "already": already,
        "failed": failed,
        "warnings": warnings,
    });
    // SQLite 化（P3）：checkin_summary → kv `checkin_summary`
    let _ = crate::store::db(&state.data_dir).kv_set("checkin_summary", &summary);
}

// ── 单轮主流程（对齐 python main 循环体）───────────────────────────────────

/// 执行一轮签到：逐账号串行处理，事件经 emit 回调逐条输出（NDJSON 管线复用），
/// 返回 done 事件（ok/already/failed 计数）。单账号失败不中断整轮。
/// 侧写全部落盘：冷却/积分历史/摘要/checkin.log 摘要行。
pub fn run_round(
    state: &AppState,
    accounts: &[RawAccount],
    retry: u32,
    emit: &mut dyn FnMut(&Value),
) -> Value {
    let agent = http_agent(30);
    let mut outcome = RoundOutcome::default();
    // uid → 账号名（结果落库 entries 用；statuses 只存状态，名字在循环内各分支维护）
    let mut round_names: HashMap<String, String> = HashMap::new();
    let mut results: Vec<Value> = Vec::with_capacity(accounts.len());
    let mut warnings: Vec<String> = Vec::new();
    let mut total_ok = 0usize;
    let mut already = 0usize;
    let mut failed = 0usize;

    emit(&json!({"type": "start", "total": accounts.len()}));

    // 多账号签到间隔（环境配置页可改，默认 3s，0=关闭）：账号间串行等待，
    // 防上游频控；循环开头 i>0 判定——相邻两账号处理开始之间至少隔 gap 秒，
    // 未配置 jwt 的 continue 快速失败分支同样计入间隔，节奏统一
    let gap_secs = crate::models::effective_checkin_gap(state.settings().trae_checkin_gap_secs);
    for (i, acc) in accounts.iter().enumerate() {
        if i > 0 && gap_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(gap_secs));
        }
        let idx = i + 1; // 1-based（前端 next[index-1] 定位行）
        let name = if acc.name.is_empty() { format!("账号{idx}") } else { acc.name.clone() };

        // 未配置 jwt：直接失败（对齐 python 分支）
        let jwt = acc.jwt.trim().to_string();
        if jwt.is_empty() {
            failed += 1;
            let uid = acc.user_id.clone().unwrap_or_default();
            results.push(json!({
                "name": name, "user_id": uid, "ok": false, "message": "未配置 jwt",
            }));
            emit(&json!({
                "type": "account", "index": idx, "user_id": uid, "name": name,
                "status": "fail", "message": "未配置 jwt",
                "error_type": "NoJwt", "cooldown_until": 9_999_999_999i64,
            }));
            round_names.insert(uid.clone(), name.clone());
            outcome.statuses.insert(uid.clone(), "fail");
            // 终态失败落永久冷却（第三轮审查 M）：结果表 entries 无 message，随机
            // 模式无法按内容判终态——不落冷却时 cooldown_verdict 恒 pending，当日
            // 永不 mark_run 且每 30min 空转轮刷一行摘要日志。落 until=永久哨兵后
            // filter_due 判 settled 正常关日（固定模式 failed_permanent 语义不变；
            // 补配 jwt 后成功路径既有 clear_cooldown 复位）。空 uid 不落
            // （filter_due 只查非空 uid，空键条目只污染冷却视图）
            if !uid.is_empty() {
                save_cooldown(state, &uid, "NoJwt", -1, "未配置 jwt");
            }
            continue;
        }

        let info = jwt::parse(&jwt);
        let uid_str = info.user_id.clone().unwrap_or_default();
        // 审查修复（第六轮 M1）：JWT 存在但损坏（无法解析出 user id）归 BadJwt
        // 永久类型——原实现 uid=None 时 status_check 直接失败走 classify_error
        // (0,None)→Unknown 可重试，调度器全天约 8 轮无效重试且每轮触发失败推送；
        // 对齐「未配置 jwt」口径（cooldown=-1 永久 + 调度器 failed_permanent 排除）
        if info.user_id.is_none() {
            failed += 1;
            // 交叉审查修复：摘要键用账号配置的 user_id（与「未配置 jwt」路径同口径）
            // ——JWT 损坏时派生 uid 为空串，多损坏账号会碰撞空键
            let uid = acc.user_id.clone().unwrap_or_default();
            results.push(json!({
                "name": name, "user_id": uid, "ok": false, "code": 0,
                "message": "jwt 无法解析（损坏或不完整），请重新抓取",
                "action": "claim",
            }));
            emit(&json!({
                "type": "account", "index": idx, "user_id": uid, "name": name,
                "status": "fail", "message": "jwt 无法解析（损坏或不完整），请重新抓取",
                "error_type": "BadJwt", "cooldown_until": 9_999_999_999i64,
            }));
            outcome.statuses.insert(uid.clone(), "fail");
            round_names.insert(uid.clone(), name.clone());
            // 终态失败落永久冷却（第三轮审查 M）：同「未配置 jwt」分支——emit 已带
            // cooldown_until=永久哨兵但冷却表未写，随机模式当日永不关日。摘要键用
            // 配置 user_id（与结果表同口径）；重抓 jwt 后成功路径 clear_cooldown 复位
            if !uid.is_empty() {
                save_cooldown(
                    state,
                    &uid,
                    "BadJwt",
                    -1,
                    "jwt 无法解析（损坏或不完整），请重新抓取",
                );
            }
            continue;
        }

        // JWT 过期告警（摘要 warnings；影响续期提醒，不阻塞签到）
        if let (Some(h), Some(exp)) = (info.exp_hours, info.exp_timestamp) {
            let exp_txt = chrono::Local
                .timestamp_opt(exp, 0)
                .single()
                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| exp.to_string());
            if h < 0.0 {
                warnings.push(format!("{name}: JWT 已过期({exp_txt})，请重新抓取"));
            } else if h < EXPIRY_WARN_HOURS {
                warnings.push(format!("{name}: JWT 将于 {h:.1}h 后过期({exp_txt})，请重新抓取"));
            }
        }

        // status 预检：已签跳过 claim（credits 供展示与积分历史落盘）
        let pre = status_check(state, &agent, &jwt, info.user_id.as_deref());
        if pre.ok && pre.checked_in == Some(true) {
            already += 1;
            results.push(json!({
                "name": name, "user_id": info.user_id, "ok": true, "code": 0,
                "action": "skip_already", "credits": pre.credits,
                "message": if pre.message.is_empty() { "已签到" } else { pre.message.as_str() },
            }));
            emit(&json!({
                "type": "account", "index": idx, "user_id": info.user_id, "name": name,
                "status": "already", "credits": pre.credits,
            }));
            if let Some(c) = pre.credits {
                save_credits_history(state, &uid_str, c, 0);
            }
            // 双清（审查修复）：NoJwt/BadJwt 冷却按「配置 user_id」落键，配置 uid ≠
            // JWT 派生 uid 时只清派生键会残留永久冷却哑弹——幂等双清消除
            if let Some(cfg_uid) = acc
                .user_id
                .as_deref()
                .filter(|u| !u.is_empty() && *u != uid_str.as_str())
            {
                clear_cooldown(state, cfg_uid);
            }
            outcome.statuses.insert(uid_str.clone(), "already");
            round_names.insert(uid_str, name.clone());
            continue;
        }

        // claim（网络异常按 retry 重试）
        let (ok, msg, code, http_status, claim_data) =
            signin_with_retry(state, &agent, &jwt, info.user_id.as_deref(), retry);
        let mut final_credits: Option<i64> = None;
        let mut final_delta: i64 = 0;
        let mut emit_error_type: Option<&'static str> = None;
        let mut emit_cooldown_until: Option<i64> = None;

        if ok {
            // 签到成功 → 清除冷却 + 积分三层兜底（复查 status 失败可容忍）
            clear_cooldown(state, &uid_str);
            // 双键清除（第四轮审查 L）：NoJwt/BadJwt 终态冷却按「配置 user_id」落键，
            // 配置 uid ≠ JWT 派生 uid 的异常形态下只清派生键会残留永久冷却哑弹
            //（随机模式该账号恒 settled 静默不签）——幂等双清从根上消除
            if let Some(cfg_uid) = acc
                .user_id
                .as_deref()
                .filter(|s| !s.is_empty() && *s != uid_str.as_str())
            {
                clear_cooldown(state, cfg_uid);
            }
            let mut recheck = || {
                let r = status_check(state, &agent, &jwt, info.user_id.as_deref());
                (r.ok, r.credits)
            };
            let (credits, delta, _src) =
                resolve_claim_credits(claim_data.as_ref(), pre.credits, Some(&mut recheck));
            final_credits = credits;
            final_delta = delta;
            if let Some(c) = final_credits {
                save_credits_history(state, &uid_str, c, final_delta);
            }
            total_ok += 1;
        } else {
            // 签到失败 → 分类错误并写入冷却（Unknown 不落盘不外发）
            let (mut error_type, mut cooldown_secs) = classify_error(http_status, code);
            // 「JWT 存在但损坏/无法解析 user id」（第五轮审查修复）：与「未配置 jwt」
            // 同属终态——重试与冷却均无法自愈，此前 classify_error(0,None) 归 Unknown
            // 导致调度器全天 30→120min 退避重试 + 每轮失败推送噪声；单列永久类型
            // 供重试轮排除（scheduler failed_permanent 口径对齐 SessionDead）
            if info.user_id.is_none() {
                error_type = "BadJwt";
                cooldown_secs = -1;
            }
            // 「服务端拒绝认证」（issue #128）：HTTP 200 + 业务码拒绝的凭证级失效，
            // 重试与短冷却均无法自愈——单列永久类型供重试轮排除（对齐 SessionDead 口径）
            if is_auth_rejected_error(&msg) {
                error_type = "AuthRejected";
                cooldown_secs = -1;
            }
            // 「设备当日已签」（issue #110）：当日去重不因重试解除，单列类型供重试轮
            // 排除（对齐 SessionDead 口径）；冷却拨到明日 00:05，避免固定时长跨日误挡次日签到
            if is_device_signed_error(&msg) {
                error_type = "DeviceSigned";
                cooldown_secs = secs_until_next_checkin_reset();
            }
            if error_type != "Unknown" {
                save_cooldown(state, &uid_str, error_type, cooldown_secs, &msg);
                emit_error_type = Some(error_type);
                let cd = crate::store::docs::account_cooldowns_load(&crate::store::db(&state.data_dir));
                emit_cooldown_until = cd.cooldowns.get(&uid_str).map(|e| e.until).or(Some(0));
            }
            failed += 1;
        }
        outcome.statuses.insert(uid_str.clone(), if ok { "success" } else { "fail" });
        round_names.insert(uid_str, name.clone());

        results.push({
            let mut r = json!({
                "name": name, "user_id": info.user_id, "ok": ok, "code": code,
                "message": msg, "action": if ok { "claim_ok" } else { "claim" },
            });
            if let Some(c) = final_credits {
                r["credits"] = json!(c);
                r["credits_delta"] = json!(final_delta);
            }
            r
        });
        emit(&json!({
            "type": "account", "index": idx, "user_id": info.user_id, "name": name,
            "status": if ok { "success" } else { "fail" },
            "code": code, "message": msg,
            "credits": final_credits,
            "delta": if final_delta != 0 { Some(final_delta) } else { None },
            "error_type": emit_error_type,
            "cooldown_until": emit_cooldown_until,
        }));
    }

    // 摘要行写入 logs/checkin.log（python 同款；告警一并落 app 日志）
    let now_txt = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut log_line = format!(
        "[{now_txt}] 成功{total_ok}/已签到{already}/失败{failed}/总计{}",
        accounts.len()
    );
    if !warnings.is_empty() {
        log_line.push_str(&format!(" | 告警: {}", warnings.join("; ")));
        fs_utils::app_log(&state.data_dir, &format!("签到告警: {}", warnings.join("; ")));
    }
    log_line.push('\n');
    let log_path = state.data_dir.join("logs").join("checkin.log");
    if let Some(p) = log_path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        use std::io::Write as _;
        let _ = f.write_all(log_line.as_bytes());
    }

    // 签到结果按日落库（checkin_results 表，活动档期日历/趋势图数据源）：
    // 调度器（scheduler "trae-checkin"）与 CLI（--task-run checkin）直调本函数，
    // 此前不落库导致「活动档期日历」无打卡标记；UI 路径（run_checkin_worker）
    // 在重试轮合并后另行落库，同 uid 同日以最后一次为准，双写幂等无冲突
    let entries: Vec<(String, String, String)> = outcome
        .statuses
        .iter()
        .filter(|(uid, _)| !uid.is_empty())
        .map(|(uid, st)| {
            (
                uid.clone(),
                round_names.get(uid).cloned().unwrap_or_else(|| uid.clone()),
                st.to_string(),
            )
        })
        .collect();
    if !entries.is_empty() {
        crate::checkin_results::record_today(&state.data_dir, entries);
    }

    save_summary_merged(state, results, &warnings);
    let done = json!({"type": "done", "ok": total_ok, "already": already, "failed": failed});
    emit(&done);
    done
}

// ── 单元测试（纯函数层）────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_error_按状态码与业务码分类() {
        assert_eq!(classify_error(200, Some(1005)), ("PlanLimit", 43_200));
        assert_eq!(classify_error(429, None), ("SoftRate", 60));
        assert_eq!(classify_error(401, None), ("SessionDead", -1));
        assert_eq!(classify_error(404, None), ("NotFound", 60));
        assert_eq!(classify_error(502, None), ("Server", 600));
        assert_eq!(classify_error(403, None), ("Client", 600));
        assert_eq!(classify_error(200, Some(7)), ("BusinessError", 300));
        // 传输层异常（status=0, code=None）→ Unknown 不冷却
        assert_eq!(classify_error(0, None), ("Unknown", 0));
    }

    #[test]
    fn parse_claim_reward_候选字段按优先级() {
        assert_eq!(parse_claim_reward(Some(&json!({"reward": 10}))), Some(10));
        // data 层优先于顶层
        assert_eq!(
            parse_claim_reward(Some(&json!({"data": {"delta": 5}, "credits": 99}))),
            Some(5)
        );
        assert_eq!(parse_claim_reward(Some(&json!({"delta": "8"}))), Some(8));
        // 整值 float 接受、小数/负值/bool 拒绝
        assert_eq!(parse_claim_reward(Some(&json!({"delta": 3.0}))), Some(3));
        assert_eq!(parse_claim_reward(Some(&json!({"delta": 3.5}))), None);
        assert_eq!(parse_claim_reward(Some(&json!({"delta": -1}))), None);
        assert_eq!(parse_claim_reward(Some(&json!({"reward": true}))), None);
        assert_eq!(parse_claim_reward(Some(&json!({"other": 1}))), None);
        assert_eq!(parse_claim_reward(None), None);
    }

    #[test]
    fn resolve_claim_credits_三层兜底顺序() {
        // 层1：claim 奖励字段命中 → credits 沿用签到前余额
        let (c, d, s) = resolve_claim_credits(Some(&json!({"reward": 5})), Some(100), None::<&mut dyn FnMut() -> (bool, Option<i64>)>);
        assert_eq!((c, d, s), (Some(100), 5, "claim_reward"));
        // 层2：无奖励字段 → 复查余额差值（正差采信）
        let mut re = || (true, Some(105i64));
        let (c, d, s) = resolve_claim_credits(Some(&json!({})), Some(100), Some(&mut re));
        assert_eq!((c, d, s), (Some(105), 5, "balance_diff"));
        // 层2 负差 → 落层3
        let mut re = || (true, Some(90i64));
        let (c, d, s) = resolve_claim_credits(Some(&json!({})), Some(100), Some(&mut re));
        assert_eq!((c, d, s), (Some(100), 100, "legacy"));
        // 层3：签到前余额缺失 → (None, 0)
        let (c, d, s) = resolve_claim_credits(Some(&json!({})), None, None::<&mut dyn FnMut() -> (bool, Option<i64>)>);
        assert_eq!((c, d, s), (None, 0, "legacy"));
    }

    /// issue #76：设备绑定上限错误转译——命中特征词追加解决路径，其余原样透传
    #[test]
    fn humanize_device_limit_命中特征词追加引导() {
        let server_msg = "该设备绑定的账户数量已达上限。";
        let out = humanize_device_limit(server_msg);
        assert!(out.starts_with(server_msg));
        assert!(out.contains("重新执行一次 OAuth 登录"));
        assert!(out.contains("解绑"));
        // 英文形态（上游改版兜底）
        let out2 = humanize_device_limit("Account limit reached for this device (device limit)");
        assert!(out2.contains("设备绑定数已达服务端上限"));
        // 无「的」变体（上游文案差异）同样命中
        let out3 = humanize_device_limit("该设备绑定账户数量已达上限");
        assert!(out3.starts_with("该设备绑定账户数量已达上限"));
        assert!(out3.contains("重新执行一次 OAuth 登录"));
        // 「账户数量已达上限」但无「绑定」前置词 → 不命中
        assert_eq!(
            humanize_device_limit("可添加的账户数量已达上限"),
            "可添加的账户数量已达上限"
        );
        // 反例（移植 main 8628629）：非设备绑定类「已达上限」不命中——特征词过宽会误引导重新 OAuth 登录
        assert_eq!(
            humanize_device_limit("当前套餐使用额度已达上限"),
            "当前套餐使用额度已达上限"
        );
        assert_eq!(
            humanize_device_limit("该账户数量超出套餐范围"),
            "该账户数量超出套餐范围"
        );
        // 未命中 → 原样透传（不影响常规错误可见性）
        assert_eq!(humanize_device_limit("HTTP 502"), "HTTP 502");
        assert_eq!(humanize_device_limit(""), "");
    }

    /// issue #110：「设备当日已签」错误转译——命中特征词追加引导，其余原样透传
    #[test]
    fn humanize_device_signed_命中特征词追加引导() {
        let server_msg = "当前设备今日已经签到，请明日再来哦~";
        let out = humanize_device_signed(server_msg);
        assert!(out.starts_with(server_msg));
        assert!(out.contains("每日仅计一次签到"));
        assert!(out.contains("OAuth 登录"));
        // 简化/英文形态兜底
        assert_ne!(humanize_device_signed("设备已签到"), "设备已签到");
        assert_ne!(
            humanize_device_signed("Device already checked in"),
            "Device already checked in"
        );
        // 未命中 → 原样透传（不影响常规错误可见性；「已签到」单独出现不命中）
        assert_eq!(humanize_device_signed("已签到"), "已签到");
        assert_eq!(humanize_device_signed("签到成功，获得5积分"), "签到成功，获得5积分");
        assert_eq!(humanize_device_signed(""), "");
    }

    #[test]
    fn humanize_checkin_error_两级特征词串联() {
        // 设备绑定上限（#76）与设备已签（#110）各自命中各自引导，互不干扰
        let limit = humanize_checkin_error("该设备绑定的账户数量已达上限。");
        assert!(limit.contains("设备绑定数已达服务端上限"));
        let signed = humanize_checkin_error("当前设备今日已经签到，请明日再来哦~");
        assert!(signed.contains("每日仅计一次签到"));
        // 两者都不命中 → 原样透传
        assert_eq!(humanize_checkin_error("HTTP 502"), "HTTP 502");
    }

    /// issue #128：服务端拒绝认证错误转译——命中特征词追加 Tip（原因+临时方案），
    /// 其余原样透传
    #[test]
    fn humanize_auth_rejected_命中特征词追加引导() {
        let server_msg = "We're sorry, but we are not able to authenticate you. If you continue to experience issues, please contact our support team for assistance.";
        let out = humanize_auth_rejected(server_msg);
        // 原文前置保留（服务端原文可见性优先），Tip 后置
        assert!(out.starts_with(server_msg));
        assert!(out.contains("Tip:"));
        assert!(out.contains("OAuth 登录"));
        // 大小写不敏感（上游改大小写兜底）
        assert_ne!(
            humanize_auth_rejected("We are NOT ABLE TO AUTHENTICATE YOU now"),
            "We are NOT ABLE TO AUTHENTICATE YOU now"
        );
        // 未命中 → 原样透传（authenticate 单独出现不命中，窄口径防误引导）
        assert_eq!(
            humanize_auth_rejected("failed to authenticate, please retry"),
            "failed to authenticate, please retry"
        );
        assert_eq!(humanize_auth_rejected(""), "");
    }

    #[test]
    fn humanize_checkin_error_认证拒绝命中并保留原有两级() {
        // #128 命中 Tip
        let auth = humanize_checkin_error("We're sorry, but we are not able to authenticate you.");
        assert!(auth.contains("Tip:"));
        assert!(auth.contains("OAuth 登录"));
        // 原有 #76/#110 两级不回归
        let limit = humanize_checkin_error("该设备绑定的账户数量已达上限。");
        assert!(limit.contains("设备绑定数已达服务端上限"));
        let signed = humanize_checkin_error("当前设备今日已经签到，请明日再来哦~");
        assert!(signed.contains("每日仅计一次签到"));
        assert_eq!(humanize_checkin_error("HTTP 502"), "HTTP 502");
    }

    /// issue #128：is_auth_rejected_error 判定边界——命中短语完整出现（大小写不敏感），
    /// 其余透传
    #[test]
    fn is_auth_rejected_error_特征词窄口径() {
        assert!(is_auth_rejected_error(
            "We're sorry, but we are not able to authenticate you."
        ));
        assert!(!is_auth_rejected_error("authenticate failed"));
        assert!(!is_auth_rejected_error("not able to authenticate")); // 短语不完整
        assert!(!is_auth_rejected_error(""));
    }

    #[test]
    fn secs_until_next_checkin_reset_落在次日零点附近() {
        // 目标为明日 00:05：当前时刻任意，间隔 ∈ (300s, 86700s]，下限被 max(600) 夹住
        let secs = secs_until_next_checkin_reset();
        assert!((600..=86_700).contains(&secs), "secs={secs}");
    }

    #[test]
    fn as_int_tolerant_宽容归一() {
        assert_eq!(as_int_tolerant(&json!(5)), Some(5));
        assert_eq!(as_int_tolerant(&json!(2.0)), Some(2));
        assert_eq!(as_int_tolerant(&json!("15")), Some(15));
        assert_eq!(as_int_tolerant(&json!(true)), None);
        assert_eq!(as_int_tolerant(&json!(false)), None);
        assert_eq!(as_int_tolerant(&json!(-5)), Some(-5)); // 归一不拦负值，由调用方按语义排除
        assert_eq!(as_int_tolerant(&json!(1.5)), None);
        assert_eq!(as_int_tolerant(&json!("abc")), None);
        assert_eq!(as_int_tolerant(&json!(null)), None);
    }

    #[test]
    fn unwrap_scopes_与_find_field_信封下钻() {
        // 外层优先：顶层 credits 命中，不深挖内层
        let payload = json!({"code": 0, "data": {"result": {"credits": 99}}, "credits": 1});
        assert_eq!(find_payload_field(&payload, "credits"), Some(&json!(1)));
        // 字段被包裹时沿 data/result 下钻命中
        let deep = json!({"data": {"result": {"credits": 42}}});
        assert_eq!(find_payload_field(&deep, "credits"), Some(&json!(42)));
        // 不存在的字段 / 非 dict 输入
        assert_eq!(find_payload_field(&json!({"other": 1}), "credits"), None);
        assert_eq!(find_payload_field(&json!(null), "credits"), None);
    }

    #[test]
    fn parse_claim_reward_零值跳过与多层嵌套() {
        // credits:0 占位不挡住后面的真实奖励字段
        assert_eq!(
            parse_claim_reward(Some(&json!({"code": 0, "data": {"credits": 0, "reward": 12}}))),
            Some(12)
        );
        // 多层信封：data.data.reward 也能命中
        assert_eq!(
            parse_claim_reward(Some(&json!({"code": 0, "data": {"data": {"reward": 9}}}))),
            Some(9)
        );
        // 内层优先于顶层
        assert_eq!(
            parse_claim_reward(Some(&json!({"code": 0, "data": {"delta": 7}, "credits": 99}))),
            Some(7)
        );
        // 全部候选字段均为 0 → 无奖励
        assert_eq!(parse_claim_reward(Some(&json!({"code": 0, "data": {"credits": 0}}))), None);
        // 0 值不再被当作有效奖励（旧行为会返回 0，delta 联动显示「积分+0」）
        assert_eq!(parse_claim_reward(Some(&json!({"code": 0, "data": {"amount": 0}}))), None);
    }
}
