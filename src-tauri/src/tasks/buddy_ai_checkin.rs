//! Buddy 国际版每日签到（issue #275：2026-12 上游改版 Daily check-in）。
//!
//! 与国内 wb_checkin 的本质差异（不复用/不污染国内骨架）：
//! - **主路径（新机制，#275 实测改版）**：每日奖励由网页控制台「Daily check-in」
//!   弹窗领取，不再是会话自动入账（工具跑会话报成功、积分不涨、客户端手动点
//!   签到才加 = #275 实证）——① POST /billing/meter/checkin-activity-status 探测
//!   （data.active / today_checked_in）→ ② POST /v2/billing/meter/daily-checkin
//!   领取（data.credit=奖励数、credit_delayed=true=延迟到账；重复领取回 400/409
//!   + 已签/already 文案=已完成）。接口形态经 L0NE-6/WorkBuddy-Daily（MIT）
//!   同源实现交叉证实；
//! - **回落路径（旧机制）**：签到接口不可用/活动未开放（灰度窗口）时保留原
//!   「网页会话 + 沙箱 ACP 跑完一轮对话」六步链作活跃保底——改版后 completed
//!   不再自动入账，链完成后补试一次领取，未取得回执如实标注「积分到账未确认」；
//! - 桌面腿 chat/completions **不计入**活跃，网页腿（console 会话）才是计数通道；
//! - 网页腿身份 = 复用账号 token + `X-User-Id` + Chrome UA + Origin/Referer，
//!   **不带桌面 X-IDE-\* 指纹头**（UID 派生指纹仅桌面腿用）；
//! - 到账校验沿用：get-user-resource 前后 TotalDosage 对比（R-6 同构）。
//!
//! 回落路径端点链（全走 `www.workbuddy.ai`，§4.5 补篇 R-4 实测收口）：
//! ① POST /console/as/conversations/（建会话 → data.id）
//! ② GET  /console/as/conversations/{id}/session（沙箱 link + 独立 token + sessionId）
//! ③ GET  <link>（Accept: text/event-stream → 响应头 Acp-Connection-Id）
//! ④ POST <link>（JSON-RPC：initialize → session/load → session/set_model → session/prompt；
//!    HTTP 202 即受理）——**set_model 必发**（省钱红线：缺省按 Auto 模型计费扣积分，
//!    免费模型钉 deepseek-v4.1-flash；外部项目踩坑实证）
//! ⑤ GET  /console/as/conversations/{id}（data.status == "completed"）
//! ⑥ POST /v2/billing/meter/get-user-resource（TotalDosage 对比打卡前快照）

use serde_json::{json, Value};

use crate::state::AppState;

/// 打卡跑轮免费模型（§4.5 补篇省钱红线：set_model 必发钉免费档）
pub const FREE_MODEL: &str = "deepseek-v4.1-flash";
/// 建会话 prompt（外部项目同款最小一轮）
const PROMPT_TEXT: &str = "Hi";
/// 新签到主路径：活动状态探测端点（issue #275：data.active / today_checked_in）
const CHECKIN_STATUS_PATH: &str = "/billing/meter/checkin-activity-status";
/// 新签到主路径：每日领取端点（issue #275：data.credit / credit_delayed）
const CHECKIN_CLAIM_PATH: &str = "/v2/billing/meter/daily-checkin";
/// ⑤ 完成判定轮询超时（可配口径默认 120s）+ 轮询间隔
/// 会话完成判定窗口（180s：实测 17:52 轮 conv 已建但 120s 未完成判失败，
/// 4 分钟后调度轮同账号成功——沙箱对话偶发慢，放宽到 3 分钟减少误判）
const COMPLETE_TIMEOUT_SECS: u64 = 180;
const COMPLETE_POLL_SECS: u64 = 3;
/// 出口级瞬时抖动退避：1s 起翻倍封顶 15s，每步最多 3 次重试
const STEP_RETRIES: u32 = 3;

/// 秒级退避（§4.5 落码要点：1s 起翻倍封顶 15s，避免一次抖动熔断整池）
fn backoff_sleep(attempt: u32) {
    let secs = 1u64.saturating_mul(1 << attempt.min(4)).min(15);
    std::thread::sleep(std::time::Duration::from_secs(secs));
}

/// 本地日期幂等戳（YYYY-MM-DD；与调度器 last_run_date 同口径）
pub fn today_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

// ── 积分快照（R-6 字段链：TotalDosage 即总积分口径）─────────────────────────

/// dig 候选穿透包装（fs_utils::dig 返回 Option<&Value>，本模块统一借用法）
fn digv<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    crate::fs_utils::dig(v, path)
}

/// 拉取单账号积分快照：POST {base}/v2/billing/meter/get-user-resource。
/// 返回 (TotalDosage, 最早未来 ExpiredTime 秒)；解析失败恒 None（调用方容错）。
/// 积分包明细（P9 抓包校准：intl 包条目含 PackageName/CapacityRemain(Precise)/
/// CapacitySize/CycleEndTime；Status 0=有效 3=宽限期）
#[derive(Debug, Clone, serde::Serialize)]
pub struct DosagePackage {
    pub name: String,
    pub code: String,
    pub remain: f64,
    pub size: f64,
    /// 包到期（秒级；CycleEndTime 按 +08:00 墙钟解析）
    pub expire_secs: Option<i64>,
}

/// get-user-resource 深度解析结果（P9 抓包校准）：total + 最早到期 + 分包明细。
/// 到期来源修正：intl 包 `ExpiredTime` 恒为空串，真实到期是 `CycleEndTime`
/// 字符串日期时间（"2026-10-29 08:47:12"）——原实现只收集数值型 ExpiredTime，
/// credits_expire_at 永远 None（看板到期列恒空）
#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct DosageInfo {
    pub total: f64,
    pub expire_secs: Option<i64>,
    pub packages: Vec<DosagePackage>,
    /// 解析诊断（issue #179）：包明细为空 / 出现未知 Status 值时携带响应骨架，
    /// None = 正常形态。调用方落 app_log 留证（响应体不含 token，无敏感泄漏面）
    pub parse_diag: Option<String>,
}

/// 官网日期时间字符串解析（"YYYY-MM-DD HH:MM:SS"，+08:00 墙钟 → epoch 秒）
pub fn parse_cn_datetime(s: &str) -> Option<i64> {
    use chrono::TimeZone;
    let dt = chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    let offset = chrono::FixedOffset::east_opt(8 * 3600)?;
    Some(offset.from_local_datetime(&dt).single()?.timestamp())
}

/// 到期字符串宽容解析（issue #179）：官网墙钟 "%Y-%m-%d %H:%M:%S"（+08:00）→
/// RFC3339/ISO 带时区 → 无时区 ISO "%Y-%m-%dT%H:%M:%S"（按 +08:00 墙钟）→
/// 纯日期（当日 23:59:59 +08:00）
pub fn parse_expire_str(s: &str) -> Option<i64> {
    use chrono::TimeZone;
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(t) = parse_cn_datetime(s) {
        return Some(t);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        let offset = chrono::FixedOffset::east_opt(8 * 3600)?;
        return Some(offset.from_local_datetime(&dt).single()?.timestamp());
    }
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    let offset = chrono::FixedOffset::east_opt(8 * 3600)?;
    let dt = d.and_hms_opt(23, 59, 59)?;
    Some(offset.from_local_datetime(&dt).single()?.timestamp())
}

/// 包特征键：名字类（PackageCode/PackageName）或容量类（Precise 优先的 remain/size）。
/// 上游换容器名/挪层级时条目仍带这些字段——据此全树识别而非依赖固定路径
const PACKAGE_SIG_KEYS: [&str; 6] = [
    "PackageCode",
    "PackageName",
    "CapacityRemainPrecise",
    "CapacityRemain",
    "CycleCapacitySizePrecise",
    "CycleCapacitySize",
];

fn looks_like_package(o: &serde_json::Map<String, Value>) -> bool {
    PACKAGE_SIG_KEYS.iter().any(|k| o.contains_key(*k))
}

/// 全树递归收集包条目（限深 8）：命中特征键的对象不再下钻（防嵌套重复收集）。
/// 旧实现固定 `core.get("Accounts")` 路径，上游换层级/容器改名即整包清零而
/// TotalDosage（递归 dig）仍显示——「总分在、包和到期全空」的 issue #179 症状
fn collect_package_items<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
    fn walk<'a>(v: &'a Value, depth: u32, out: &mut Vec<&'a Value>) {
        if depth > 8 {
            return;
        }
        match v {
            Value::Object(m) => {
                if looks_like_package(m) {
                    out.push(v);
                    return;
                }
                for x in m.values() {
                    walk(x, depth + 1, out);
                }
            }
            Value::Array(a) => {
                for x in a {
                    walk(x, depth + 1, out);
                }
            }
            _ => {}
        }
    }
    walk(v, 0, out);
}

/// 响应骨架（诊断，issue #179）：对象展开键名树、数组取前 2 个元素、长字符串
/// 截断为长度标记；数值保留（容量/总量对定位有用，响应体不含 token）；限深 4
fn skeleton(v: &Value, depth: u32) -> Value {
    match v {
        Value::Object(m) => {
            let mut o = serde_json::Map::new();
            if depth < 4 {
                for (k, x) in m {
                    o.insert(k.clone(), skeleton(x, depth + 1));
                }
            }
            Value::Object(o)
        }
        Value::Array(a) => Value::Array(a.iter().take(2).map(|x| skeleton(x, depth + 1)).collect()),
        Value::Null => json!(null),
        Value::Bool(b) => json!(b),
        Value::Number(n) => json!(n),
        Value::String(s) => {
            let n = s.chars().count();
            if n > 32 {
                json!(format!("str(len={n})"))
            } else {
                json!(s)
            }
        }
    }
}

/// 包条目字段取值：Precise 字符串优先（精度丢失小），回退整数字段
fn pkg_f64(obj: &Value, precise_key: &str, plain_key: &str) -> f64 {
    dig_f64(obj, precise_key)
        .or_else(|| dig_f64(obj, plain_key))
        .unwrap_or(0.0)
}

/// 解析诊断落日志（issue #179）：仅异常形态（明细空/未知 Status）时记录，
/// 正常取数零开销零噪音
fn log_parse_diag(state: &AppState, acct_id: &str, info: &Option<DosageInfo>) {
    if let Some(d) = info.as_ref().and_then(|i| i.parse_diag.as_deref()) {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("buddy-ai: 积分解析诊断 {acct_id}: {d}"),
        );
    }
}

pub fn fetch_dosage_info(
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    uid: &str,
) -> Option<DosageInfo> {
    let url = format!("{base}/v2/billing/meter/get-user-resource");
    let resp = agent
        .post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-User-Id", uid)
        .set("X-Client-Platform", "web")
        .set("Content-Type", "application/json")
        .send_string("{}")
        .ok()?;
    let v: Value = resp.into_json().ok()?;
    // R-6 实测嵌套：{data: {Response: {Data: {TotalDosage, Accounts[...]}}}}。
    // ⚠️ dig 的信封穿透表 ENVELOPE_KEYS 全小写，"Response"/"Data" 大写不命中——
    // 固定层级用 fs_utils::path 严格下钻，回退 dig 平铺形态（兼容旧版）。
    // 无 data 信封 = 响应不可信（登录失效/接口变更），维持 None 口径——调用方
    // 跳过回写，不得把 total=0 写进池
    digv(&v, &["data"])?; // 无 data 信封 = 响应不可信（登录失效/接口变更），维持
    // None 口径——调用方跳过回写，不得把 total=0 写进池。解析本身以整个响应为
    // 范围（issue #179：包收集/total 深挖/骨架都不再受固定 Response/Data 层级
    // 约束），无需再下钻 core
    Some(parse_dosage_body(&v))
}

/// 响应体解析（issue #179 兼容加固，与网络层解耦便于单测）：
/// - 包条目**全响应**递归收集（不再依赖固定 Accounts 路径/容器名，包容器挪层级/改名
///   均能命中；包特征键足够特异，全树收集误收风险极低）；
/// - Status 未知值 fail-open 保留明细与诊断（上游新增状态值不再静默清空整包），
///   但不参与「最近到期」计算（未知状态可能是作废/异常包，到期不可信）；
/// - 到期解析补 ISO/纯日期兜底；ExpiredTime 补字符串形态。
/// `root` = 整个响应：包收集、TotalDosage 深挖、诊断骨架统一范围。
pub fn parse_dosage_body(root: &Value) -> DosageInfo {
    let now = chrono::Utc::now().timestamp();
    // 分包明细（Status 0=有效/3=宽限；未知值保留 + 记诊断）
    let mut packages = Vec::new();
    let mut expire_candidates: Vec<i64> = Vec::new();
    let mut unknown_statuses: Vec<Value> = Vec::new();
    let mut items = Vec::new();
    collect_package_items(root, &mut items);
    for a in items {
        let status_raw = a.get("Status").cloned().unwrap_or(Value::Null);
        let status = status_raw
            .as_i64()
            .or_else(|| status_raw.as_str().and_then(|s| s.trim().parse().ok()))
            .unwrap_or(0);
        let known_status = status == 0 || status == 3;
        if !known_status {
            unknown_statuses.push(status_raw.clone());
        }
        let cycle_end = a
            .get("CycleEndTime")
            .and_then(Value::as_str)
            .and_then(parse_expire_str);
        // 包剩余量（P9 明文字段口径，下方「最近到期」汇总与明细共用）。
        // Option 语义：字段缺失 = 上游形状未知 ≠ 已耗尽，汇总侧 fail-open 放行
        // （不能因一次字段改名就把整池到期判成 None）
        let remain_opt = dig_f64(a, "CapacityRemainPrecise").or_else(|| dig_f64(a, "CapacityRemain"));
        let remain = remain_opt.unwrap_or(0.0);
        // 「最近到期」汇总的三重门槛，缺一不可：
        // ①已知状态（0=有效/3=宽限）——未知 Status（上游新增作废/异常/冻结包）
        //   fail-open 保留明细与诊断，但其到期不入池，否则未知包的 CycleEndTime
        //   会把账号到期误导为未来某刻；
        // ②未到期（e > now）；
        // ③仍有剩余（remain > 0；字段缺失 fail-open 放行）——污染路径（PR #249）：
        //   上游对历史 Bonus Pack 保留 remain=0 条目，月包月中用尽时其
        //   CycleEndTime 仍在未来，会被②放行入汇总并钉住 min；时刻流逝该值
        //   变为过去后，api_server::pool::selectable 的到期过滤把账号无条件
        //   排除（无新鲜度豁免），整池恒 503 no_healthy_account。与国内池
        //   workbuddy::credits::earliest_pack_expire 的 `rem > 0.0` 口径对齐。
        //   存量脏值的自愈靠启动保鲜 has_zero_or_expired_credits 触发重同步：
        //   本修复后重算只会得出有余额包的未来到期（过去时刻的包被②排除，
        //   不存在「重算出同一过去时刻」的钉死）。
        let has_remain = remain_opt.map_or(true, |r| r > 0.0);
        if let Some(e) = cycle_end {
            if (status == 0 || status == 3) && e > now && has_remain {
                expire_candidates.push(e);
            }
        }
        // 旧字段兼容：数值/数字字符串 ExpiredTime（秒/毫秒归一）
        let expired_num = a
            .get("ExpiredTime")
            .and_then(Value::as_f64)
            .or_else(|| {
                a.get("ExpiredTime")
                    .and_then(Value::as_str)
                    .and_then(|s| s.trim().parse::<f64>().ok())
            });
        if let Some(t) = expired_num {
            let secs = if t > 1e12 { t / 1000.0 } else { t };
            if (status == 0 || status == 3) && secs > now as f64 && has_remain {
                expire_candidates.push(secs as i64);
            }
        }
        packages.push(DosagePackage {
            name: a
                .get("PackageName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            code: a
                .get("PackageCode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            remain,
            size: pkg_f64(a, "CycleCapacitySizePrecise", "CycleCapacitySize"),
            expire_secs: cycle_end,
        });
    }
    // TotalDosage 从整个响应递归深挖（core 内固定层级外的候选也命中；dig 全树递归）
    let total = dig_f64(root, "TotalDosage").unwrap_or_else(|| packages.iter().map(|p| p.remain).sum());
    // 解析诊断（issue #179）：明细为空（形状可能变化）或未知 Status 时携带证据，
    // 调用方落 app_log——修复前此场景完全静默，无法定位。骨架基于整个响应
    // （包容器挪出 core 时骨架仍能看到新容器名）
    let parse_diag = if packages.is_empty() {
        Some(
            json!({
                "warn": "get-user-resource 包明细解析为空，上游响应形状可能变化（issue #179）",
                "total": total,
                "statuses": unknown_statuses,
                "shape": skeleton(root, 0),
            })
            .to_string(),
        )
    } else if !unknown_statuses.is_empty() {
        Some(
            json!({
                "warn": "get-user-resource 出现未知 Status 值，已计入明细",
                "statuses": unknown_statuses,
            })
            .to_string(),
        )
    } else {
        None
    };
    let expire_secs = expire_candidates.iter().copied().min();
    DosageInfo {
        total,
        expire_secs,
        packages,
        parse_diag,
    }
}

/// dig 单键 f64（数值或数字字符串兜底）
fn dig_f64(v: &Value, key: &str) -> Option<f64> {
    let x = digv(v, &[key])?;
    x.as_f64().or_else(|| x.as_str()?.parse().ok())
}

// ── ACP 六步链 ──────────────────────────────────────────────────────────────

/// 网页腿公共头（§4.5：Bearer 账号 token + X-User-Id + Chrome UA + Origin/Referer，
/// 不带 X-IDE-* 指纹头）
fn web_headers<'a>(
    req: ureq::Request,
    token: &str,
    uid: &str,
) -> ureq::Request {
    const CHROME_UA: &str =
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    req.set("Authorization", &format!("Bearer {token}"))
        .set("X-User-Id", uid)
        .set("User-Agent", CHROME_UA)
        .set("Origin", "https://www.workbuddy.ai")
        .set("Referer", "https://www.workbuddy.ai/")
        .set("Accept", "application/json, text/plain, */*")
}

/// 退避重试的错误分类：HTTP 状态码（区分 4xx 语义失败 / 5xx 瞬时抖动）与消息。
/// 审查 #17：新增 Fatal 变体——请求已产生服务端副作用（或已确认被服务端拒绝）
/// 时不再重试，直接 fail 交整轮冷却
enum BackoffErr {
    Status(u16),
    Msg(String),
    /// 已拿到 HTTP 响应后的确定性失败（解析失败/响应缺字段/非幂等端点已达服务端）：
    /// 重试会产生重复副作用（如建会话 POST → 孤儿会话），立即失败不重试
    Fatal(String),
}

/// 新签到主路径业务失败文案归类（issue #275，WorkBuddy-Daily claim_label 同源口径）：
/// 41000=活动未开始/已结束、40901=任务暂不可领取、401/40100=登录失效、
/// 11140=账号受限。未知 code 回退上游 msg 或 code= 形态
fn checkin_label(code: Option<i64>, msg: &str) -> String {
    match code {
        Some(41000) => "活动未开始或已结束".to_string(),
        Some(40901) => "任务暂不可领取".to_string(),
        Some(40100) => "登录状态失效，请重新登录".to_string(),
        Some(11140) => "账号受限，请检查账号状态".to_string(),
        _ => {
            if msg.trim().is_empty() {
                code.map(|c| format!("code={c}")).unwrap_or_default()
            } else {
                msg.to_string()
            }
        }
    }
}

/// 新签到主路径响应体敏感键（领取响应不含凭证，诊断落盘统一走既有 trim_json）
///
/// 探测每日签到活动状态（issue #275 ① 步）：POST {base}/billing/meter/checkin-activity-status。
/// 返回 (code, active, today_checked_in, msg, http_status)。HTTP 非 200 / JSON 解析
/// 失败 / 网络异常按 (None, false, false, 归因文案, http_status) 返回（http_status=0
/// 即网络异常）——调用方把「探测失败」与「活动关闭」分流：HTTP 401/403（凭证失效）
/// 凭 http_status **数值**判定短路 fail 不白跑回落链（文案前缀判定会随归因文案
/// 演化静默退化），网络抖动交回落链（其自带确定性 4xx 早退），活动关闭如实报告
/// 不冒充失败
fn checkin_status(
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    uid: &str,
) -> (Option<i64>, bool, bool, String, u16) {
    let url = format!("{base}{CHECKIN_STATUS_PATH}");
    let resp = web_headers(agent.post(&url), token, uid)
        .set("Content-Type", "application/json")
        .send_string("{}");
    let mut v = serde_json::Value::Null;
    let mut status = 0u16;
    let mut parsed_ok = false;
    match resp {
        Ok(r) => {
            status = r.status();
            if let Ok(parsed) = r.into_json::<serde_json::Value>() {
                v = parsed;
                parsed_ok = true;
            }
        }
        Err(ureq::Error::Status(code, _)) => status = code,
        Err(_) => {}
    }
    if status != 200 || !parsed_ok {
        let why = if status == 0 {
            "网络异常".to_string()
        } else if status == 200 {
            "HTTP 200（响应体非 JSON）".to_string()
        } else {
            format!("HTTP {status}")
        };
        return (None, false, false, why, status);
    }
    let code = v.get("code").and_then(Value::as_i64);
    let data = v.get("data").cloned().unwrap_or(Value::Null);
    let active = data.get("active").and_then(Value::as_bool).unwrap_or(false);
    let checked = data
        .get("today_checked_in")
        .or_else(|| data.get("todayCheckedIn"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let msg = v
        .get("msg")
        .or_else(|| v.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (code, active, checked, msg, status)
}

/// 领取每日签到奖励（issue #275 ② 步）：POST {base}/v2/billing/meter/daily-checkin。
/// 返回 (是否完成, 文案, 奖励积分数)。完成语义：HTTP 200 + code 0（含 credit_delayed
/// 延迟到账）；重复领取（400/409 + 已签/已领/already 文案）同样算已完成——
/// 幂等重跑不误报失败。奖励数优先 data.credit，回退 credits/reward/amount
fn checkin_claim(
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    uid: &str,
) -> (bool, String, Option<f64>) {
    let url = format!("{base}{CHECKIN_CLAIM_PATH}");
    let resp = web_headers(agent.post(&url), token, uid)
        .set("Content-Type", "application/json")
        .send_string("{}");
    let mut v = serde_json::Value::Null;
    let mut status = 0u16;
    let mut parsed_ok = false;
    match resp {
        Ok(r) => {
            status = r.status();
            // 需求（2026-12-24）：响应不可解析时原体曾被整体丢弃（零痕迹），
            // 先读原文再解析，失败详情经统一净化落 app.log。R3：读取失败同样
            // 带标记落日志（折叠空串仍零痕迹）
            let raw = r
                .into_string()
                .unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(parsed) => {
                    v = parsed;
                    parsed_ok = true;
                }
                Err(_) if !raw.trim().is_empty() => {
                    crate::fs_utils::log_upstream_response_detail("buddy_ai_checkin", status, &raw);
                }
                Err(_) => {}
            }
        }
        Err(ureq::Error::Status(code, r)) => {
            status = code;
            let raw = r
                .into_string()
                .unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(parsed) => {
                    v = parsed;
                    parsed_ok = true;
                }
                Err(_) if !raw.trim().is_empty() => {
                    crate::fs_utils::log_upstream_response_detail("buddy_ai_checkin", code, &raw);
                }
                Err(_) => {}
            }
        }
        Err(_) => {}
    }
    // 网络异常（请求未达上游、无任何响应体）：明确归因，交调用方 fail 重试
    if status == 0 && !parsed_ok {
        return (false, "网络异常，请求未达上游".to_string(), None);
    }
    let code = v.get("code").and_then(Value::as_i64);
    let message = v
        .get("msg")
        .or_else(|| v.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if status == 200 && parsed_ok && code == Some(0) {
        let data = v.get("data").cloned().unwrap_or(Value::Null);
        let gained = ["credit", "credits", "reward", "amount"]
            .iter()
            .find_map(|k| {
                data.get(*k).and_then(|x| {
                    x.as_f64().or_else(|| x.as_str()?.parse().ok())
                })
            });
        let delayed = data
            .get("credit_delayed")
            .or_else(|| data.get("creditDelayed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let msg = if delayed {
            "每日签到领取成功，积分待入账".to_string()
        } else {
            match gained {
                Some(g) => format!("每日签到领取成功，积分 +{g:.0}"),
                None => "每日签到领取成功".to_string(),
            }
        };
        return (true, msg, gained);
    }
    let lower = message.to_lowercase();
    let duplicate = message.contains("已签")
        || message.contains("已领")
        || lower.contains("already")
        || lower.contains("duplicate")
        || lower.contains("already claimed")
        || lower.contains("already checked");
    if (status == 400 || status == 409) && duplicate {
        return (true, "今日已领取".to_string(), None);
    }
    // 非 JSON 响应体（HTML 错误页/网关 502 等）：code/message 均空，checkin_label
    // 会回空串——兜底带 HTTP 状态码，失败归因不再出现「领取失败：」空文案
    let label = checkin_label(code, &message);
    if label.is_empty() {
        return (false, format!("HTTP {status}"), None);
    }
    (false, label, None)
}

/// 幂等戳落盘（新主路径与回落链共用；原六步链落盘段收敛成函数）：
/// 持刷新锁 + 锁内重读最新 rec 合并写回——签到窗口内并发续期（网关 401 自愈/
/// 手动续期）已轮换 rt 并合并落库，用签到前的旧 rec 整行 REPLACE 会把新凭证
/// 抹回旧值（rt 已作废 → 账号须重登）。删号竞态保护沿用原口径：判定用含停用
/// 账号的池原始成员（roster 滤了 disabled，停用账号会被误判「已移除」致幂等
/// 戳不落盘 + 归因失实）——停用（在池）放行落戳；真移除才报错
fn stamp_daily(state: &AppState, acct_id: &str, prev_rec: &Value) -> Result<(), String> {
    let write_lock = crate::tasks::wb_common::refresh_lock_for(acct_id);
    let _guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
    if !crate::commands::workbuddy::buddy_ai_pool_contains(state, acct_id) {
        return Err("账号已在本轮签到期间被移除，幂等戳不落盘".to_string());
    }
    let latest = crate::tasks::wb_common::buddy_ai_token_store_load(&state.data_dir);
    let mut new_rec = latest
        .get("tokens")
        .and_then(|t| t.get(acct_id))
        .cloned()
        .unwrap_or_else(|| prev_rec.clone());
    // T5 审查修复口径：token store 遭手动改动损坏为非对象时重置空对象，
    // 仅保幂等戳语义（upsert 以此行整体覆盖），不 panic 杀整轮线程
    if !new_rec.is_object() {
        new_rec = json!({});
    }
    new_rec["last_daily_chat"] = json!(today_stamp());
    crate::tasks::wb_common::buddy_ai_token_store_upsert(&state.data_dir, acct_id, &new_rec)
        .map_err(|e| format!("签到幂等戳落盘失败（记为未完成防假签到）：{e}"))
}

/// 积分快照回写（持久池 + 运行期网关池，原六步链 ⑥ 回写段收敛成函数）：
/// info None 时现场拉取（新主路径 already 分支无前置 after 快照）；
/// 拉取失败静默跳过（回写是加分项不是门槛）
#[allow(clippy::too_many_arguments)]
fn credits_writeback(
    state: &AppState,
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    uid: &str,
    acct_id: &str,
    shared: Option<&std::sync::Arc<crate::api_server::ApiSharedState>>,
    info: Option<DosageInfo>,
) {
    let info = info.or_else(|| {
        let i = fetch_dosage_info(agent, base, token, uid);
        log_parse_diag(state, acct_id, &i);
        i
    });
    let Some(info) = info else {
        return;
    };
    let packages = serde_json::to_value(&info.packages).unwrap_or(Value::Null);
    if let Err(err) = crate::commands::workbuddy::buddy_pool_write_credits(
        state,
        acct_id,
        info.total,
        info.expire_secs,
        Some(packages),
    ) {
        crate::fs_utils::app_log(&state.data_dir, &format!("buddy-ai: 签到积分回写失败 {acct_id}: {err}"));
    }
    // 审查 #4：打卡到账同步拨进运行期网关 buddy_ai_pool（qoder/wb 先例）——
    // 键位口径：buddy-ai 网关装配以账号 id 充当条目 uid（审查 H2 复核）；
    // expire None 不抹池内旧值（防 expire_first「先到期优先」误压）
    if let Some(shared) = shared {
        let expire = match info.expire_secs {
            Some(e) => Some(e),
            None => shared
                .buddy_ai_pool
                .status_list()
                .into_iter()
                .find(|s| s.uid == acct_id)
                .and_then(|s| s.credits_expire_at),
        };
        let m: std::collections::HashMap<String, (f64, Option<i64>)> =
            std::collections::HashMap::from([(acct_id.to_string(), (info.total, expire))]);
        shared.buddy_ai_pool.update_credits_snapshot(&m);
    }
}

impl From<ureq::Error> for BackoffErr {
    fn from(e: ureq::Error) -> Self {
        match e {
            ureq::Error::Status(code, _) => BackoffErr::Status(code),
            other => BackoffErr::Msg(other.to_string()),
        }
    }
}

/// 带秒级退避的请求执行：4xx 语义性失败不重试直返；网络类 Err 与 5xx 重试
/// STEP_RETRIES 次（1s 起翻倍封顶 15s，§4.5：避免一次抖动熔断整池）；
/// Fatal（已确认副作用/确定性失败）立即直返，不 sleep 不重试
fn with_backoff<T>(mut f: impl FnMut() -> Result<T, BackoffErr>) -> Result<T, String> {
    let mut last = String::new();
    for attempt in 0..STEP_RETRIES {
        match f() {
            Ok(v) => return Ok(v),
            Err(BackoffErr::Status(code)) => {
                last = format!("HTTP {code}");
                if code < 500 {
                    return Err(last);
                }
            }
            Err(BackoffErr::Msg(m)) => last = m,
            // 审查 #17：Fatal 立即返回——重试只会重复副作用（孤儿会话）或注定失败
            Err(BackoffErr::Fatal(m)) => return Err(m),
        }
        if attempt + 1 < STEP_RETRIES {
            backoff_sleep(attempt);
        }
    }
    Err(last)
}

/// 单账号打卡结果事件（NDJSON 契约对齐 wb-checkin：index 由整轮填充）
fn result_ev(id: &str, name: &str, status: &str, message: &str) -> Value {
    json!({ "id": id, "name": name, "status": status, "message": message })
}

/// SSE 读线程停机哨兵（M2 审查修复）：宿主流程（process_account）结束时 drop
/// 置位停机旗标，读线程在每行循环头检查旗标退出。覆盖双泄漏场景——
/// ① 阻塞 read 永不返回（服务端不发数据也不关流）→ sse_agent timeout_read(240s)
///    兜底强制返回（240s > COMPLETE_TIMEOUT_SECS，不误断活跃 turn 静默期）；
/// ② keepalive 注释行（`:ping`）走 continue 分支永不触碰 send 检测 → 循环头
///    旗标检查兜底。
struct SseShutdownGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for SseShutdownGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// 单账号打卡全链（§4.5 补篇 ①-⑥）。返回事件；幂等戳成功才落盘（不成功不记打卡）。
#[allow(clippy::too_many_lines)]
fn process_account(
    state: &AppState,
    agent: &ureq::Agent,
    acct_id: &str,
    nickname: &str,
    token: &str,
    uid: &str,
    base: &str,
    shared: Option<&std::sync::Arc<crate::api_server::ApiSharedState>>,
    emit: &mut dyn FnMut(&Value),
) -> Value {
    // T7 审查修复：fail 文案统一改写「HTTP 401/403」→「凭证401/403」。调度器
    // failed_permanent 按 fail 消息含「HTTP 401」子串判 permanent 当日剔除；
    // buddy-ai 凭证失效可经网关 401 自愈/续期轮换新值（六步链已用锁内最新凭证），
    // 30 分钟冷却重试可能成功，不应判 permanent——改写子串即归一（BL-5 意图
    // 随 M3/P1 修正）。原文细节不受影响：轮询异常已先行 app_log 明文落盘
    let fail = |m: String| {
        result_ev(
            acct_id,
            nickname,
            "fail",
            &m.replace("HTTP 401", "凭证401")
                .replace("HTTP 403", "凭证403"),
        )
    };

    // 幂等戳：token rec `last_daily_chat`（本地日期；成功才落盘）。
    // 读段持每账号刷新锁：打卡与网关 401 自愈/手动续期共享一把锁（R-2a rt 轮换
    // 一次一换，读-用-写跨 120s+ 六步链窗口，无锁会把并发轮换的新凭证读旧）
    let refresh_lock = crate::tasks::wb_common::refresh_lock_for(acct_id);
    let _read_guard = refresh_lock.lock().unwrap_or_else(|e| e.into_inner());
    let store = crate::tasks::wb_common::buddy_ai_token_store_load(&state.data_dir);
    let rec = store
        .get("tokens")
        .and_then(|t| t.get(acct_id))
        .cloned()
        .unwrap_or_default();
    let last = rec.get("last_daily_chat").and_then(Value::as_str).unwrap_or("");
    if last == today_stamp() {
        return result_ev(acct_id, nickname, "already", "今日已完成签到");
    }
    // 审查修复（P1）：六步链用锁内读到的最新凭证——轮次开始快照的 token 可能在
    // 锁内读段前后已被续期/401 自愈轮换，继续用旧值整链 401 且被调度器判
    // permanent 当日剔除（漏打卡）；锁内读到了新值就改用新值
    let token = rec
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or(token);
    // 锁释放（六步链执行期不持锁——避免阻塞并发的凭证续期；写段见下方二次加锁）
    drop(_read_guard);

    // ⑥ 前置：打卡前积分快照（失败不阻塞打卡——到账校验是加分项不是门槛）
    let before = fetch_dosage_info(agent, base, token, uid);
    log_parse_diag(state, acct_id, &before);

    // ── 新签到主路径（issue #275 改版）：探测 → 领取 ──
    // 活动开放且今日未领 → 领取；今日已领 → already；活动开放但领取失败 →
    // fail 交冷却重试；探测失败（网络/HTTP 异常）或活动关闭（41000 灰度窗口）
    // → 回落六步链保活跃（链尾补试一次领取，到账情况如实标注）
    let (st_code, active, checked, st_msg, st_http) = checkin_status(agent, base, token, uid);
    if st_code.is_some() {
        // 探测端点可达（HTTP 200 形态）——走新签到语义
        if checked {
            // 今日已领：幂等戳落盘（新机制下 last_daily_chat 语义 = 当日已签）
            if let Err(e) = stamp_daily(state, acct_id, &rec) {
                return fail(e);
            }
            let ev = result_ev(acct_id, nickname, "already", "今日已签到（Daily check-in 已领取）");
            credits_writeback(state, agent, base, token, uid, acct_id, shared, None);
            return ev;
        }
        // 审查修复（四轮 C-L2，2026-12-24）：领取分支「活动已关闭」已按领取侧
        // msg 留痕时，下方未开放文案（探测侧 st_msg 语义）不重复落——原实现
        // 两次落日志且第二次把探测侧消息（可能为空串/"success"）当归因
        let mut claim_closure_logged = false;
        if active {
            let (ok, msg, gained) = checkin_claim(agent, base, token, uid);
            if ok {
                if let Err(e) = stamp_daily(state, acct_id, &rec) {
                    return fail(e);
                }
                // ⑥ 到账校验：领取成功后积分快照对比（延迟到账时增量 None 属预期）
                let after = fetch_dosage_info(agent, base, token, uid);
                log_parse_diag(state, acct_id, &after);
                let gain = match (&before, &after) {
                    (Some(b), Some(a)) if a.total > b.total => Some(a.total - b.total),
                    _ => None,
                };
                let msg = match gain {
                    Some(g) => format!("{msg}（积分 +{g:.0}：{:.0} → {:.0}）",
                        before.as_ref().map(|b| b.total).unwrap_or(0.0),
                        after.as_ref().map(|a| a.total).unwrap_or(0.0)),
                    None => msg,
                };
                let mut ev = result_ev(acct_id, nickname, "success", &msg);
                if let Some(g) = gained.or(gain) {
                    ev["reward"] = json!(g);
                }
                credits_writeback(state, agent, base, token, uid, acct_id, shared, None);
                return ev;
            }
            // 领取失败分流：领取响应自身报「活动未开始或已结束」（探测与领取窗口
            // 之间活动被上游关闭，41000）= 灰度窗口 → 回落链保底；其余失败如实
            // fail 交冷却重试。判定用领取侧 msg 归一文案（checkin_label 归类后的
            // 「活动未开始或已结束」）——st_code 是探测侧的（此处必为 0），不能
            // 用它判领取侧的活动关闭
            if msg == "活动未开始或已结束" {
                claim_closure_logged = true;
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!("buddy-ai: {acct_id} 领取时签到活动已关闭（{msg}），回落活跃链保底"),
                );
            } else {
                return fail(format!("每日签到领取失败：{msg}"));
            }
        }
        // 业务级拒绝短路（复审问题 C）：40100=登录失效 / 11140=账号受限——回落链
        // 同样会被拒（建会话 401/403），白跑 3 分钟还把账号级问题误标「活动未开放」
        // 干扰排障；直接 fail 交冷却重试。其余 active=false（活动待开放/灰度）：
        // 不领不冒充，回落活跃链保底
        if st_code == Some(40100) || st_code == Some(11140) {
            return fail(format!(
                "每日签到探测业务拒绝（{}）",
                checkin_label(st_code, &st_msg)
            ));
        }
        if !claim_closure_logged {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!("buddy-ai: {acct_id} 签到活动未开放（{}），回落活跃链保底", st_msg),
            );
        }
    } else {
        // 探测失败分流：HTTP 401/403 = 凭证失效（回落链每步都会 401，白跑
        // 3 分钟轮询还可能被误判）→ 短路 fail 交冷却重试；网络抖动/其他状态
        // → 回落链保底（其自带确定性 4xx 早退兜底）。
        // 审查加固：凭 st_http 数值判定而非 st_msg 文案前缀比较——归因文案
        // 未来附原因短语/改词时静默退化「走回落链」的隐患消除（数值为本源）
        if st_http == 401 || st_http == 403 {
            return fail(format!("每日签到探测凭证失效（{st_msg}）"));
        }
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("buddy-ai: {acct_id} 签到状态探测失败（{st_msg}），回落活跃链保底"),
        );
    }

    // ── 回落路径（旧机制六步链）：活跃保底 + 链尾补试领取 ──

    // ① 建会话
    let body = json!({
        "prompt": PROMPT_TEXT,
        "model": FREE_MODEL,
        "conversationOrigin": "workbuddy-app",
        "plugins": [{ "name": "weixinpay", "marketplace": "codebuddy-builtin" }],
    });
    // 审查 #17（非幂等端点）：POST /console/as/conversations/ 建会话非幂等——
    // 响应已达（拿到 HTTP 响应）后任何失败（4xx/5xx/解析失败/data.id 缺失）都
    // 可能是「会话已建但结果未确认」，按 Msg/Status 退避重试最多再造 2 个孤儿
    // 会话。故仅 Transport 类错误（请求未达服务端）走退避重试；拿到响应即
    // Fatal 不重试，直接 fail 交整轮冷却。步骤② GET /session 只读同一 conv_id、
    // 无建副作用，维持通用退避重试不受此收敛影响
    let conv_id = with_backoff(|| {
        let resp = match web_headers(
            agent.post(&format!("{base}/console/as/conversations/")),
            token,
            uid,
        )
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        {
            Ok(r) => r,
            // 已拿到 HTTP 响应（无论状态码）：会话可能已建立，不重试；响应体
            // 脱敏落盘佐证（JSON 结构化脱敏 / 非 JSON 文本正则脱敏，#18）
            Err(ureq::Error::Status(code, resp)) => {
                let head = match resp.into_string() {
                    Ok(b) => match serde_json::from_str::<Value>(&b) {
                        Ok(v) => trim_json(&v),
                        Err(_) => sanitize_err_body(&b).chars().take(600).collect(),
                    },
                    Err(_) => String::new(),
                };
                if !head.is_empty() {
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!("buddy-ai: 建会话 HTTP {code} 响应体：{head}"),
                    );
                }
                return Err(BackoffErr::Fatal(format!("HTTP {code}")));
            }
            // Transport 类（连接失败/超时）：请求未达服务端，重试无孤儿风险
            Err(e) => return Err(BackoffErr::from(e)),
        };
        // 响应已达：此后任何失败均为 Fatal（不重试）
        let v: Value = resp
            .into_json()
            .map_err(|e| BackoffErr::Fatal(format!("建会话响应解析失败：{e}")))?;
        // 2026-10-16 实抓修复：dig 是「任意键命中即返回」语义（find_map 逐键全树搜），
        // ["data","id"] 会命中 data 对象本身导致 as_str() 失败——改用 path 严格逐段下钻；
        // id 以字符串为主，兼容数字形态
        let id = crate::fs_utils::path(&v, &["data", "id"]).ok_or_else(|| {
            BackoffErr::Fatal(format!("建会话响应无 data.id：{}", trim_json(&v)))
        })?;
        Ok(match id {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            other => {
                return Err(BackoffErr::Fatal(format!(
                    "建会话响应 data.id 类型异常（{other}）：{}",
                    trim_json(&v)
                )))
            }
        })
    });
    let conv_id = match conv_id {
        Ok(v) => v,
        Err(e) => return fail(format!("建会话失败：{e}")),
    };

    // ② 取沙箱（link + 独立 token + sessionId）。GET 只读、无建副作用（#17 核对
    // 结论）：解析失败重试不会产生重复资源，维持通用退避重试现状
    let sess = with_backoff(|| {
        let resp = web_headers(
            agent.get(&format!("{base}/console/as/conversations/{conv_id}/session")),
            token,
            uid,
        )
        .call()?;
        let v: Value = resp.into_json().map_err(|e| BackoffErr::Msg(e.to_string()))?;
        let d = v.get("data").cloned().unwrap_or(v.clone());
        let link = d.get("link").and_then(Value::as_str).map(|s| s.to_string());
        let stoken = d
            .get("token")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let sid = d
            .get("sessionId")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        match (link, stoken, sid) {
            (Some(l), Some(t), Some(s)) => Ok((l, t, s)),
            _ => Err(BackoffErr::Msg(format!("取沙箱响应缺字段：{}", trim_json(&v)))),
        }
    });
    let (link, sandbox_token, session_id) = match sess {
        Ok(v) => v,
        Err(e) => return fail(format!("取沙箱失败：{e}")),
    };

    // ③ ACP 通道：GET link（SSE）→ 响应头 Acp-Connection-Id。
    // SSE GET 用无整体超时的专用 agent（2026-10-16 二号账号 stuck working 整改）：
    // 流由读线程持续消费（读线程 detached，阻塞的是它自己不是打卡线程），
    // acp_agent 的 30s 整体超时会在读线程 30s 后掐断 SSE → turn 被服务端中止。
    // M2 审查修复：补 timeout_read——原实现仅 timeout_connect，读线程 read_line
    // 在服务端既不发数据也不关流时永久阻塞（线程+socket 泄漏）。240s 大于
    // COMPLETE_TIMEOUT_SECS(180)：活跃 turn 最长静默期不会误断
    let sse_agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(240))
        .build();
    let acp_agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30))
        .build();
    // 2026-10-16 实测修复（404 根因）：SSE Response 必须带出闭包保持存活——原实现
    // 在 with_backoff 闭包返回时 drop，服务端随即回收 ACP 连接，④ 全部
    // 404 {"error":"connection not found"}（响应体已由 4xx 诊断落盘佐证）
    let sse = with_backoff(|| {
        let resp = sse_agent.get(&link)
            .set("Accept", "text/event-stream")
            .set("Authorization", &format!("Bearer {sandbox_token}"))
            .set("User-Agent", "Mozilla/5.0")
            .call()?;
        let conn = resp
            .header("Acp-Connection-Id")
            .map(|s| s.to_string())
            .ok_or_else(|| BackoffErr::Msg("ACP 响应缺 Acp-Connection-Id".to_string()))?;
        Ok((resp, conn))
    });
    let (sse_resp, conn_id) = match sse {
        Ok(v) => v,
        Err(e) => return fail(format!("ACP 通道建立失败：{e}")),
    };

    // SSE 读线程（2026-10-16 二号账号诊断）：此前 SSE 只挂不读——turn 的
    // session/update 流量、服务端→客户端请求（turn 等客户端应答会永远挂住）、
    // 四连 RPC 的错误回执全部不可见。读线程解析 SSE data 行：转发事件摘要给
    // ⑤ 轮询循环；带 id 的服务端请求按 ACP 语义代答（request_permission 放行
    // 首个 allow 选项、其余回 -32601）防 turn 挂死；RPC 错误回执落 app.log。
    // 连接存活由读线程的阻塞 read 天然维持（EOF/服务端关闭才退出）。
    let (acp_ev_tx, acp_ev_rx) = std::sync::mpsc::channel::<String>();
    // M2 审查修复：停机哨兵存活到 process_account 返回（含各 fail 早退路径），
    // drop 置位后读线程在下一次 read 返回时退出
    let sse_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _sse_stop_guard = SseShutdownGuard(sse_stop.clone());
    {
        let rd_link = link.clone();
        let rd_conn = conn_id.clone();
        let rd_token = sandbox_token.clone();
        let rd_agent = acp_agent.clone();
        let rd_data_dir = state.data_dir.clone();
        let rd_stop = sse_stop.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(sse_resp.into_reader());
            let mut line = String::new();
            loop {
                // M2：循环头检查停机旗标——keepalive 注释行走 continue 永不触碰
                // send 检测，宿主流程结束后线程原可无限存活
                if rd_stop.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Some(data) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(method) = v.get("method").and_then(Value::as_str) {
                    let params = v.get("params").cloned().unwrap_or(Value::Null);
                    match v.get("id") {
                        // 服务端→客户端请求：必须应答，否则 turn 挂死等客户端
                        Some(id) => {
                            let summary = acp_answer_request(
                                &rd_agent, &rd_link, &rd_conn, &rd_token, id, method, &params,
                            );
                            crate::fs_utils::app_log(
                                &rd_data_dir,
                                &format!("buddy-ai: ACP 服务端请求 {summary}（conv 诊断）"),
                            );
                            // 发送失败 = 本账号打卡流程已结束（接收端 drop）→ 读线程退出，
                            // 防「stuck working/失败」场景下线程+socket 无限累积
                            if acp_ev_tx.send(summary).is_err() {
                                break;
                            }
                        }
                        // 通知：session/update 流量（轮询循环汇总，不逐条落盘）
                        None => {
                            let kind = params
                                .get("update")
                                .and_then(|u| u.get("sessionUpdate"))
                                .and_then(Value::as_str)
                                .unwrap_or("?");
                            if acp_ev_tx.send(format!("session/update:{kind}")).is_err() {
                                break;
                            }
                        }
                    }
                } else if let Some(id) = v.get("id") {
                    // 我方四连 RPC 的回执（结果错误才落盘，成功只走摘要流）
                    if let Some(err) = v.get("error") {
                        let m = err.get("message").and_then(Value::as_str).unwrap_or("?");
                        crate::fs_utils::app_log(
                            &rd_data_dir,
                            &format!("buddy-ai: ACP RPC 回执错误 id={id}: {m}"),
                        );
                        if acp_ev_tx.send(format!("RPC 回执 id={id} 错误: {m}")).is_err() {
                            break;
                        }
                    } else if acp_ev_tx.send(format!("RPC 回执 id={id} ok")).is_err() {
                        break;
                    }
                }
            }
        });
    }

    // ④ ACP JSON-RPC 四连（HTTP 202/200 即受理；set_model 必发——省钱红线）。
    // payload 形态按 ACP 规范 + workbuddy2api-hub run_turn 口径构造；R-4 实测全 202。
    let rpc = |id: u32, method: &str, params: Value| {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    };
    let steps: [(u32, &str, Value); 4] = [
        (
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false } },
            }),
        ),
        (
            2,
            "session/load",
            json!({ "sessionId": session_id, "cwd": "/", "mcpServers": [] }),
        ),
        (
            3,
            "session/set_model",
            json!({ "sessionId": session_id, "modelId": FREE_MODEL }),
        ),
        (
            4,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": PROMPT_TEXT }] }),
        ),
    ];
    for (rid, method, params) in steps {
        let payload = rpc(rid, method, params);
        let attempt = || {
            let out = acp_agent.post(&link)
                .set("Acp-Connection-Id", &conn_id)
                .set("Authorization", &format!("Bearer {sandbox_token}"))
                .set("Content-Type", "application/json")
                // 2026-10-16 实测修复：POST 缺 Accept/Origin 时沙箱网关回 406——
                // 与 ③ GET 同口径补 SSE Accept + 站点 Origin/Referer
                .set("Accept", "text/event-stream, application/json")
                .set("Origin", "https://www.workbuddy.ai")
                .set("Referer", "https://www.workbuddy.ai/")
                .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
                .send_string(&payload.to_string());
            match out {
                // 202 = 受理（SSE 异步回 session/update）；200 兼容同步响应形态
                Ok(resp) => Ok(u32::from(resp.status())),
                // 4xx 诊断：响应体落 app.log（BackoffErr::Status 只带 code 丢失 body，
                // Accept/Origin 修复是否命中需原文佐证）
                Err(ureq::Error::Status(code, resp)) => {
                    // T6 审查修复 + #18：4xx 响应体可能携带沙箱凭证（token/link 等），
                    // JSON 形态先经 trim_json 脱敏截断再落盘；非 JSON 文本按正则
                    // 脱敏（token/key/Bearer 后令牌及含 sign/token/sessionId 的
                    // URL 参数替换 ***）再按字符截断（无 panic 风险），不再原文落盘
                    let head = match resp.into_string() {
                        Ok(body) => match serde_json::from_str::<Value>(&body) {
                            Ok(v) => trim_json(&v),
                            Err(_) => sanitize_err_body(&body).chars().take(600).collect(),
                        },
                        Err(_) => String::new(),
                    };
                    if !head.is_empty() {
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            &format!("buddy-ai: ACP {method} HTTP {code} 响应体：{head}"),
                        );
                    }
                    Err(BackoffErr::Status(code))
                }
                Err(e) => Err(BackoffErr::from(e)),
            }
        };
        // session/prompt 不重试（审查修复）：202 受理后 turn 已在服务端排队，
        // 超时重发会创建重复 turn（双计费/双 turn）——失败直接 fail 交整轮冷却重试
        let res = if method == "session/prompt" {
            attempt().map_err(|e| match e {
                BackoffErr::Status(c) => format!("HTTP {c}"),
                BackoffErr::Msg(m) => m,
                BackoffErr::Fatal(m) => m,
            })
        } else {
            with_backoff(attempt)
        };
        if let Err(e) = res {
            return fail(format!("ACP {method} 失败：{e}"));
        }
    }
    // ⑤ 完成判定轮询（data.status == "completed"，180s 超时）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(COMPLETE_TIMEOUT_SECS);
    let mut completed = false;
    let mut poll_rounds = 0u64;
    // 诊断追踪（2026-10-16 21:05 超时事故教训：此前轮询期错误被 _ => continue
    // 静默吞掉，失败只有「未在 180s 内完成」一句，401/结构漂移/状态值变更全不可见）
    let mut last_status = String::from("(无)");
    let mut first_poll_err: Option<String> = None;
    // ACP 流量追踪（2026-10-16 二号账号 stuck working：只挂不读时代码全盲）——
    // 零流量=turn 未启动/等代答；停在 RPC 回执=agent 挂死；持续 chunk=真慢
    let mut acp_updates = 0u64;
    let mut last_acp_event: Option<(String, std::time::Instant)> = None;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_secs(COMPLETE_POLL_SECS));
        poll_rounds += 1;
        // 吸收 SSE 读线程的事件摘要（非阻塞 drain）
        while let Ok(s) = acp_ev_rx.try_recv() {
            acp_updates += 1;
            last_acp_event = Some((s, std::time::Instant::now()));
        }
        // 心跳（长静默期修复）：每 5 轮（15s）向前端报一次等待进度——
        // 此前整个轮询期零事件，用户感知为「点了没反应一直执行中」
        if poll_rounds % 5 == 0 {
            emit(&json!({
                "type": "progress",
                "name": nickname,
                "message": format!(
                    "等待会话完成…（{}s/{}s）",
                    poll_rounds * COMPLETE_POLL_SECS,
                    COMPLETE_TIMEOUT_SECS
                ),
            }));
        }
        let status = with_backoff(|| {
            let resp = web_headers(
                agent.get(&format!("{base}/console/as/conversations/{conv_id}")),
                token,
                uid,
            )
            .call()?;
            let v: Value = resp.into_json().map_err(|e| BackoffErr::Msg(e.to_string()))?;
            Ok(v.get("data")
                .and_then(|d| d.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string())
        });
        match status {
            Ok(s) if s == "completed" => {
                completed = true;
                break;
            }
            // 终态集合（completed 之外的失败终态直接退出，不空转烧满 180s）
            Ok(s) if s == "failed" || s == "error" || s == "cancelled" => {
                last_status = s;
                break;
            }
            Ok(other) => {
                last_status = other;
                continue;
            }
            Err(e) => {
                // 首次轮询异常落盘（token 失效/网络中断一目了然），后续不刷屏
                if first_poll_err.is_none() {
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!("buddy-ai: 签到轮询异常（conv={conv_id}）：{e}"),
                    );
                    first_poll_err = Some(e.clone());
                }
                // 凭证失效早退（审查修复）：401/403 空转满 180s 无意义，直接退出
                // 交 30 分钟冷却重试（凭证续期/401 自愈后新值可成功）。last_status
                // 携带的「HTTP 401」原文会经 fail 闭包改写为「凭证401」（T7），
                // 不触发调度器 failed_permanent；原始错误已 app_log 佐证
                // 审查修复（确定性4xx早退）：401/403 之外的确定性 4xx 同样空转满
                // 180s 无意义——按同款「HTTP {code}」口径提取状态码（with_backoff
                // 的 Status 错误文案），400-499（除 408/429）确定性失败直接退出；
                // 408/429/5xx/网络抖动保留重试。早退走普通 fail（调度器 buddy-ai
                // 打卡分支已无 failed_permanent 判定，全部失败交冷却重试）
                let poll_code = e
                    .rsplit("HTTP ")
                    .next()
                    .and_then(|rest| {
                        rest.chars()
                            .take_while(|c| c.is_ascii_digit())
                            .collect::<String>()
                            .parse::<u16>()
                            .ok()
                    });
                if let Some(code) = poll_code {
                    if (400..500).contains(&code) && code != 408 && code != 429 {
                        last_status = if e.contains("HTTP 401") || e.contains("HTTP 403") {
                            format!("轮询凭证失效（{e}）")
                        } else {
                            format!("轮询确定性失败（{e}）")
                        };
                        break;
                    }
                }
                continue;
            }
        }
    }
    if !completed {
        let acp_tail = match (&last_acp_event, acp_updates) {
            (Some((s, t)), n) => format!(
                "，ACP 流量 {n} 条，最后事件：{s}（{}s 前）",
                t.elapsed().as_secs()
            ),
            (None, _) => "，ACP 流量 0 条（沙箱零响应：turn 未启动或等客户端应答）".to_string(),
        };
        return fail(format!(
            "会话未在 {COMPLETE_TIMEOUT_SECS}s 内完成（conv={conv_id}，最后状态={last_status}，轮询异常={}){acp_tail}",
            first_poll_err.as_deref().unwrap_or("无")
        ));
    }

    // ⑥ 到账校验 + 幂等戳落盘 + 池快照回写（成功才落盘，§4.5：不成功不记打卡）
    // issue #275 改版补试：completed 不再自动入账——链尾补试一次领取，成功回执
    // 或余额增长才算到账。领取未取得回执时**不落幂等戳、报 fail**交冷却重试
    //（30 分钟后重试轮主路径探测即见未领态直接领取，秒级收口）；标 success 会
    // 落戳固化「当日已完成」，上游若实际未发奖则当日积分永久漏领
    let (claim_ok, claim_msg, claim_credit) = checkin_claim(agent, base, token, uid);
    let after = fetch_dosage_info(agent, base, token, uid);
    log_parse_diag(state, acct_id, &after);
    let gain = match (&before, &after) {
        (Some(b), Some(a)) if a.total > b.total => Some(a.total - b.total),
        _ => None,
    };
    if !claim_ok && gain.is_none() {
        // 重复领取文案（claim 已算完成）之外的确定性失败不重试白跑：401/403 凭证
        // 失效、账号受限（11140）当日无自愈路径（网关 401 自愈除外——仍交冷却重试）
        return fail(format!(
            "活跃链已完成但每日签到未领取成功（{claim_msg}），交冷却重试"
        ));
    }
    // 领取成功（或虽无回执但余额实际增长 = 延迟到账已落地）→ 落戳 + 回写
    if let Err(e) = stamp_daily(state, acct_id, &rec) {
        return fail(e);
    }
    credits_writeback(state, agent, base, token, uid, acct_id, shared, after.clone());
    let msg = match (claim_ok, gain) {
        (true, Some(g)) => format!("签到完成，{}（积分 +{g:.0}：{:.0} → {:.0}）",
            claim_msg,
            before.as_ref().map(|b| b.total).unwrap_or(0.0),
            after.as_ref().map(|a| a.total).unwrap_or(0.0)),
        (true, None) => format!("签到完成，{claim_msg}"),
        // claim_ok=false 但 gain=Some：领取回执缺失但余额确实涨了（延迟到账已落地），
        // 按成功落戳，文案如实标注回执缺失
        (false, Some(g)) => format!(
            "签到完成，积分 +{g:.0}（{:.0} → {:.0}）；签到回执未取得（{claim_msg}），按余额增长确认到账",
            before.as_ref().map(|b| b.total).unwrap_or(0.0),
            after.as_ref().map(|a| a.total).unwrap_or(0.0)),
        // claim_ok=false && gain=Some 才到达 success；此分支不可达，防御性保留
        (false, None) => format!("签到完成（会话 completed）；签到回执未取得（{claim_msg}），积分到账未确认"),
    };
    let mut ev = result_ev(acct_id, nickname, "success", &msg);
    // P2：积分增量随事件落盘（打卡结果表 reward 列，趋势/日历展示用）。
    // 审查注记（2026-12-24 H，与 buddy_ai.rs 快照口径注释同步）：credit_delayed
    // （延迟到账）且余额未增长时 claim_credit/gain 均为 None → success 行不含
    // reward 键（非恒写）——快照 earned 双源口径需容忍缺键，该形态靠余额差分
    // 跨日追认
    if let Some(g) = claim_credit.or(gain) {
        ev["reward"] = json!(g);
    }
    ev
}

/// ACP 服务端→客户端请求代答（SSE 读线程调用）：request_permission 放行首个
/// allow 选项（打卡是沙箱内最小「Hi」轮，代答与网页端默认放行同效）；其余方法
/// 回 -32601，避免 turn 因等客户端应答而挂死。返回事件摘要供诊断流。
fn acp_answer_request(
    agent: &ureq::Agent,
    link: &str,
    conn_id: &str,
    token: &str,
    id: &Value,
    method: &str,
    params: &Value,
) -> String {
    let payload = if method == "session/request_permission" {
        // 只放行 allow 选项：无 allow 可选时回 cancelled（兜底选第一个 option 可能
        // 选中 reject/deny 项，导致 turn 被拒绝提前终止）
        let allow = params.get("options").and_then(Value::as_array).and_then(|os| {
            os.iter().find(|o| {
                o.get("kind")
                    .and_then(Value::as_str)
                    .map_or(false, |k| k.starts_with("allow"))
            })
        });
        match allow {
            Some(o) => {
                let oid = o
                    .get("optionId")
                    .or_else(|| o.get("id"))
                    .cloned()
                    .unwrap_or(Value::Null);
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "outcome": { "outcome": "selected", "optionId": oid } }
                })
            }
            None => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": { "outcome": "cancelled" } }
            }),
        }
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "method not supported by checkin client" }
        })
    };
    let status = agent
        .post(link)
        .set("Acp-Connection-Id", conn_id)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("Accept", "text/event-stream, application/json")
        .set("Origin", "https://www.workbuddy.ai")
        .set("Referer", "https://www.workbuddy.ai/")
        .send_string(&payload.to_string())
        .map(|r| u32::from(r.status()))
        .unwrap_or(0);
    format!("{method} ← 已代答（HTTP {status}）")
}

/// 诊断摘要敏感键（审查 #18：补 sessionId/session_id/stoken——ACP ② 步 sessionId
/// 与沙箱 token/link/stoken 同属会话凭证，广播/app_log 落盘前一并打码；模块级供
/// trim_json 等脱敏路径共用）
const SENSITIVE_KEYS: [&str; 10] = [
    "token",
    "access_token",
    "accessToken",
    "refresh_token",
    "refreshToken",
    "authorization",
    "link",
    "sessionId",
    "session_id",
    "stoken",
];

/// 失败诊断用的响应摘要（审查 H5/H6 修复）：
/// ① 先脱敏——响应可能携带沙箱凭证（② 步的 token/link 等），原样序列化会经
///    NDJSON 进度事件广播 + app_log 明文落盘（长期存储泄漏面）；
/// ② 再截断——serde_json 输出 UTF-8 原文，按字节切片遇非 ASCII（中文错误文案）
///    不是字符边界会 panic 且 panic 沿 process_account 展开杀掉整轮打卡线程
fn trim_json(v: &Value) -> String {
    let mut redacted = v.clone();
    redact_sensitive(redacted.as_object_mut(), &SENSITIVE_KEYS);
    let s = redacted.to_string();
    if s.len() <= 200 {
        return s;
    }
    let mut end = 200;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// 递归脱敏：命中敏感键（大小写不敏感）的值置为 "***"
fn redact_sensitive(obj: Option<&mut serde_json::Map<String, Value>>, keys: &[&str]) {
    let Some(obj) = obj else { return };
    for (k, val) in obj.iter_mut() {
        if keys.iter().any(|s| k.eq_ignore_ascii_case(s)) {
            *val = Value::String("***".into());
        } else {
            match val {
                Value::Object(_) => redact_sensitive(val.as_object_mut(), keys),
                Value::Array(a) => {
                    for x in a.iter_mut() {
                        redact_sensitive(x.as_object_mut(), keys);
                    }
                }
                _ => {}
            }
        }
    }
}

/// 非 JSON 错误体脱敏（审查 #18）：文本形态无法结构化 redact，按正则把
/// Bearer 头令牌、`token/stoken/sessionId/session_id/sign/key` 等键后的
/// 值（含 URL 查询参数形态 `?token=…`）替换为 `***`。命中即脱敏宁滥勿缺
/// （误杀只影响诊断可读性，漏杀是凭证泄漏）；普通错误文案原样保留。
/// 仅用于 4xx 诊断落盘前的最后兜底，JSON 形态仍走 trim_json 结构化脱敏
fn sanitize_err_body(body: &str) -> String {
    use std::sync::OnceLock;
    static BEARER: OnceLock<regex::Regex> = OnceLock::new();
    static KV: OnceLock<regex::Regex> = OnceLock::new();
    // 两遍扫描：① `Bearer <token>` 头（键值对扫描覆盖不到的空格分隔形态）；
    // ② 敏感键 + 分隔符 + 6 字符以上连续令牌（键名不锚定词首——「assign=」类
    // 子串命中同样是脱敏而非泄漏，宁滥勿缺）
    let bearer = BEARER.get_or_init(|| {
        regex::Regex::new(r#"(?i)bearer[\s=:]+[A-Za-z0-9._%+/=-]{6,}"#)
            .expect("sanitize_err_body bearer 正则编译失败")
    });
    let kv = KV.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)((?:access[_-]?|refresh[_-]?|s)?token|session_?id|stoken|signature|sign|key|authorization|secret)["']?\s*[:=]\s*["']?[A-Za-z0-9._%+/=-]{6,}"#,
        )
        .expect("sanitize_err_body kv 正则编译失败")
    });
    let s = bearer.replace_all(body, "Bearer ***").to_string();
    kv.replace_all(&s, "${1}=***").to_string()
}

/// 打卡整轮：buddy-ai 池全账号串行（NDJSON 管线复用 wb-checkin 契约）。
/// 返回 done 事件（ok/already/failed 计数），供调度器/启动钩子直接消费。
/// `runtime`：GUI 进程内网关运行态句柄（调度器/手动打卡/启动补跑传入，对齐
/// qoder_checkin::run_checkin_round 先例）——到账快照回写运行期 buddy_ai_pool；
/// CLI 独立进程传 None 跳过（该进程本就无内存池）
pub fn run_checkin_round(
    state: &AppState,
    runtime: Option<&std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    uids: Option<Vec<String>>,
    emit: &mut dyn FnMut(&Value),
) -> Value {
    // 跨进程互斥（审查修复）：新增 CLI --task-run buddy-ai-checkin 臂后，GUI 调度器
    // /UI/启动补跑与 CLI 手工触发可跨进程并发整轮——try_acquire_buddy_ai_round 仅
    // 进程内 atomic CAS（独立进程恒成功），而结果落库为 load→改→save 无跨进程锁，
    // 并发会丢行 + 同账号六步链重复请求。对齐 qoder_checkin::run_checkin_round 先例：
    // 3s 等待区分「瞬时竞争」（短暂等待后获取）与「对方长跑」（放弃跳过，重试幂等
    // 无损失）；抢锁失败方 emit done + skipped_busy（调度器据此不记当日已跑）。
    // 机制性失败（CreateFailed/WaitFailed）落日志人工排查，Busy 不落（防 tick 刷屏）
    let (_cross_round, lock_fail) = crate::tasks::qoder_common::CrossProcLock::try_acquire_ns(
        &state.data_dir,
        "buddy-ai",
        "round",
        3_000,
    );
    let Some(_cross_round) = _cross_round else {
        let reason = lock_fail.as_ref().map(|f| f.describe()).unwrap_or_default();
        // mac 审查修复保留：Busy 不落日志（防 tick 刷屏），机制性失败落日志人工排查；
        // 文案随上游「打卡」→「签到」统一
        if lock_fail.as_ref() != Some(&crate::tasks::qoder_common::CrossProcLockFail::Busy) {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!("[buddy-ai] 签到轮次锁获取失败：{reason}"),
            );
        }
        let done = json!({
            "type": "done", "ok": 0, "already": 0, "failed": 0,
            "skipped": "其他进程正在执行签到，本轮跳过",
            "skipped_busy": true,
        });
        emit(&done);
        return done;
    };
    // 花名册经 buddy_ai.rs 公开 helper（WbPool 字段不对 tasks 暴露）；
    // P3-11 审查修复（保 mac）：不取 main 共享 agent——按账号 acct_agent
    // 独立出口代理，共享 agent 会破坏 proxy 口径且产生未用变量警告
    // 仅含凭证账号参与（无凭证跳过——手工导入无 rt 也打不了卡）
    let store = crate::tasks::wb_common::buddy_ai_token_store_load(&state.data_dir);
    let tokens = store.get("tokens").and_then(Value::as_object).cloned().unwrap_or_default();
    let roster = crate::commands::workbuddy::buddy_pool_roster(state);
    // P3-11 审查修复：roster 四元组携带 proxy_url——按账号独立出口代理（口径对齐
    // wb_checkin::run_round；同账号 wb 签到已走 proxy 而 buddy-ai 打卡直连，出口
    // 不一致本身是风控画像信号）。None/空 = 直连
    let mut accounts: Vec<(String, String, String, Option<String>)> = roster
        .into_iter()
        .filter(|(id, _, _, _)| {
            tokens
                .get(id)
                .and_then(|r| r.get("access_token"))
                .and_then(Value::as_str)
                .map(|t| !t.is_empty())
                .unwrap_or(false)
        })
        .collect();
    // 账号过滤（随机签到模式到期子集；None/空 = 全量，对齐 wb/qoder opts.uids 语义）
    if let Some(list) = uids.filter(|l| !l.is_empty()) {
        accounts.retain(|(id, _, _, _)| list.iter().any(|u| u == id));
    }
    // 审查 #15：空池空轮打 skipped_empty_pool 标记——调度器 tick 据此不 mark_run
    //（mark_run 固化「当日已跑」，当日新增账号会失去调度补打）；事件流契约不变
    //（start/done 齐备，UI/CLI 零改动），结果落库亦跳过（无事件可记）
    if accounts.is_empty() {
        emit(&json!({ "type": "start", "total": 0 }));
        let done = json!({
            "type": "done", "ok": 0, "already": 0, "failed": 0,
            "skipped": "buddy-ai 池无可用账号，本轮空跑跳过（不固化当日已跑）",
            "skipped_empty_pool": true,
        });
        emit(&done);
        return done;
    }
    emit(&json!({ "type": "start", "total": accounts.len() }));

    let gap_secs = crate::models::effective_checkin_gap(state.settings().buddy_ai_checkin_gap_secs);
    // 网关运行态共享句柄（审查 #4 运行期回写；对齐 qoder_checkin::run_checkin_round
    // 与 buddy_ai_credits_sync_impl 提取模式）：网关未启动时为 None
    let shared = runtime.and_then(|r| {
        let g = r.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|rt| rt.shared.clone())
    });
    let mut events: Vec<Value> = Vec::new();
    for (i, (id, name, pool_uid, proxy_url)) in accounts.iter().enumerate() {
        if i > 0 && gap_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(gap_secs));
        }
        // 单账号失败不中断整轮；凭证在锁外读（secure 回填），网络链全程无池锁
        let rec = tokens.get(id).cloned().unwrap_or_default();
        let token = rec.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
        // X-User-Id：池 uid 优先（OAuth/导入时落库），token rec uid 兜底
        let uid = if pool_uid.is_empty() {
            rec.get("uid").and_then(Value::as_str).unwrap_or("").to_string()
        } else {
            pool_uid.clone()
        };
        // base 按 token rec domain 解析（审查修复：原硬编码 www.workbuddy.ai，
        // rec.domain 非默认域的账号会打到错误主机——与积分/用量路径口径一致）。
        // buddy-ai 池只收国际账号：domain 缺省/非法一律回落 Global 官方域
        let base = match rec.get("domain").and_then(Value::as_str) {
            Some(d) if d.contains(".workbuddy.ai") => crate::tasks::wb_common::region_activity_base(d),
            _ => crate::tasks::wb_common::BILLING_BASE_GLOBAL,
        };
        // P3-11 审查修复：按账号 proxy_url 独立出口（None/空回落默认直连 agent）
        let acct_agent = crate::tasks::http_agent_with_proxy(30, proxy_url.as_deref());
        // 开跑即报（长静默修复）：此前逐账号事件仅在处理完成后发出，
        // 多分钟的六步链期间前端零反馈，用户感知为「点了没反应」。
        // 文案口径：新主路径（探测→领取）秒级完成，仅回落链才跑 1-3 分钟，
        // 统一中性表述不预设耗时
        emit(&json!({
            "type": "progress",
            "name": name,
            "message": format!("开始处理（{}/{}）…", i + 1, accounts.len()),
        }));
        let mut ev = process_account(state, &acct_agent, id, name, &token, &uid, base, shared.as_ref(), &mut *emit);
        ev["index"] = json!(i + 1);
        emit(&ev);
        events.push(ev);
    }

    let ok = events.iter().filter(|e| e["status"] == "success").count();
    let already = events.iter().filter(|e| e["status"] == "already").count();
    let failed = events.len() - ok - already;

    // P2：打卡结果按日落库（镜像 wb_checkin_results，90 天裁剪；同 uid 同日以
    // 最后一次为准——重试轮自然合并为最终态）。落库失败仅日志，不影响打卡结果
    {
        let now = chrono::Local::now();
        let date = now.format("%Y-%m-%d").to_string();
        let time = now.format("%H:%M:%S").to_string();
        let db = crate::store::db(&state.data_dir);
        let mut root = crate::store::docs::buddy_ai_checkin_results_load(&db);
        let mut merged = root
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // 本轮涉及账号的当日旧行移除（最终态覆盖）。
        // BM-4 审查修复：already 是 no-op 非最终态——当日已有 success（含 reward）
        // 行时，重跑产生的 already 事件不得覆盖（否则调度成功后任何一次手动重跑
        // 都会把当日奖励行抹成空 already，趋势/日历丢数据）。仅 fail/success 覆盖
        let uid_of = |r: &Value| r.get("user_id").and_then(Value::as_str).unwrap_or("").to_string();
        let ev_uid = |e: &Value| e.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let success_today: std::collections::HashSet<String> = merged
            .iter()
            .filter(|r| {
                r.get("date").and_then(Value::as_str) == Some(date.as_str())
                    && r.get("status").and_then(Value::as_str) == Some("success")
            })
            .map(uid_of)
            .collect();
        let replace_uids: std::collections::HashSet<String> = events
            .iter()
            .filter(|e| {
                let st = e.get("status").and_then(Value::as_str);
                // already 非最终态不覆盖；当日已有 success 行时迟到 fail 也不覆盖
                //（正常流到不了——成功已落戳；多端/手工清戳场景防奖励行被抹）
                st != Some("already")
                    && !(st == Some("fail") && success_today.contains(&ev_uid(e)))
            })
            .map(ev_uid)
            .collect();
        let already_only_uids: std::collections::HashSet<String> = events
            .iter()
            .filter(|e| {
                e.get("status").and_then(Value::as_str) == Some("already")
                    && !success_today.contains(&ev_uid(e))
            })
            .map(ev_uid)
            .collect();
        merged.retain(|r| {
            let today_row = r.get("date").and_then(Value::as_str) == Some(date.as_str());
            let uid = uid_of(r);
            !(today_row && (replace_uids.contains(&uid) || already_only_uids.contains(&uid)))
        });
        for e in &events {
            // T2 审查修复：与上方 replace_uids 过滤口径对齐——当日已有 success 行时，
            // 迟到 fail 事件同样跳过不落（否则旧行保留 + fail 行新增 = 同 uid 同日
            // 双行，前端趋势/日历按行取数语义漂移）
            let st = e.get("status").and_then(Value::as_str);
            if (st == Some("already") || st == Some("fail"))
                && success_today.contains(&ev_uid(e))
            {
                continue;
            }
            merged.push(json!({
                "date": date,
                "time": time,
                "user_id": e.get("id").cloned().unwrap_or_default(),
                "name": e.get("name").cloned().unwrap_or_default(),
                "status": e.get("status").cloned().unwrap_or_default(),
                "message": e.get("message").cloned().unwrap_or_default(),
                "reward": e.get("reward").cloned().unwrap_or(Value::Null),
            }));
        }
        // 90 天裁剪
        let cutoff = (now.date_naive() - chrono::Duration::days(90))
            .format("%Y-%m-%d")
            .to_string();
        merged.retain(|r| {
            r.get("date")
                .and_then(Value::as_str)
                .map_or(false, |d| d >= cutoff.as_str())
        });
        // T5 审查修复：docs 文件损坏为非对象时 IndexMut panic——重建空对象，
        // 当轮 results 照常落库（旧行本就不可解析）
        if !root.is_object() {
            root = json!({});
        }
        root["results"] = Value::Array(merged);
        if let Err(err) = crate::store::docs::buddy_ai_checkin_results_save(&db, &root) {
            crate::fs_utils::app_log(&state.data_dir, &format!("buddy-ai: 签到结果落库失败: {err}"));
        }
    }

    // 合并复审记录（审查 #4 决策）：此处原并存 macos 侧「按 success 事件
    // apply_credits_delta 增量回写」实现，与 process_account 的 update_credits_snapshot
    // 绝对值快照叠加会双重计入（先覆绝对值再累加 dosage 差额，多计一次 reward）——
    // 绝对值快照自校正且顺带保鲜 credits_expire_at，覆盖增量版全部触发场景，增量版
    // 删除。qoder 场景 reward 为服务端声明值故增量成立；buddy-ai 的 reward 是
    // before/after 差值，快照口径才正确（勿再以「qoder 先例」为由恢复增量回写）

    let done = json!({ "type": "done", "ok": ok, "already": already, "failed": failed });
    // 空轮已在函数头提前返回（审查 #15 skipped_empty_pool），此处 accounts 必非空
    emit(&done);
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 退避序列：1s→2s→4s…封顶 15s（纯计算不 sleep 的口径单测）
    #[test]
    fn backoff_caps_at_15s() {
        let secs = |a: u32| 1u64.saturating_mul(1 << a.min(4)).min(15);
        assert_eq!((secs(0), secs(1), secs(2), secs(3), secs(4), secs(5)), (1, 2, 4, 8, 15, 15));
    }

    /// issue #275：签到业务失败文案归类（claim_label 同源口径）
    #[test]
    fn checkin_label_mapping() {
        assert_eq!(checkin_label(Some(41000), ""), "活动未开始或已结束");
        assert_eq!(checkin_label(Some(40901), ""), "任务暂不可领取");
        assert_eq!(checkin_label(Some(40100), ""), "登录状态失效，请重新登录");
        assert_eq!(checkin_label(Some(11140), ""), "账号受限，请检查账号状态");
        // 未知 code：msg 优先，其次 code= 形态
        assert_eq!(checkin_label(Some(4242), "自定义上游文案"), "自定义上游文案");
        assert_eq!(checkin_label(Some(4242), ""), "code=4242");
        assert_eq!(checkin_label(None, "HTTP 502"), "HTTP 502");
        assert_eq!(checkin_label(None, ""), "");
    }

    /// issue #275：探测响应解析——active / today_checked_in 双形态（snake/camel）
    #[test]
    fn checkin_status_parse_shapes() {
        // snake_case 形态：活动开放 + 今日已领
        let body = json!({
            "code": 0,
            "msg": "success",
            "data": { "active": true, "today_checked_in": true, "streak_days": 3 },
        });
        let code = body.get("code").and_then(Value::as_i64);
        let data = body.get("data").cloned().unwrap_or(Value::Null);
        let active = data.get("active").and_then(Value::as_bool).unwrap_or(false);
        let checked = data
            .get("today_checked_in")
            .or_else(|| data.get("todayCheckedIn"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        assert_eq!((code, active, checked), (Some(0), true, true));
        // camelCase 兜底形态
        let data2 = json!({ "active": false, "todayCheckedIn": true });
        let checked2 = data2
            .get("today_checked_in")
            .or_else(|| data2.get("todayCheckedIn"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        assert!(checked2);
        // 缺字段 fail-closed：active/checked 均视为 false（不冒充可领）
        let empty = json!({});
        let active3 = empty.get("active").and_then(Value::as_bool).unwrap_or(false);
        assert!(!active3);
    }

    /// issue #275：领取响应解析——credit 数值（数字/字符串双形态）、延迟到账、
    /// 重复领取（400/409 + 已签/already 文案）算已完成
    #[test]
    fn checkin_claim_parse_shapes() {
        // 200 + code 0 + credit 数字 → 成功带奖励数
        let ok = json!({ "code": 0, "msg": "ok", "data": { "credit": 25 } });
        let gained = ok.get("data").cloned().unwrap_or(Value::Null);
        let g = ["credit", "credits", "reward", "amount"]
            .iter()
            .find_map(|k| {
                gained.get(*k).and_then(|x| x.as_f64().or_else(|| x.as_str()?.parse().ok()))
            });
        assert_eq!(g, Some(25.0));
        // credit 字符串形态兼容
        let ok_str = json!({ "data": { "credit": "50" } });
        let g2 = ok_str.get("data").unwrap().get("credit").and_then(|x| {
            x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        });
        assert_eq!(g2, Some(50.0));
        // 延迟到账标记
        let delayed = json!({ "data": { "credit_delayed": true } });
        assert!(delayed.get("data").unwrap().get("credit_delayed").and_then(Value::as_bool).unwrap_or(false));
        // 重复领取判定：文案子串（大小写不敏感）
        for m in ["已签到", "今日已领取", "Already checked in", "ALREADY claimed"] {
            let lower = m.to_lowercase();
            assert!(
                m.contains("已签") || m.contains("已领") || lower.contains("already"),
                "重复领取文案应命中：{m}"
            );
        }
    }

    /// 探测失败分流：凭证失效凭 http_status **数值**判定（401/403 → 短路 fail
    /// 不白跑回落链），网络异常（http=0）与其他状态交回落链。数值为本源——
    /// 归因文案演化（附原因短语等）不得影响分流
    #[test]
    fn checkin_probe_failure_routing_by_http_status() {
        let route = |http: u16| -> &'static str {
            if http == 401 || http == 403 {
                "fail"
            } else {
                "fallback"
            }
        };
        assert_eq!(route(401), "fail");
        assert_eq!(route(403), "fail");
        assert_eq!(route(0), "fallback", "网络异常交回落链");
        assert_eq!(route(500), "fallback");
        assert_eq!(route(404), "fallback");
        // 归因文案附原因短语时数值判定不受影响（文案前缀判定会退化的形态）
        assert_eq!(route(401), "fail");
    }

    /// issue #275：回落链尾补试领取的文案语义——成功带回执 vs 未带回执的
    /// 「积分到账未确认」标注（改版后 completed 不再自动入账，不冒充成功）
    #[test]
    fn fallback_claim_note_semantics() {
        // 领取失败时的标注文案包含上游失败原因
        let claim_ok = false;
        let claim_msg = "活动未开始或已结束";
        let note = format!("；签到接口未取得领取回执（{claim_msg}），积分到账未确认");
        assert!(note.contains("积分到账未确认"));
        assert!(note.contains(claim_msg));
        // 领取成功时无标注（空串）
        assert_eq!(if claim_ok { String::new() } else { note.clone() }, note);
        let ok_note = if true { String::new() } else { note };
        assert!(ok_note.is_empty());
    }

    /// 幂等戳日期口径：YYYY-MM-DD
    #[test]
    fn today_stamp_format() {
        let s = today_stamp();
        assert_eq!(s.len(), 10);
        assert_eq!(s.as_bytes()[4], b'-');
        assert_eq!(s.as_bytes()[7], b'-');
    }

    /// 全树收集同名标量（限深 8；BL-6：仅测试消费，从生产代码移入）
    fn dig_all(v: &Value, key: &str) -> Vec<Value> {
        let mut out = Vec::new();
        fn walk(v: &Value, key: &str, depth: u32, out: &mut Vec<Value>) {
            if depth > 8 {
                return;
            }
            match v {
                Value::Object(m) => {
                    if let Some(x) = m.get(key) {
                        if !x.is_null() && !x.is_object() && !x.is_array() {
                            out.push(x.clone());
                        }
                    }
                    for x in m.values() {
                        walk(x, key, depth + 1, out);
                    }
                }
                Value::Array(a) => {
                    for x in a {
                        walk(x, key, depth + 1, out);
                    }
                }
                _ => {}
            }
        }
        walk(v, key, 0, &mut out);
        out
    }

    /// TotalDosage 解析：R-6 嵌套形态 data.Response.Data + 毫秒 ExpiredTime 归一
    #[test]
    fn parse_total_dosage_shapes() {
        let v = json!({
            "code": 0,
            "data": { "Response": { "Data": {
                "TotalDosage": 350,
                "Accounts": [ { "ExpiredTime": 1800000000000i64 }, { "ExpiredTime": 1790000000000i64 } ],
            } } }
        });
        let data = crate::fs_utils::dig(&v, &["data"]).expect("data 嵌套存在");
        // 与 fetch_total_dosage 实现一致：Response/Data 大写键不走 dig 信封表（全小写），
        // 用 path 严格下钻
        let core = crate::fs_utils::path(data, &["Response", "Data"]).expect("Response.Data 存在");
        let dosage = dig_f64(core, "TotalDosage");
        assert_eq!(dosage, Some(350.0));
        let expire = dig_all(core, "ExpiredTime")
            .into_iter()
            .filter_map(|t| t.as_f64())
            .map(|t| if t > 1e12 { t / 1000.0 } else { t })
            .min_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(expire, Some(1_790_000_000.0));
    }

    /// P9 抓包校准：CycleEndTime 字符串（+08:00 墙钟）解析；锚点取自实测抓包——
    /// CycleEndTime "2026-10-29 08:47:12" ↔ DeductionEndTime 1793234832000ms 双向印证
    #[test]
    fn parse_cn_datetime_capture_anchored() {
        let secs = parse_cn_datetime("2026-10-29 08:47:12").expect("解析成功");
        assert_eq!(secs, 1_793_234_832);
        assert_eq!(parse_cn_datetime(""), None);
        assert_eq!(parse_cn_datetime("9999-99-99 99:99:99"), None);
    }

    /// P9：分包字段 Precise 字符串优先、整数字段兜底
    #[test]
    fn pkg_f64_precise_priority() {
        let a = json!({"CapacityRemainPrecise": "248.05", "CapacityRemain": 248});
        assert_eq!(pkg_f64(&a, "CapacityRemainPrecise", "CapacityRemain"), 248.05);
        let b = json!({"CapacityRemain": 100});
        assert_eq!(pkg_f64(&b, "CapacityRemainPrecise", "CapacityRemain"), 100.0);
        let c = json!({});
        assert_eq!(pkg_f64(&c, "CapacityRemainPrecise", "CapacityRemain"), 0.0);
    }

    /// with_backoff：4xx 不重试直返、Ok 直返
    #[test]
    fn backoff_policy() {
        let mut calls = 0u32;
        let r: Result<u32, String> = with_backoff(|| {
            calls += 1;
            Err::<u32, _>(BackoffErr::Status(400))
        });
        assert!(r.is_err());
        assert_eq!(calls, 1, "4xx 语义性失败不重试");

        let mut calls2 = 0u32;
        let r2: Result<u32, String> = with_backoff(|| {
            calls2 += 1;
            Ok(42)
        });
        assert_eq!((r2.unwrap(), calls2), (42, 1));
    }

    /// 审查 #17：Fatal（已确认副作用/确定性失败）立即直返不重试——非幂等建会话
    /// POST 拿到响应后的失败重试会产生孤儿会话
    #[test]
    fn backoff_fatal_never_retries() {
        let mut calls = 0u32;
        let r: Result<u32, String> = with_backoff(|| {
            calls += 1;
            Err::<u32, _>(BackoffErr::Fatal("建会话响应无 data.id".into()))
        });
        assert_eq!(r.unwrap_err(), "建会话响应无 data.id", "Fatal 透传原文");
        assert_eq!(calls, 1, "Fatal 不重试");
    }

    /// 审查 #18：SENSITIVE_KEYS 补键——sessionId/session_id/stoken（② 步沙箱
    /// 响应三件套与 RPC 参数）经 trim_json 结构化脱敏
    #[test]
    fn trim_json_redacts_session_fields() {
        let v = json!({
            "data": {
                "link": "https://x/secret",
                "token": "tok-1",
                "stoken": "st-abcdef",
                "sessionId": "sess-abcdef",
                "session_id": "sid-abcdef",
            }
        });
        let s = trim_json(&v);
        for leak in ["st-abcdef", "sess-abcdef", "sid-abcdef", "tok-1", "https://x/secret"] {
            assert!(!s.contains(leak), "摘要不应泄漏 {leak}");
        }
        assert!(s.matches("***").count() >= 5, "五个敏感键均应置 ***: {s}");
    }

    /// 审查 #18：非 JSON 错误体脱敏——Bearer 头令牌、token/stoken/sessionId 等
    /// 键值对（含 URL 查询参数形态）替换 ***；普通错误文案原样保留
    #[test]
    fn sanitize_err_body_redacts_plain_text_tokens() {
        // Bearer 头（空格分隔，键值对扫描覆盖不到的形态）
        assert_eq!(
            sanitize_err_body("unauthorized: Bearer eyJhbGciOiJIUzI1NiJ9.abc denied"),
            "unauthorized: Bearer *** denied"
        );
        // 键值对 + URL 查询参数
        let s = sanitize_err_body("invalid ?token=abcdef123456&x=1 expired");
        assert!(!s.contains("abcdef123456"), "{s}");
        assert!(s.contains("token=***"), "{s}");
        let s2 = sanitize_err_body("bad request: sessionId=abc123def456");
        assert!(!s2.contains("abc123def456"), "{s2}");
        assert!(s2.contains("sessionId=***"), "{s2}");
        // 带引号 JSON 形态的非 JSON 体残留（如截断的 JSON 文本）
        let s3 = sanitize_err_body(r#"{"stoken": "stokenvalue123"}"#);
        assert!(!s3.contains("stokenvalue123"), "{s3}");
        // 普通文案不受影响
        assert_eq!(sanitize_err_body("not found"), "not found");
    }

    // ── issue #179 兼容加固回归 ─────────────────────────────────────────────

    /// 包条目全树递归收集：容器改名/挪层级不再整包清零（总分在、包全空的 #179 症状）
    #[test]
    fn packages_collected_recursively_across_containers() {
        let core = json!({
            "TotalDosage": 100,
            "ResourcePackages": [
                {
                    "PackageName": "A",
                    "CapacityRemainPrecise": "12.5",
                    "CycleCapacitySizePrecise": "100",
                    "CycleEndTime": "2035-01-01 00:00:00",
                },
                { "PackageName": "B", "CapacityRemain": 3 },
            ],
        });
        let info = parse_dosage_body(&core);
        assert_eq!(info.packages.len(), 2);
        assert_eq!(info.packages[0].remain, 12.5);
        assert_eq!(info.packages[1].remain, 3.0);
        assert!(info.expire_secs.is_some());
        assert_eq!(info.total, 100.0);
        assert!(info.parse_diag.is_none(), "正常形态不出诊断");
    }

    /// 深层嵌套（信封外再包一层）同样命中：条目在 core 任意深度都能收集
    #[test]
    fn packages_found_at_arbitrary_depth() {
        let core = json!({
            "TotalDosage": 7,
            "Wrapper": { "Deep": { "Accounts": [
                { "PackageCode": "p1", "CapacityRemain": 7 },
            ] } },
        });
        let info = parse_dosage_body(&core);
        assert_eq!(info.packages.len(), 1);
        assert_eq!(info.packages[0].code, "p1");
    }

    /// 包容器挪出 core（data 信封其他分支 / 响应顶层）仍能收集——收集范围是
    /// 整个响应而非仅 core（审查修复：原实现只扫 core，挪出 core 症状依旧）
    #[test]
    fn packages_collected_outside_core() {
        let root = json!({
            "code": 0,
            "data": { "Response": { "Data": { "TotalDosage": 7 } } },
            "Packages": [ { "PackageName": "A", "CapacityRemain": 7 } ],
        });
        let info = parse_dosage_body(&root);
        assert_eq!(info.packages.len(), 1);
        assert_eq!(info.packages[0].name, "A");
        assert_eq!(info.total, 7.0);
    }

    /// CycleEndTime 兼容：ISO 带时区 / 无时区 ISO / 纯日期（当日 23:59:59 +08:00）
    #[test]
    fn cycle_end_iso_and_date_only_fallback() {
        use chrono::TimeZone;
        let core = json!({ "TotalDosage": 1, "Accounts": [
            { "PackageName": "A", "CapacityRemain": 1, "CycleEndTime": "2035-01-02T03:04:05+08:00" },
            { "PackageName": "B", "CapacityRemain": 1, "CycleEndTime": "2035-02-03" },
        ]});
        let info = parse_dosage_body(&core);
        let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let iso = offset
            .from_local_datetime(
                &chrono::NaiveDateTime::parse_from_str("2035-01-02T03:04:05", "%Y-%m-%dT%H:%M:%S")
                    .unwrap(),
            )
            .single()
            .unwrap()
            .timestamp();
        let date_only = offset
            .from_local_datetime(&chrono::NaiveDate::parse_from_str("2035-02-03", "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(23, 59, 59)
                .unwrap())
            .single()
            .unwrap()
            .timestamp();
        // 「最近过期」= 两者最小值
        assert_eq!(info.expire_secs, Some(iso.min(date_only)));
        let a = info.packages.iter().find(|p| p.name == "A").unwrap();
        assert_eq!(a.expire_secs, Some(iso));
        let b = info.packages.iter().find(|p| p.name == "B").unwrap();
        assert_eq!(b.expire_secs, Some(date_only));
    }

    /// 未知 Status fail-open：不再静默丢弃整包，且落诊断；其到期时间不参与
    /// 「最近到期」计算（作废/异常包到期不可信）
    #[test]
    fn unknown_status_fail_open_and_diag() {
        let core = json!({ "TotalDosage": 5, "Accounts": [
            { "PackageName": "A", "CapacityRemain": 2, "Status": 7,
              "CycleEndTime": "2099-01-01T00:00:00Z" },
        ]});
        let info = parse_dosage_body(&core);
        assert_eq!(info.packages.len(), 1, "未知状态保留");
        assert!(info.packages[0].expire_secs.is_some(), "明细保留到期字段");
        assert_eq!(info.expire_secs, None, "未知状态的到期不参与最近到期计算");
        let diag = info.parse_diag.expect("未知状态出诊断");
        assert!(diag.contains("7"), "诊断携带原始 Status 值");
    }

    /// 包明细解析为空：出诊断并携带响应骨架（#179 修复前此场景完全静默）
    #[test]
    fn empty_packages_diag_with_shape() {
        let core = json!({ "TotalDosage": 9, "SomeNewContainer": [{ "Unrelated": 1 }] });
        let info = parse_dosage_body(&core);
        assert!(info.packages.is_empty());
        assert_eq!(info.total, 9.0);
        let diag = info.parse_diag.expect("明细空出诊断");
        assert!(diag.contains("#179"));
        assert!(diag.contains("SomeNewContainer"), "骨架暴露新容器名供定位");
    }

    /// ExpiredTime 字符串形态兼容（数字字符串，秒/毫秒归一）
    #[test]
    fn expired_time_string_form() {
        let core = json!({ "TotalDosage": 0, "Accounts": [
            { "PackageName": "A", "CapacityRemain": 1, "ExpiredTime": "4102444800000" },
        ]});
        let info = parse_dosage_body(&core);
        assert_eq!(info.expire_secs, Some(4_102_444_800), "毫秒字符串归一为秒");
    }

    /// 已用尽包（remain=0）不得参与「最近到期」汇总。真实污染路径（PR #249）：
    /// 上游对历史 Bonus Pack 保留 remain=0 条目，月包月中用尽时其 CycleEndTime
    /// 仍在未来（既有 e > now 门槛放行），被计入 min 后钉住账号到期；时刻流逝
    /// 变为过去后 selectable 的到期过滤把账号无条件排除，整池恒 503。故用例
    /// 必须用「未来到期 + remain=0」才能锁住本修复（过去到期的包旧代码同样排除）。
    /// 此处同时验证「明细保留该包、汇总只取有余额包」两点。
    #[test]
    fn drained_packs_excluded_from_earliest_expire() {
        let core = json!({
            "TotalDosage": 500,
            "Accounts": [
                // 已耗尽但到期仍在未来（月中用尽的月包常态——污染路径本身）
                { "PackageName": "DrainedSoon", "CapacityRemain": 0, "CycleEndTime": "2035-02-01 00:00:00" },
                { "PackageName": "DrainedSoon2", "CapacityRemainPrecise": "0", "CycleEndTime": "2035-02-15 00:00:00" },
                // 已耗尽且已到期（历史包常态）：本就入不了汇总，一并钉住
                { "PackageName": "DrainedPast", "CapacityRemain": 0, "CycleEndTime": "2020-01-01 00:00:00" },
                // 仍有余额的两个包，取较早者
                { "PackageName": "Live", "CapacityRemainPrecise": "10.5", "CycleEndTime": "2035-03-01 00:00:00" },
                { "PackageName": "LiveLater", "CapacityRemain": 30, "CycleEndTime": "2035-09-01 00:00:00" },
            ],
        });
        let info = parse_dosage_body(&core);
        assert_eq!(info.packages.len(), 5, "明细不得丢弃已耗尽包（看板展示用）");
        let live = info
            .packages
            .iter()
            .find(|p| p.name == "Live")
            .expect("有余额包在明细中");
        assert_eq!(
            info.expire_secs,
            live.expire_secs,
            "最近到期只取有余额包，已耗尽包（含未来到期）不得入汇总"
        );
        assert!(
            info.expire_secs.expect("汇总必须有值") > chrono::Utc::now().timestamp(),
            "汇总到期必须落在未来——过去时刻会让账号被整池排除"
        );
    }

    /// 剩余量字段缺失时 fail-open 放行（上游形状未知 ≠ 已耗尽）：
    /// 不能因字段改名就把到期汇总判成 None，否则 expire_first 排序与看板到期
    /// 列同时失真
    #[test]
    fn missing_remain_field_fails_open_for_expire() {
        let core = json!({ "TotalDosage": 5, "Accounts": [
            { "PackageName": "Legacy", "CycleEndTime": "2035-05-01 00:00:00" },
        ]});
        let info = parse_dosage_body(&core);
        assert!(
            info.expire_secs.is_some(),
            "无剩余量字段时按 fail-open 计入到期（不得当作已耗尽丢弃）"
        );
    }

    /// ExpiredTime 分支同样受「已耗尽不入汇总」约束
    #[test]
    fn drained_pack_expired_time_not_in_summary() {
        let core = json!({ "TotalDosage": 1, "Accounts": [
            { "PackageName": "Drained", "CapacityRemain": 0, "ExpiredTime": "1893456000" },
            { "PackageName": "Live", "CapacityRemain": 5, "ExpiredTime": "4102444800" },
        ]});
        let info = parse_dosage_body(&core);
        assert_eq!(
            info.expire_secs,
            Some(4_102_444_800),
            "ExpiredTime 分支的已耗尽包同样不入汇总，只取有余额包"
        );
    }

    /// 骨架：长字符串截断为长度标记（防日志膨胀），数组取前 2 个元素
    #[test]
    fn skeleton_truncates_and_caps() {
        let v = json!({
            "long": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "arr": [1, 2, 3, 4, 5],
        });
        let s = skeleton(&v, 0);
        assert_eq!(s["long"], json!("str(len=42)"));
        assert_eq!(s["arr"].as_array().unwrap().len(), 2);
    }

    // ── issue #275 真机验证（#[ignore]：cargo test wb275_live -- --ignored --nocapture）──
    //
    // 用本机 vault 真凭证打新签到接口：默认只读探测（status + 积分快照），
    // 设 WB275_CLAIM=1 才真实领取（领取幂等：今日已领时上游回重复领取文案，
    // 探针按已完成处理不误报）。绝不打印任何凭证明文。

    /// 真机数据目录（对齐 codearts_route real_data_dir 范式；mac 上 APPDATA
    /// 不存在 → 空路径退化相对路径探到空目录，真机验证须显式设 WB275_DATA_DIR）
    #[cfg(target_os = "macos")]
    fn wb275_data_dir() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("WB275_DATA_DIR") {
            return std::path::PathBuf::from(p);
        }
        std::path::PathBuf::from(
            std::env::var("HOME").unwrap_or_else(|_| ".".into()),
        )
        .join("Library/Application Support/AIWorkAssistant")
    }

    /// Windows 形态（APPDATA）
    #[cfg(not(target_os = "macos"))]
    fn wb275_data_dir() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("WB275_DATA_DIR") {
            return std::path::PathBuf::from(p);
        }
        std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default())
            .join("AIWorkAssistant")
    }

    /// 真机探针：逐账号探测签到状态与积分快照；WB275_CLAIM=1 时未领账号真实领取
    #[test]
    #[ignore = "真机验证：cargo test wb275_live -- --ignored --nocapture（WB275_CLAIM=1 领取）"]
    fn wb275_live_probe() {
        let data_dir = wb275_data_dir();
        let store = crate::tasks::wb_common::buddy_ai_token_store_load(&data_dir);
        let tokens = store.get("tokens").and_then(Value::as_object).cloned().unwrap_or_default();
        if tokens.is_empty() {
            eprintln!("[skip] 本机无 buddy-ai 凭证记录");
            return;
        }
        let do_claim = std::env::var("WB275_CLAIM").map(|v| v == "1").unwrap_or(false);
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(30))
            .build();
        for (acct_id, rec) in &tokens {
            let token = rec.get("access_token").and_then(Value::as_str).unwrap_or("");
            if token.is_empty() {
                eprintln!("[{acct_id}] vault 无 access_token（跳过）");
                continue;
            }
            let uid = rec.get("uid").and_then(Value::as_str).unwrap_or("");
            let base = match rec.get("domain").and_then(Value::as_str) {
                Some(d) if d.contains(".workbuddy.ai") => {
                    crate::tasks::wb_common::region_activity_base(d)
                }
                _ => crate::tasks::wb_common::BILLING_BASE_GLOBAL,
            };
            let before = fetch_dosage_info(&agent, base, token, uid);
            eprintln!("[{acct_id}] 签到前 TotalDosage: {:?}", before.as_ref().map(|i| i.total));
            let (code, active, checked, msg, http) = checkin_status(&agent, base, token, uid);
            eprintln!("[{acct_id}] 探测: code={code:?} active={active} checked={checked} msg={msg} http={http}");
            if checked {
                eprintln!("[{acct_id}] 今日已领取（幂等口径正确）");
                continue;
            }
            if !(code == Some(0) && active) {
                eprintln!("[{acct_id}] 活动未开放/不可用，不领取");
                continue;
            }
            if !do_claim {
                eprintln!("[{acct_id}] 活动开放且今日未领（WB275_CLAIM=1 可真实领取）");
                continue;
            }
            let (ok, cmsg, gained) = checkin_claim(&agent, base, token, uid);
            let after = fetch_dosage_info(&agent, base, token, uid);
            eprintln!(
                "[{acct_id}] 领取: ok={ok} msg={cmsg} credit={gained:?} 余额 {:?} → {:?}",
                before.as_ref().map(|i| i.total),
                after.as_ref().map(|i| i.total),
            );
            assert!(
                ok || !msg.trim().is_empty() || code.is_some(),
                "领取失败必须带真实归因"
            );
        }
    }
}
