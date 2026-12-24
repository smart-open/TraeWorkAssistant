//! Trae 池请求级缓存回查（issue #251）
//!
//! 背景：Trae 上游 SSE `token_usage` 的缓存字段自 2026-10-28 起显式恒 0（#169），
//! 真实缓存命中只在上游账单侧。本模块按 issue #251 报告者的 7 条判据实现请求级回查：
//!
//! - **session_id 来源**：上游 SSE `event: metadata` 事件回传的 `session_id`
//!   （判据 2：不用客户端 body / 本地派生键——本地 `d-<hash>` 查账单永远为空）。
//!   以行级嗅探旁路捕获（`SniffingLines` / `SniffingReader`），不改 sse.rs 解析管线。
//! - **触发判据**（判据 1，三条同时满足才回查）：本轮成功且 `prompt_tokens > 0`；
//!   SSE 未给出非零缓存命中（给了就不必问）；有可用 session_id。
//! - **异步 + 并发闸**（判据 5）：总超时 5s、并发上限 16（`try_acquire` 名额满直接
//!   跳过本次——少报一次命中优于拖慢主链路）；跳过轮次的账单增量由下次回查的
//!   差值自动补齐，总量不丢。
//! - **按 session 差值对账**（判据 3）：账单 `input_token`/`cache_read_token` 为
//!   session 累计值，严格相等判据只有第一轮能过——必须用差值。首见建基线不回填
//!   （防重启中途会话重复计数）；账单调档回退（cur < prev）不采信。
//! - **失败分类低基数**（判据 6）：network / status / parse / empty 四类 RecFail
//!   + stats 侧 baseline / reconcile（差值异常）/ gone（账号不在池）/ kv（状态
//!   写失败）/ skip_full（并发闸满）观测标签；`empty`（账单未落账，input_token
//!   缺失或 ≤ 0）是常态非故障。
//! - **判据 4（桶键一次算定）**：复用记账层入账（记账函数内部以 today_key() 取当日，
//!   写入与标脏落盘共用同一日期键，跨零点不分裂）；判据 7（只认 > 0）
//!   ：0 值不入账（`record_usage_reconciled` 双 0 早退 + `parse_billing` 正值过滤）。
//! - 回查结果入 `DayStats.reconciled_cached_tokens` **独立维度**（不与 SSE 转发口径
//!   `cached_tokens` 混算，杜绝报告者指出的「SSE 侧 + 回查侧」双计减半问题）。
//!   同时入账 `reconciled_input_tokens`（同一账单快照的 input 差值），构成回查口径
//!   命中率 Δcache/Δinput 的同源分母——前端「取得到就显示真数」（#251 报告者判据）。
//! - 总开关：`AIWORK_RECONCILE_DISABLED=1` 关闭回查（上游接口鉴权/频率未经探针
//!   实证前的运行时逃生口；回查失败静默、不影响主链路）。
//!
//! **docker 侧加固**（1.7.3 批次审查，上游逐字移植基线上的偏差均已就地注明）：
//! ① `MetaSniff` 逐行剥 `data:` 后单个前导空格（SSE 规范）；② `SniffingLines`/
//! `SniffingReader` 实现 `Drop` 兜底 flush（早退场景收束待决事件，flush 幂等）；
//! ③ `fetch_session_usage` 对传输类瞬时失败（Network）单次重试，HTTP 状态响应
//! 与解析失败不重试。

use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use super::{AGENT_HOST, APP_ID, IDE_VERSION, IDE_VERSION_CODE};
use super::usage::UsageBucket;

/// 回查端点（issue #251：账单按上游真实 session 挂账）
const EP_SESSION_USAGE: &str = "/api/v1/commercial/get_session_usage";
/// 并发闸上限（判据 5）
const REC_MAX_CONCURRENT: usize = 16;
/// 单次回查总超时（判据 5）
const REC_TIMEOUT: Duration = Duration::from_secs(5);
/// 回查状态 kv 键（单键对象：sessions 快照 + stats 日计数，kv_update 原子读改写防互踩）
const KV_KEY: &str = "trae_session_usage_reconcile";

// ==================== metadata session_id 嗅探 ====================

/// 行级状态机：捕获 `event: metadata` 事件的 `session_id`（SSE data 可跨多行拼接）
#[derive(Default)]
pub struct MetaSniff {
    event: String,
    data: String,
    session_id: Option<String>,
}

impl MetaSniff {
    fn feed_line(&mut self, line: &str) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            self.flush();
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            // SSE 规范：data 值前的单个前导空格不属于内容，逐行剥一层
            // （docker 侧加固；上游逐字移植不做此剥离，多行 data 依赖 JSON 容忍前导空白）
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest);
        }
    }

    /// 事件终结（空行 / EOF）：解析待决事件
    fn flush(&mut self) {
        if self.session_id.is_none() && self.event == "metadata" && !self.data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&self.data) {
                if let Some(s) = v.get("session_id").and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        self.session_id = Some(s.trim().to_string());
                    }
                }
            }
        }
        self.event.clear();
        self.data.clear();
    }
}

/// 取嗅探结果（Once：命中后置空）。供 routes.rs 在转换完成后查询。
pub fn take_session_id(shared: &Arc<Mutex<MetaSniff>>) -> Option<String> {
    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .session_id
        .take()
}

/// 流式行嗅探适配器：包装上游行迭代器，逐行喂状态机，字节原样透传。
/// `new` 返回共享句柄供调用方在转换完成后取 session_id（迭代器本体被
/// sse 转换函数消费，句柄不受影响）。
pub struct SniffingLines {
    inner: Box<dyn Iterator<Item = String> + Send>,
    shared: Arc<Mutex<MetaSniff>>,
}

impl SniffingLines {
    pub fn new(inner: Box<dyn Iterator<Item = String> + Send>) -> (Self, Arc<Mutex<MetaSniff>>) {
        let shared = Arc::new(Mutex::new(MetaSniff::default()));
        (
            Self {
                inner,
                shared: shared.clone(),
            },
            shared,
        )
    }
}

impl Drop for SniffingLines {
    fn drop(&mut self) {
        // docker 侧加固：消费方提前放弃迭代（未到 EOF）也要收束待决事件；
        // flush 幂等（event/data 已清空后为 no-op），与 EOF 显式 flush 双重安全
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .flush();
    }
}

impl Iterator for SniffingLines {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        match self.inner.next() {
            Some(l) => {
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .feed_line(&l);
                Some(l)
            }
            None => {
                // EOF 兜底：末行 data 后无空行终结的场景
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .flush();
                None
            }
        }
    }
}

/// 非流式嗅探适配器：包装上游 `Read`，字节原样透传、按行喂状态机
pub struct SniffingReader {
    inner: Box<dyn Read + Send>,
    buf: Vec<u8>,
    pos: usize,
    line: Vec<u8>,
    eof: bool,
    shared: Arc<Mutex<MetaSniff>>,
}

impl SniffingReader {
    pub fn new(inner: Box<dyn Read + Send>) -> (Self, Arc<Mutex<MetaSniff>>) {
        let shared = Arc::new(Mutex::new(MetaSniff::default()));
        (
            Self {
                inner,
                buf: Vec::new(),
                pos: 0,
                line: Vec::new(),
                eof: false,
                shared: shared.clone(),
            },
            shared,
        )
    }

    /// 转换完成后取嗅探结果（Once）
    pub fn take_session_id(&mut self) -> Option<String> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .take()
    }
}

impl Drop for SniffingReader {
    fn drop(&mut self) {
        // docker 侧加固：EOF 前早退（下游转换出错/连接提前关闭）也要收束待决事件；
        // flush 幂等（event/data 已清空后为 no-op），与 EOF 显式 flush 双重安全
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .flush();
    }
}

impl Read for SniffingReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() && !self.eof {
            let mut chunk = [0u8; 8192];
            let n = self.inner.read(&mut chunk)?;
            if n == 0 {
                self.eof = true;
                let mut sniff = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if !self.line.is_empty() {
                    let s = String::from_utf8_lossy(&self.line).to_string();
                    self.line.clear();
                    sniff.feed_line(&s);
                }
                // EOF 兜底：末行 data 后无空行终结的事件需在此收束
                sniff.flush();
            } else {
                let mut start = 0;
                let mut sniff = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                for i in 0..n {
                    if chunk[i] == b'\n' {
                        self.line.extend_from_slice(&chunk[start..i]);
                        let s = String::from_utf8_lossy(&self.line).to_string();
                        self.line.clear();
                        sniff.feed_line(&s);
                        start = i + 1;
                    }
                }
                drop(sniff);
                self.line.extend_from_slice(&chunk[start..n]);
                self.buf = chunk[..n].to_vec();
                self.pos = 0;
            }
        }
        if self.pos >= self.buf.len() {
            return Ok(0);
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// ==================== 账单回查客户端 ====================

/// 失败分类（判据 6，低基数）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecFail {
    Network(String),
    Status(u16, String),
    Parse(String),
    /// 账单未落账（input_token 缺失/≤0）——常态非故障
    Empty,
}

impl RecFail {
    fn tag(&self) -> &'static str {
        match self {
            RecFail::Network(_) => "network",
            RecFail::Status(_, _) => "status",
            RecFail::Parse(_) => "parse",
            RecFail::Empty => "empty",
        }
    }
}

/// 账单快照（session 累计值）：(input_token, cache_read_token)
type Billing = (u64, u64);

fn billing_agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout(REC_TIMEOUT)
            .timeout_connect(REC_TIMEOUT)
            .build()
    })
}

/// 从账单响应提取 (input_token, cache_read_token)：extra_info 优先、顶层兜底，
/// 正值过滤（判据 7）。input 缺失/≤0 → None（Empty：账单未落账）。
fn parse_billing(v: &Value) -> Option<Billing> {
    let extra = v.get("extra_info").unwrap_or(&Value::Null);
    let input = first_positive(&[extra, v], &["input_token", "input_tokens", "inputTokens"])?;
    let cache = first_positive(
        &[extra, v],
        &["cache_read_token", "cache_read_tokens", "cacheReadTokens"],
    )
    .unwrap_or(0);
    Some((input, cache))
}

fn first_positive(sources: &[&Value], keys: &[&str]) -> Option<u64> {
    for src in sources {
        for k in keys {
            let n = match src.get(k) {
                Some(Value::Number(n)) => n.as_u64().or_else(|| {
                    n.as_f64()
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .map(|f| f as u64)
                }),
                Some(Value::String(s)) => s.trim().parse::<u64>().ok().filter(|n| *n > 0),
                _ => None,
            };
            if let Some(n) = n.filter(|n| *n > 0) {
                return Some(n);
            }
        }
    }
    None
}

fn body_slice(s: &str, cap: usize) -> String {
    s.chars().take(cap).collect::<String>()
}

/// 传输类瞬时失败重试次数（docker 侧加固；上游一次即弃）
const REC_TRANSPORT_RETRIES: usize = 1;

fn send_billing(
    jwt: &str,
    device_id: &str,
    machine_id: &str,
    session_id: &str,
) -> Result<ureq::Response, RecFail> {
    let url = format!("{}{}", AGENT_HOST, EP_SESSION_USAGE);
    billing_agent()
        .post(&url)
        .set("content-type", "application/json")
        .set("accept", "*/*")
        .set("user-agent", "TraeClient/TTNet")
        // IDE 侧指纹头（与 llm_utils_chat 同族口径）。账单挂上游真实 session，
        // 必须用服务该 session 的账号凭证（reconcile_once 按生效 uid 解析）
        .set("x-ide-token", jwt)
        .set("x-app-id", APP_ID)
        .set("x-app-version", "default")
        .set("x-app-version-code", IDE_VERSION_CODE)
        .set("x-ide-version", IDE_VERSION)
        .set("x-ide-version-code", IDE_VERSION_CODE)
        .set("x-device-type", "windows")
        .set("x-device-id", device_id)
        .set("x-machine-id", machine_id)
        .set("request-traffic-type", "prod")
        .send_string(&json!({ "session_id": session_id }).to_string())
        .map_err(|e| match e {
            ureq::Error::Status(code, r) => {
                let body = r.into_string().unwrap_or_default();
                // 需求（2026-12-24）：旁路回查失败此前完全静默，详情落 app.log
                crate::fs_utils::log_upstream_response_detail("trae_reconcile", code, &body);
                RecFail::Status(code, body_slice(&body, 160))
            }
            other => RecFail::Network(body_slice(&other.to_string(), 160)),
        })
}

fn fetch_session_usage(
    jwt: &str,
    device_id: &str,
    machine_id: &str,
    session_id: &str,
) -> Result<Billing, RecFail> {
    // docker 侧加固：传输类瞬时失败（超时/断连）单次重试；HTTP 状态响应
    // （含 4xx/5xx）不是传输故障不重试，解析失败发生在响应到达后同样不重试
    let mut last: Option<RecFail> = None;
    for _ in 0..=REC_TRANSPORT_RETRIES {
        match send_billing(jwt, device_id, machine_id, session_id) {
            Ok(resp) => {
                let text = resp
                    .into_string()
                    .map_err(|e| RecFail::Parse(body_slice(&e.to_string(), 160)))?;
                let v: Value = serde_json::from_str(&text)
                    .map_err(|e| RecFail::Parse(body_slice(&format!("{e}: {text}"), 160)))?;
                let parsed = parse_billing(&v);
                // 需求（2026-12-24）：200 但账单结构不符预期 = 响应未正确处理，详情落 app.log
                if parsed.is_none() {
                    crate::fs_utils::log_upstream_response_detail("trae_reconcile", 200, &text);
                }
                return parsed.ok_or(RecFail::Empty);
            }
            Err(e @ RecFail::Network(_)) => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("retry loop executed at least once"))
}

// ==================== 差值对账（判据 3） ====================

/// 差值计算：返回 (本轮 input 增量, 本轮缓存命中增量, 结果标签)。
/// 首见建基线不回填（防重启中途会话把此前轮次重复计入）；账单调档回退（cur < prev）
/// 不入账且**基线随回退值重置**——取舍（第三轮审查 M 注释澄清，上游同源）：
/// 永久重置（调档）场景此后的增量可正常计入；瞬时回退（账单副本滞后）场景爬回
/// 旧高点时可能超计一个回查窗口的增量。若要改为「保留 max 基线」防瞬时回退
/// 超计（代价是永久重置场景漏计直到爬回旧高），需上游同源决策后同步。
/// input 增量与 cache 增量同源同轮（同一账单快照差分），构成回查口径命中率
/// Δcache/Δinput 的分子分母——不与 SSE 转发口径混算（issue #251 报告者判据
/// 「取得到就把命中率从 — 升级为真数」，且分母不得借用 SSE prompt_tokens）。
/// （2026-12-16 审查 L-5：生产路径已内联进 apply_delta 支撑 reset 连击判定，
/// 此处保留供单测锁定基础差分语义）
#[cfg(test)]
fn compute_delta(prev: Option<(u64, u64)>, cur: Billing) -> (u64, u64, &'static str) {
    match prev {
        None => (0, 0, "baseline"),
        Some((pin, pcr)) => {
            if cur.0 < pin || cur.1 < pcr {
                (0, 0, "reconcile")
            } else {
                (
                    cur.0.saturating_sub(pin),
                    cur.1.saturating_sub(pcr),
                    "ok",
                )
            }
        }
    }
}

// ==================== 异步旁路回查 ====================

fn rec_permits() -> &'static tokio::sync::Semaphore {
    static P: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    P.get_or_init(|| tokio::sync::Semaphore::new(REC_MAX_CONCURRENT))
}

fn reconcile_disabled() -> bool {
    std::env::var("AIWORK_RECONCILE_DISABLED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// 回查入口（routes.rs 记账点调用）：判据 1 三条同判后异步旁路执行。
/// 不阻塞主链路——名额满/禁用/参数缺失直接返回。
///
/// 同 session 节流（2026-12 审查 C-M3）：判据 1 的 `sse_cached == 0` 在 #169
///（SSE 缓存字段恒 0）前提下恒真，即每条成功且 pt>0 的 Trae 请求都会触发一次
/// 账单接口真实查询——16 槽并发闸只限瞬时并发、不降总频率，高负载下账单端点
/// 请求量与对话请求量 1:1（叠加单次重试翻倍），属可观测的异常流量形态。会话
/// 增量由快照差分天然补齐，跳过节流窗口内的轮次不丢增量。
///（移植 main 30f92669）
const RECONCILE_MIN_INTERVAL_SECS: u64 = 60;
/// 节流表裁剪阈值（条目数）：超过即 retain 逐出节流窗外的陈旧 session 键
const LAST_QUERY_TRIM_THRESHOLD: usize = 4096;
static LAST_QUERY_AT: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

pub fn spawn_reconcile(
    state: Arc<super::ApiSharedState>,
    uid: String,
    session_id: String,
    prompt_tokens: u64,
) {
    if reconcile_disabled() || session_id.trim().is_empty() || prompt_tokens == 0 {
        return;
    }
    // 节流判定（同步段，O(1)）：同 session 60s 内已发起过 → 跳过本轮。
    // 表裁剪（2026-12 四轮审查）：HashMap 每 session 一键且无清理，长跑进程下
    // 陈旧会话累积无上界（Instant 超过 60s 节流窗即永久失效）——表超阈值时
    // retain 逐出过期项，表规模有界（阈值远大于长跑会话数的合理量级，
    // 正常路径几乎不触发裁剪、O(n) 摊销可忽略）（移植 main 30f92669）
    let throttled = {
        let mut m = LAST_QUERY_AT
            .get_or_init(|| std::sync::Mutex::new(Default::default()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if m.len() > LAST_QUERY_TRIM_THRESHOLD {
            m.retain(|_, t| now.duration_since(*t).as_secs() < RECONCILE_MIN_INTERVAL_SECS);
        }
        match m.get(&session_id) {
            Some(t) if now.duration_since(*t).as_secs() < RECONCILE_MIN_INTERVAL_SECS => true,
            _ => {
                m.insert(session_id.clone(), now);
                false
            }
        }
    };
    if throttled {
        tokio::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || bump_stat(&state, "skip_throttle")).await;
        });
        return;
    }
    tokio::spawn(async move {
        // 判据 5：名额满直接跳过（差值对账保证跳过轮次增量不丢）
        let _permit = match rec_permits().try_acquire() {
            Ok(p) => p,
            Err(_) => {
                // skip_full 计数入 spawn_blocking（第三轮审查 L）：kv_update 为同步
                // SQLite 写事务（BEGIN IMMEDIATE），lock_conn 忙时最长可阻塞 tokio
                // worker 15s——观测路径不得占用异步运行时线程。await 收割 JoinError
                // 与主路径 reconcile_once 的留痕口径对齐（第四轮审查 L）
                let st = state.clone();
                if let Err(e) =
                    tokio::task::spawn_blocking(move || bump_stat(&st, "skip_full")).await
                {
                    eprintln!("[trae_reconcile] skip_full 统计任务失败: {e}");
                }
                return;
            }
        };
        let data_dir = state.data_dir.clone();
        let joined =
            tokio::task::spawn_blocking(move || reconcile_once(&state, &uid, &session_id)).await;
        if let Err(e) = joined {
            // app_log（2026-12 审查 L-3）：打包 GUI 无 stderr，eprintln 不可见
            crate::fs_utils::app_log(&data_dir, &format!("[trae_reconcile] task join error: {e}"));
        }
    });
}

fn reconcile_once(state: &super::ApiSharedState, uid: &str, session_id: &str) {
    let Some((jwt, device_id, machine_id)) = state.pool.creds_of(uid) else {
        // 独立 gone 标签：账号已被移除/换号重建 ≠ 网络故障，混记 network 会误导排障
        bump_stat(state, "gone");
        state.logger.log_sched_event(&format!(
            // uid 掩码（2026-12 审查 L-10）：与同函数其余分支 sid 截 8 的脱敏风格对齐
            "rec_fail kind=gone note=account_gone uid={} sid={}",
            body_slice(uid, 8),
            body_slice(session_id, 8)
        ));
        return;
    };
    match fetch_session_usage(&jwt, &device_id, &machine_id, session_id) {
        Ok(billing) => apply_delta(state, session_id, billing),
        Err(kind) => {
            let tag = kind.tag();
            bump_stat(state, tag);
            let detail = match &kind {
                RecFail::Network(m) | RecFail::Parse(m) => body_slice(m, 120),
                RecFail::Status(c, m) => format!("{c} {}", body_slice(m, 120)),
                RecFail::Empty => String::new(),
            };
            state.logger.log_sched_event(&format!(
                "rec_fail kind={tag}{} sid={}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" detail={detail}")
                },
                body_slice(session_id, 8)
            ));
        }
    }
}

/// 差值对账 + 入账：kv 单键原子读改写（并发回查同 session 序列化，
/// 后到者基于前者快照差分为 0，天然防双计）
fn apply_delta(state: &super::ApiSharedState, session_id: &str, cur: Billing) {
    let mut delta_input: u64 = 0;
    let mut delta_cache: u64 = 0;
    let db = crate::store::db(&state.data_dir);
    let sid = session_id.to_string();
    let result: Result<(), String> = db.kv_update::<String>(KV_KEY, |v| {
        // today 取值移入事务闭包（2026-12 审查 L-2）：与 retain/落键同一取值点，
        // 消除「闭包外取 today → 跨零点写事务 → 计数落昨日键被 retain 清掉」的竞态
        let today = super::usage::today_key();
        let obj = v.as_object_mut().ok_or_else(|| "kv doc not object".to_string())?;
        // 裁剪：session 快照保留今昨两日；stats 仅保留今日（边界有界）
        let yesterday = (chrono::Local::now().date_naive() - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let sessions = obj.entry("sessions").or_insert_with(|| json!({}));
        if let Some(m) = sessions.as_object_mut() {
            m.retain(|_, e| {
                e.get("day")
                    .and_then(Value::as_str)
                    .map(|d| d == today || d == yesterday)
                    .unwrap_or(false)
            });
        }
        // 读 prev → 差值（判据 3）→ 写新快照（先终结 sessions 借用，再取 stats）
        let prev: Option<(u64, u64, u64)> = sessions.get(&sid).and_then(|e| {
            let i = e.get("in").and_then(Value::as_u64)?;
            let c = e.get("cr").and_then(Value::as_u64)?;
            let n = e.get("rc").and_then(Value::as_u64).unwrap_or(0);
            Some((i, c, n))
        });
        // (prev, cur) → (Δin, Δcache, tag)。cur < prev 的「reconcile」不采信——
        // 但真实计费重置（上游 session 累计清零重计）也满足 cur < prev，若永不
        // 采信则该 session 此后所有增量恒记 0，直到快照被今昨两日 retain 逐出
        // （上界约 2 天）。连续 3 次 reconcile（计数存 rc 字段，随快照持久化）
        // 后判定为真实重置：改记 reset 标签（可观测）并采信 cur 重建基线
        let (d_in, d, tag, trust_cur) = match prev {
            None => (0, 0, "baseline", true),
            Some((pin, pcr, rn)) => {
                if cur.0 < pin || cur.1 < pcr {
                    if rn + 1 >= 3 {
                        (0, 0, "reset", true)
                    } else {
                        (0, 0, "reconcile", false)
                    }
                } else {
                    (
                        cur.0.saturating_sub(pin),
                        cur.1.saturating_sub(pcr),
                        "ok",
                        true,
                    )
                }
            }
        };
        delta_input = d_in;
        delta_cache = d;
        if let Some(m) = sessions.as_object_mut() {
            // 降级回执不覆盖快照（2026-12 审查 L-1）：「reconcile」不采信分支保留
            // prev 快照不写（rc 连击计数仍要递增以支撑 reset 判定，故仍需 insert）
            if trust_cur {
                m.insert(
                    sid.clone(),
                    json!({ "in": cur.0, "cr": cur.1, "day": today, "rc": 0 }),
                );
            } else {
                let (pin, pcr, rn) = prev.expect("reconcile 分支 prev 必为 Some");
                m.insert(
                    sid.clone(),
                    json!({ "in": pin, "cr": pcr, "day": today, "rc": rn + 1 }),
                );
            }
        }
        let stats = obj.entry("stats").or_insert_with(|| json!({}));
        if let Some(m) = stats.as_object_mut() {
            m.retain(|d, _| d == &today);
        }
        let day = stats
            .as_object_mut()
            .ok_or_else(|| "stats not object".to_string())?
            .entry(today.clone())
            .or_insert_with(|| json!({}));
        let counters = day
            .as_object_mut()
            .ok_or_else(|| "stats day not object".to_string())?;
        counters.insert(
            tag.to_string(),
            json!(counters.get(tag).and_then(Value::as_u64).unwrap_or(0) + 1),
        );
        Ok(true)
    });
    if let Err(e) = result {
        // kv 失败不影响主链路，仅留痕（独立 kv 标签：本地状态写失败 ≠ 网络故障）
        state
            .logger
            .log_sched_event(&format!("rec_fail kind=kv note=write error={}", body_slice(&e, 120)));
        return;
    }
    // 判据 7 + 独立维度：0 值不入账；reconciled_cached_tokens 不与 SSE 口径混算。
    // input 增量同步入账（reconciled_input_tokens）：与 cache 增量同一账单快照差分，
    // 供回查口径命中率 Δcache/Δinput 使用——分母同源自洽，不借用 SSE prompt_tokens
    // （口径不同源：官网/账单 input 语义与 SSE prompt_tokens 是否含缓存读取不一致）
    if delta_input > 0 || delta_cache > 0 {
        state.record_usage_reconciled(UsageBucket::Trae, delta_input, delta_cache);
    }
}

/// 失败/跳过计数（stats 日计数，低基数；kv 失败静默——观测辅助不阻断）
fn bump_stat(state: &super::ApiSharedState, tag: &str) {
    let today = super::usage::today_key();
    let tag = tag.to_string();
    let db = crate::store::db(&state.data_dir);
    let _ = db.kv_update::<String>(KV_KEY, |v| {
        let obj = v.as_object_mut().ok_or_else(|| "kv doc not object".to_string())?;
        let stats = obj.entry("stats").or_insert_with(|| json!({}));
        if let Some(m) = stats.as_object_mut() {
            m.retain(|d, _| d == &today);
        }
        let day = stats
            .as_object_mut()
            .ok_or_else(|| "stats not object".to_string())?
            .entry(today.clone())
            .or_insert_with(|| json!({}));
        let counters = day
            .as_object_mut()
            .ok_or_else(|| "stats day not object".to_string())?;
        counters.insert(
            tag.clone(),
            json!(counters.get(&tag).and_then(Value::as_u64).unwrap_or(0) + 1),
        );
        Ok(true)
    });
}

// ==================== 测试 ====================

#[cfg(test)]
mod tests {
    use super::*;

    // ---- MetaSniff 状态机 ----

    #[test]
    fn sniff_captures_metadata_session_id() {
        let mut s = MetaSniff::default();
        for l in [
            "event: metadata",
            "data: {\"model\":\"glm-5.3\",\"session_id\":\"sess-abc123\"}",
            "",
            "event: output",
            "data: {\"response\":\"hi\"}",
            "",
        ] {
            s.feed_line(l);
        }
        assert_eq!(s.session_id.as_deref(), Some("sess-abc123"));
    }

    #[test]
    fn sniff_ignores_non_metadata_and_empty_session_id() {
        let mut s = MetaSniff::default();
        for l in ["event: output", "data: {\"session_id\":\"x\"}", ""] {
            s.feed_line(l);
        }
        assert!(s.session_id.is_none());
        let mut s2 = MetaSniff::default();
        for l in ["event: metadata", "data: {\"session_id\":\"\"}", ""] {
            s2.feed_line(l);
        }
        assert!(s2.session_id.is_none());
    }

    #[test]
    fn sniff_multi_data_lines_and_crlf_and_eof_flush() {
        // data 跨行拼接（SSE 规范：续行同样带 data: 前缀）+ \r 结尾 + 末行无空行
        let mut s = MetaSniff::default();
        s.feed_line("event: metadata\r");
        s.feed_line("data: {\"session_id\":");
        s.feed_line("data:  \"sess-split\"}");
        assert!(s.session_id.is_none(), "未终结前不产出");
        s.flush();
        assert_eq!(s.session_id.as_deref(), Some("sess-split"));
    }

    #[test]
    fn sniff_data_leading_space_stripped_once_per_line() {
        // docker 侧加固回归：每个 data: 行剥一层前导空格（SSE 规范），
        // 且只剥一层——第二个空格属于内容（此处拼出的 JSON 合法即证明剥离正确）
        let mut s = MetaSniff::default();
        s.feed_line("event: metadata");
        s.feed_line("data: {\"note\":");
        s.feed_line("data:  \" keep\"}");
        assert!(s.data.contains("\" keep\""), "仅剥一层，内容空格保留");
        s.flush();
    }

    #[test]
    fn sniff_first_hit_wins_and_take_resets() {
        let shared = Arc::new(Mutex::new(MetaSniff::default()));
        {
            let mut g = shared.lock().unwrap();
            g.feed_line("event: metadata");
            g.feed_line("data: {\"session_id\":\"one\"}");
            g.feed_line("");
        }
        assert_eq!(take_session_id(&shared).as_deref(), Some("one"));
        assert_eq!(take_session_id(&shared), None, "Once 语义");
    }

    // ---- SniffingLines / SniffingReader 透传 ----

    #[test]
    fn sniffing_lines_passthrough_and_capture() {
        let lines: Vec<String> = vec![
            "event: metadata".into(),
            "data: {\"session_id\":\"sid-9\"}".into(),
            "".into(),
            "event: output".into(),
            "data: {\"response\":\"x\"}".into(),
            "".into(),
        ];
        let (mut it, shared) = SniffingLines::new(
            Box::new(lines.into_iter()) as Box<dyn Iterator<Item = String> + Send>
        );
        let out: Vec<String> = it.by_ref().collect();
        assert_eq!(out.len(), 6, "行数与内容原样透传");
        assert_eq!(out[0], "event: metadata");
        assert_eq!(take_session_id(&shared).as_deref(), Some("sid-9"));
    }

    #[test]
    fn sniffing_reader_byte_passthrough_and_capture() {
        let payload =
            b"event: metadata\ndata: {\"session_id\":\"rs-1\"}\n\nevent: output\ndata: {}\n\n";
        let (mut sn, _shared) =
            SniffingReader::new(Box::new(std::io::Cursor::new(payload.to_vec())));
        let mut got = Vec::new();
        sn.read_to_end(&mut got).unwrap();
        assert_eq!(got.as_slice(), payload, "字节级透传不变");
        assert_eq!(sn.take_session_id().as_deref(), Some("rs-1"));
        assert_eq!(sn.take_session_id(), None);
    }

    #[test]
    fn sniffing_reader_tiny_reads_reassemble_lines() {
        // 3 字节小读验证跨块行重组（聚合器逐行读场景）
        let payload = "event: metadata\ndata: {\"session_id\":\"w-1\"}\n\n".as_bytes();
        let (mut sn, _shared) = SniffingReader::new(Box::new(std::io::Cursor::new(payload.to_vec())));
        let mut total = Vec::new();
        let mut buf = [0u8; 3];
        loop {
            let n = sn.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            total.extend_from_slice(&buf[..n]);
        }
        assert_eq!(total.as_slice(), payload);
    }

    #[test]
    fn sniffing_reader_eof_without_trailing_newline_flushes() {
        let payload = b"event: metadata\ndata: {\"session_id\":\"eof-1\"}";
        let (mut sn, _shared) = SniffingReader::new(Box::new(std::io::Cursor::new(payload.to_vec())));
        let mut got = Vec::new();
        sn.read_to_end(&mut got).unwrap();
        assert_eq!(sn.take_session_id().as_deref(), Some("eof-1"), "EOF flush 兜底");
    }

    // ---- parse_billing / 差值 ----

    #[test]
    fn parse_billing_extra_info_primary_top_fallback() {
        // issue #251 实测形态：extra_info.cache_read_tokens
        let v = json!({"extra_info": {"input_token": 3692, "cache_read_tokens": 3600}});
        assert_eq!(parse_billing(&v), Some((3692, 3600)));
        // 顶层兜底 + 别名
        let v2 = json!({"input_tokens": 100, "cache_read_token": 80});
        assert_eq!(parse_billing(&v2), Some((100, 80)));
        // 字符串数字
        let v3 = json!({"extra_info": {"input_token": "100", "cache_read_token": "60"}});
        assert_eq!(parse_billing(&v3), Some((100, 60)));
    }

    #[test]
    fn parse_billing_empty_and_zero_rules() {
        // 未落账（判据 6 empty）：input 缺失 / 0
        assert_eq!(parse_billing(&json!({})), None);
        assert_eq!(parse_billing(&json!({"extra_info": {"input_token": 0}})), None);
        // input 有值但 cache 缺失 → cache 0（判据 7：0 不算观测）
        assert_eq!(parse_billing(&json!({"input_token": 50})), Some((50, 0)));
        // 0 值 cache 别名不遮蔽正值别名
        let v = json!({"extra_info": {"input_token": 10, "cache_read_token": 0, "cacheReadTokens": 7}});
        assert_eq!(parse_billing(&v), Some((10, 7)));
    }

    #[test]
    fn compute_delta_cumulative_diff_not_equality() {
        // 判据 3：账单累计值（1846 → 3692），差值非严格相等
        assert_eq!(
            compute_delta(Some((1846, 1800)), (3692, 3600)),
            (1846, 1800, "ok")
        );
        // 首见建基线不回填
        assert_eq!(compute_delta(None, (1846, 1800)), (0, 0, "baseline"));
        // 账单调档回退不采信
        assert_eq!(
            compute_delta(Some((3692, 3600)), (1846, 1800)),
            (0, 0, "reconcile")
        );
        // cache 不变 input 增长 → cache 增量 0、input 增量照记（回查口径率诚实摊薄）
        assert_eq!(
            compute_delta(Some((3692, 3600)), (5538, 3600)),
            (1846, 0, "ok")
        );
    }

    // ---- RecFail 分类 ----

    #[test]
    fn rec_fail_tags_low_cardinality() {
        assert_eq!(RecFail::Network("x".into()).tag(), "network");
        assert_eq!(RecFail::Status(403, "b".into()).tag(), "status");
        assert_eq!(RecFail::Parse("p".into()).tag(), "parse");
        assert_eq!(RecFail::Empty.tag(), "empty");
    }
}
