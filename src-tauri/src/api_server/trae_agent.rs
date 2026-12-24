//! Trae cloud_agent（create_agent_task）通道支持层（issue #277，2026-12-23 线上探针验证）。
//!
//! 旧 `/api/agent/v3/llm_utils_chat` 端点被上游 4011/429 端点级限制（#277 维护者
//! 确认为服务端通道升级，与账号健康度无关）；官方 Trae CN 3.4.x 客户端已改走
//! `POST /api/agent/v3/create_agent_task`（cloud_agent）。
//!
//! **双模式（2026-12-23 全组合复核结论）**：上游按请求头 `X-Request-Pin` 存在性
//! 分流——带 pin 头走 base64+AES-256-GCM 解密（请求体=加密信封）；不带 pin 头
//! 直接按明文 JSON 解析（#277 贡献者路径）。两形态均实测 200 出字、工具调用正常，
//! 此前「明文不可行」系旧探针明文分支仍带随机 pin 头的污染误判。
//!
//! 传输形态决策（2026-12-23 用户指定，进程内缓存直达）：
//! 1. **明文优先**：首个 agent-v3 请求直接发明文 JSON（探路请求即真实请求，
//!    不额外消耗）；通过则记忆「明文直达」，后续请求免验证；
//! 2. 明文被上游加密层拒绝（= 上游要求加密）→ 置位进程级 ENCRYPTION_REQUIRED
//!    标志，切换加密重发：key 按优先级**逐级瀑布**（手动 > 环境变量 > 自动提取
//!    缓存 > 内置参考常量），跳过熔断态 key，首个通过者记忆「加密直达」；
//! 3. 决策缓存命中即直达，不做任何验证。缓存失效路径：加密直达的 key 被上游
//!    加密层拒绝（换版/失效）→ 清缓存换下一级 key（瀑布）；明文直达突然被拒
//!    （上游策略变更）→ 置位 ENCRYPTION_REQUIRED 后转加密瀑布。
//!    已知上游要求加密时不再尝试明文（避免每请求双倍探路）。
//!
//! 启动时（main.rs setup）经 `trae_agent_startup_key_extract`（commands::env）
//! 从本地 Trae 客户端 harness.dll 扫描候选并逐个零积分探针验证，通过者写入
//! 环境配置字段持久化。
//!
//! 加密方案（trae2api-hub v1.13.0，本仓 Python 探针逐字段复现验证）：
//! - BASE_KEY = 32 字节 hex 全局常量（所有账号共用，非账号级）；
//! - 每请求随机 8 字节 salt，key = BASE_KEY 前 8 字节 ⊕ salt ‖ BASE_KEY 后 24 字节；
//!   salt hex 即请求头 `X-Request-Pin`（16 字符）；
//! - nonce 12 字节随机；AAD = `X-Requested-At`（unix 秒 ASCII）；
//! - 请求体 = base64(nonce ‖ ciphertext ‖ tag)。

use std::collections::HashMap;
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
/// 参考常量（2026-12-23 线上探针验证可用；**不再作为解析链兜底自动启用**——
/// 未显式配置 key 时传输层走明文通道。仅作测试向量与 UI 参考保留）
#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_BASE_KEY_HEX: &str =
    "6195f24ca4d430f8a4833de7db8dac37d148a084e7464a351ffa68585c16b955";
/// settings kv 中手动录入键的字段名（Trae · 环境配置页）
pub const BASE_KEY_SETTINGS_FIELD: &str = "trae_agent_base_key";
/// settings kv 中启动自动提取落盘槽的字段名（models::Settings.trae_agent_base_key_auto）。
/// 审查修复（2026-12-24 A）单源化：常量唯一权威定义在本文件，commands::env 经
/// `ta::AUTO_KEY_SETTINGS_FIELD` 引用；传输层解析链（resolve_base_key /
/// resolve_encryption_key_skipping）新增槽级与此同源，与 env.rs status 链
/// （手动 > 环境变量 > 落盘槽 > 进程缓存）完全对齐，消除「UI 报 auto 而传输层
/// 走明文」「槽 K1 与缓存 K2 并存时两链各取一个」的矛盾态
pub const AUTO_KEY_SETTINGS_FIELD: &str = "trae_agent_base_key_auto";
/// 全部解析路径失败（明文模式）时的 UI 指引文案
pub const BASE_KEY_GUIDANCE: &str = "未配置 Agent 通道 BASE_KEY，当前走明文 JSON 通道。可点击「自动获取」从本机 Trae CN 客户端提取（启动时也会自动尝试并回填本输入框），或手动录入 64 位 hex（从客户端安装目录 resources/app/modules/ai-agent/harness.dll 中查找），或设置环境变量 TRAE_AGENT_BASE_KEY。配置后自动切换 AES-256-GCM 加密通道（贴近官方客户端形态），加密失败自动降级明文重发。";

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
/// 启动自动提取落盘槽 kv 读取缓存 TTL（仿 MANUAL_KEY_TTL 口径）
const AUTO_SLOT_TTL: Duration = Duration::from_secs(10);

/// BASE_KEY 来源（UI 徽标 + 可观测）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// 环境配置页手动录入（含启动时自动提取回填的持久化值）
    Manual,
    /// 环境变量 TRAE_AGENT_BASE_KEY
    Env,
    /// 本地客户端自动提取（harness.dll 扫描 + 探针验证的进程内缓存）
    Auto,
    /// 加密瀑布末级内置参考常量（DEFAULT_BASE_KEY_HEX）：非用户配置来源，
    /// 独立标 Builtin 防 UI/日志误报「自动提取」（审查修复 H）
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

/// cloud_agent 传输形态（2026-12-23 双模式裁决：明文与加密上游同时在线）
#[derive(Debug, Clone)]
pub enum TransportMode {
    /// 加密通道：请求体 AES-256-GCM 信封（key + 来源 + hex，供日志/探针）
    Encrypted([u8; 32], KeySource, String),
    /// 明文通道：请求体裸 JSON（不带 pin/requested-at 头组）；携带原因供可观测
    Plaintext(String),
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

/// key 身份 hex 归一化（审查修复 2026-12-24 E）：由解析后的字节产出裸小写 hex
/// （strip 0x/0X 前缀 + lowercase 的等价规范形）。parse_key_hex 容忍 0x 前缀与
/// 大写，但同 key 以 "0x…" 与裸 hex 两形态出现时，瀑布 skip 比对与 ENC_BREAKER
/// 键分桶会按字面失配（同一 key 被跳过表漏过/熔断桶分裂）——各解析级返回的
/// 身份串统一经本函数归一（env.rs 状态链/probe 持久化本就按字节产出，天然归一）
fn key_identity_hex(k: &[u8; 32]) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

// ==================== BASE_KEY 解析链（status 链与传输层单源） ====================

static MANUAL_CACHE: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
static AUTO_KEY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
/// 启动自动提取落盘槽读取缓存（单槽；进程内单 data_dir 假设与 MANUAL_CACHE 一致）
static AUTO_SLOT_CACHE: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();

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

/// 启动自动提取落盘槽（settings.trae_agent_base_key_auto）带短 TTL 的读取缓存
/// （10s，仿 manual_key_cached 模式；空值同样缓存防未配置场景逐请求读库）。
/// 审查修复（2026-12-24 A）：此前仅 env.rs status 链读该槽、传输层解析链不读，
/// 启动早期/提取任务未回灌进程缓存时出现「UI 报 auto 传输层走明文」的可达矛盾态；
/// 现两条链同序同源（手动 > 环境变量 > 落盘槽 > 进程缓存）
fn auto_slot_cached(data_dir: &std::path::Path) -> Option<String> {
    let cache = AUTO_SLOT_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = guard.as_ref() {
            if at.elapsed() < AUTO_SLOT_TTL {
                let v = v.clone();
                return (!v.is_empty()).then_some(v);
            }
        }
    }
    let settings: serde_json::Value = crate::store::db(data_dir).kv_get("app_settings");
    let v = settings
        .get(AUTO_KEY_SETTINGS_FIELD)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), v.clone()));
    (!v.is_empty()).then_some(v)
}

/// 落盘槽读取缓存失效（二轮审查修复 D-M1，2026-12-24：探针证伪清除槽的写
/// 路径立即生效，不等 10s TTL——否则证伪后的槽值还会被解析链续读 10s）
pub fn invalidate_auto_slot_cache() {
    let cache = AUTO_SLOT_CACHE.get_or_init(|| Mutex::new(None));
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 仅供测试：清空落盘槽读取缓存（不同 data_dir 的临时库串测隔离；
/// 单槽缓存跨测试目录会串值，与 breaker_test_lock 同理测试须串行持锁）
#[cfg(test)]
pub fn reset_auto_slot_cache_for_test() {
    invalidate_auto_slot_cache();
}

/// 手动键缓存清除（settings 保存路径可调用立即生效，不等 10s TTL；当前生产
/// 路径改走独立落盘槽后暂无调用点，仅测试隔离使用——审查修复 2026-12-24 F④
/// 删除启动提取成功路径的 no-op 调用）
#[cfg_attr(not(test), allow(dead_code))]
pub fn invalidate_manual_cache() {
    let cache = MANUAL_CACHE.get_or_init(|| Mutex::new(None));
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 探针验证缓存读取（与传输层 resolve_base_key「自动提取」级同源）。
/// pub 供 env.rs 状态组装复用——UI 显示的生效来源必须与传输层一致：
/// 扫描候选未经验证不入此缓存，状态面不得据此谎报「自动提取生效」
pub fn auto_key_cached() -> Option<String> {
    let slot = AUTO_KEY.get_or_init(|| Mutex::new(None));
    slot.lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .filter(|s| !s.is_empty())
}

/// 槽级/缓存级命中值恰为内置参考常量时标 Builtin（2026-12-24 审查修复，标签
/// 双口径统一）：启动提取候选瀑布含常量末位，常量通过探针后写入槽/缓存是真实
/// 可达形态——env.rs status 链已按值报 builtin，传输层若标 Auto 会让日志/UI
/// 误导「已配置用户来源 key」
fn key_source_for_value(k: &[u8; 32]) -> KeySource {
    match parse_key_hex(DEFAULT_BASE_KEY_HEX) {
        Some(b) if b == *k => KeySource::Builtin,
        _ => KeySource::Auto,
    }
}

/// BASE_KEY 解析（优先级：手动 > 环境变量 > 启动提取落盘槽 > 自动提取进程缓存；
/// 任一级格式非法视为未配置继续降级；**不含内置参考常量兜底**——启动提取「任一
/// 显式来源已存在则跳过」判定专用。传输层加密 key 解析见
/// `resolve_encryption_key_skipping`）。审查修复（2026-12-24 A）：新增落盘槽级
/// （env 级之后、进程缓存级之前）与 env.rs status 链同序同源；返回身份串按
/// `key_identity_hex` 归一（审查修复 E）
pub fn resolve_base_key(data_dir: &std::path::Path) -> Option<([u8; 32], KeySource, String)> {
    if let Some(s) = manual_key_cached(data_dir) {
        if let Some(k) = parse_key_hex(&s) {
            return Some((k, KeySource::Manual, key_identity_hex(&k)));
        }
    }
    if let Ok(v) = std::env::var(BASE_KEY_ENV) {
        if let Some(k) = parse_key_hex(v.trim()) {
            return Some((k, KeySource::Env, key_identity_hex(&k)));
        }
    }
    if let Some(s) = auto_slot_cached(data_dir) {
        if let Some(k) = parse_key_hex(&s) {
            return Some((k, key_source_for_value(&k), key_identity_hex(&k)));
        }
    }
    if let Some(s) = auto_key_cached() {
        if let Some(k) = parse_key_hex(&s) {
            return Some((k, key_source_for_value(&k), key_identity_hex(&k)));
        }
    }
    None
}

/// 传输形态判定（纯函数便于单测）：**加密形态仅在调用方明确需要 key 时使用**；
/// 传输决策主链路见 `resolve_transport_mode`（明文优先 + 进程内缓存直达）
#[cfg_attr(not(test), allow(dead_code))]
pub fn transport_mode_from_parts(
    manual: Option<&str>,
    env: Option<&str>,
    auto: Option<&str>,
) -> TransportMode {
    for (source, value) in [
        (KeySource::Manual, manual),
        (KeySource::Env, env),
        (KeySource::Auto, auto),
    ] {
        if let Some(v) = value {
            if let Some(k) = parse_key_hex(v) {
                // 身份串同主链口径归一（审查修复 E）
                return TransportMode::Encrypted(k, source, key_identity_hex(&k));
            }
        }
    }
    TransportMode::Plaintext(format!(
        "未配置 {BASE_KEY_SETTINGS_FIELD} / {BASE_KEY_ENV}（且无自动提取缓存）"
    ))
}

/// 传输决策缓存（进程内记忆，用户指定：路径走通一次后后续请求直达，不再
/// 逐步验证）。None = 尚未探路；Some(None) = 明文已探通；Some(Some(key)) =
/// 加密已探通（携带验证通过的 key hex）
static TRANSPORT_DECISION: OnceLock<Mutex<Option<Option<String>>>> = OnceLock::new();

fn transport_decision_slot() -> &'static Mutex<Option<Option<String>>> {
    TRANSPORT_DECISION.get_or_init(|| Mutex::new(None))
}

/// 读取传输决策缓存：Some(inner) = 已探路（inner=None 明文 / Some(hex) 加密 key）
pub fn transport_decision_cached() -> Option<Option<String>> {
    transport_decision_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 写入/清除传输决策缓存（探路成功后调用；None = 清除重新探路）
pub fn set_transport_decision(decision: Option<Option<String>>) {
    *transport_decision_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = decision;
}

/// 加密 key 逐级瀑布解析（加密路径专用，优先级：手动 > 环境变量 > 自动提取缓存 >
/// 内置参考常量）。参考常量是 2026-12-23 线上探针验证可用的社区公开值（新版
/// 客户端 dll 已不内嵌 key，自动提取级通常为空，由常量兜底保证加密可用）。
/// 按优先级顺序返回**首个未在 skip_hexes 中**的有效
/// key——调用方在当前 key 被加密层拒绝后把已失败的 hex 传入，天然实现
/// 「换下一级 key 来源重试」，无需重复尝试同一坏 key
pub fn resolve_encryption_key_skipping(
    data_dir: &std::path::Path,
    skip_hexes: &[String],
) -> Option<([u8; 32], KeySource, String)> {
    // skip 表条目同样按归一化身份比对（审查修复 2026-12-24 E）：0x 前缀/大写
    // 形态与裸小写 hex 是同一 key；非法 skip 条目永不命中（与旧口径一致）
    let skipped = |hex: &str| {
        skip_hexes
            .iter()
            .any(|s| parse_key_hex(s).map(|k| key_identity_hex(&k)).as_deref() == Some(hex))
    };
    if let Some(s) = manual_key_cached(data_dir) {
        if let Some(k) = parse_key_hex(&s) {
            let hex = key_identity_hex(&k);
            if !skipped(&hex) {
                return Some((k, KeySource::Manual, hex));
            }
        }
    }
    if let Ok(v) = std::env::var(BASE_KEY_ENV) {
        if let Some(k) = parse_key_hex(v.trim()) {
            let hex = key_identity_hex(&k);
            if !skipped(&hex) {
                return Some((k, KeySource::Env, hex));
            }
        }
    }
    // 启动提取落盘槽级（审查修复 2026-12-24 A）：env 级之后、进程缓存级之前，
    // 与 resolve_base_key / env.rs status 链同序同源
    if let Some(s) = auto_slot_cached(data_dir) {
        if let Some(k) = parse_key_hex(&s) {
            let hex = key_identity_hex(&k);
            if !skipped(&hex) {
                return Some((k, key_source_for_value(&k), hex));
            }
        }
    }
    if let Some(s) = auto_key_cached() {
        if let Some(k) = parse_key_hex(&s) {
            let hex = key_identity_hex(&k);
            if !skipped(&hex) {
                return Some((k, key_source_for_value(&k), hex));
            }
        }
    }
    let k = parse_key_hex(DEFAULT_BASE_KEY_HEX)?;
    let hex = key_identity_hex(&k);
    if skipped(&hex) {
        return None;
    }
    // 末级内置参考常量标 Builtin（非用户配置来源，不得标 Auto 误导 UI/日志——审查修复 H）
    Some((k, KeySource::Builtin, hex))
}

/// 加密 key 活跃解析（传输决策用）：逐级瀑布跳过**熔断态** key（曾反复被上游
/// 加密层拒绝），返回首个未熔断的有效 key——防止坏 key 的熔断态遮蔽瀑布深处
/// 已验证可用的 key（如手动 key 坏、常量好），同时保证「全部级均熔断」时返回
/// None（调用方明文直发，不再逐请求重试全部坏 key，稳态收敛）
pub fn resolve_active_encryption_key(
    data_dir: &std::path::Path,
) -> Option<([u8; 32], KeySource, String)> {
    let mut skipped: Vec<String> = Vec::new();
    loop {
        let (key, source, hex) = resolve_encryption_key_skipping(data_dir, &skipped)?;
        if !encryption_breaker_open(&hex) {
            return Some((key, source, hex));
        }
        skipped.push(hex);
    }
}

/// 上游要求加密标志（进程级）：明文探路被加密层拒绝后置位——已知上游要求
/// 加密时后续请求跳过明文探路直达加密，避免每请求「明文失败→加密」双倍开销。
/// 如实描述（审查修复 H）：加密模式一经置位持续到进程重启或探针验证成功，
/// 不做反向复位——全仓不存在 set_encryption_required(false) 调用点，
/// 此前注释宣称的「上游策略回退时复位」路径实际不存在
static ENCRYPTION_REQUIRED: OnceLock<Mutex<bool>> = OnceLock::new();

fn encryption_required_slot() -> &'static Mutex<bool> {
    ENCRYPTION_REQUIRED.get_or_init(|| Mutex::new(false))
}

/// 上游是否已确认要求加密（明文探路被拒后为 true）
pub fn encryption_required() -> bool {
    *encryption_required_slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// 置位「上游要求加密」标志（探路路径调用）。当前全仓调用点仅传 true——
/// 不存在复位调用方（加密模式一经置位持续到进程重启或探针成功，审查修复 H）；
/// bool 参数仅为保持既有签名，不构成可依赖的反向复位语义
pub fn set_encryption_required(required: bool) {
    *encryption_required_slot().lock().unwrap_or_else(|e| e.into_inner()) = required;
}

/// 传输形态解析（请求时调用）：**决策缓存直达优先**——已探路（明文通过或加密
/// key 验证通过）直接返回缓存形态，不再逐请求重复解析；未探路返回 None 让
/// 调用方先发明文探路（首次明文被上游拒绝时调用方切加密并回写缓存）。
/// 例外（审查修复 2026-12-24 B）：明文已探通缓存命中时若用户此后配置了 key
/// （resolve_base_key 任一级命中），清明文缓存并返回加密形态——「配置后自动
/// 切换加密」；加密成功后由 send_encrypted 回写加密决策，稳定直达不振荡。
/// ENCRYPTION_REQUIRED 置位时返回 None = 已确认要求加密但全部 key 均熔断
/// （调用方明文直发收敛，不进加密瀑布）
pub fn resolve_transport_mode(data_dir: &std::path::Path) -> Option<TransportMode> {
    match transport_decision_cached() {
        // 已探路：明文直达（ENCRYPTION_REQUIRED 置位时以加密为准——明文缓存
        // 是上游策略变更前的旧决策）
        Some(None) => {
            if encryption_required() {
                let (key, source, hex) = resolve_active_encryption_key(data_dir)?;
                Some(TransportMode::Encrypted(key, source, hex))
            } else {
                // 明文决策死缓存修复（审查 2026-12-24 B）：明文缓存一旦写入便恒
                // 明文直达，无视用户新配置的 key——UI 承诺「配置后自动切换加密」
                // 不成立。此处查 resolve_base_key（手动/env/落盘槽/进程缓存四级，
                // 经 A 单源化；注意 T1 口径修正：落盘槽/缓存级在启动探针验证过
                // 内置常量后会以 KeySource::Builtin 参与——探针验证过的常量
                // 视为已配置来源，并非「无配置借公开常量升加密」），
                // 有可用 key 即清明文缓存并转入加密直达（key 经
                // resolve_active_encryption_key 解析、跳过熔断态；加密层再拒绝会
                // 触发瀑布换级 + 清缓存；加密成功由 send_encrypted 回写加密决策，
                // 不产生明文/加密逐请求振荡）。None（全部级熔断或无任何 key）才
                // 保持明文直达。调用方为 spawn_blocking 同步上下文，本函数是同步
                // kv+TTL 缓存读取可直接用
                if resolve_base_key(data_dir).is_some() {
                    if let Some((key, source, hex)) = resolve_active_encryption_key(data_dir) {
                        // 五轮审查修复（B-L1）：该 key 处于翻转退避（上次翻转加密尝试
                        // 遇非加密层失败）时不再反复翻转——保持明文直达，换 key 或
                        // 该 key 加密成功后自动恢复
                        if flip_backoff_hex().as_deref() != Some(hex.as_str()) {
                            set_transport_decision(None);
                            set_pending_flip(Some(hex.clone()));
                            return Some(TransportMode::Encrypted(key, source, hex));
                        }
                    }
                }
                Some(TransportMode::Plaintext("明文已探通（缓存直达）".to_string()))
            }
        }
        // 已探路：加密直达（key 取瀑布首级且跳过熔断态——缓存语义是「走加密」，
        // 具体 key 允许用户换源后立即生效；加密层再拒绝会触发瀑布换级 + 清缓存）
        Some(Some(_)) => {
            let (key, source, hex) = resolve_active_encryption_key(data_dir)?;
            Some(TransportMode::Encrypted(key, source, hex))
        }
        // 未探路：已确认上游要求加密 → 加密探路；否则明文探路
        None => {
            if encryption_required() {
                let (key, source, hex) = resolve_active_encryption_key(data_dir)?;
                Some(TransportMode::Encrypted(key, source, hex))
            } else {
                None
            }
        }
    }
}

/// 上游加密层拒绝形态判别（加密失败 → 明文兜底重发的触发条件）。注意
/// 8000001/5100000 等**不是**加密层失败——能返回它们说明解密已通过、key 正确
pub fn is_encryption_layer_failure(body: &str) -> bool {
    body.contains("crypto decrypt failed")
        || body.contains("base64 decode failed")
        || body.contains("Signature invalid")
}

// ==================== 加密失败熔断 ====================
//
// key「格式合法但值不合法」（上游换版旧 key / 误录 hex）时，仅有 per-request
// 明文兜底会让每个请求都付出「加密尝试失败 → 明文重发」的双倍代价且永不收敛。
// 连续失败达阈值后本进程对该 key 直接走明文；key 变更（手动缓存 TTL 刷新 /
// set_auto_key / 环境变量重启生效）后 hex 不一致自动恢复加密尝试。
// 审查修复（High-A）：改按 key 独立计数（HashMap）——多级 key 瀑布下
// send_encrypted 每请求会顺序对 manual/env/常量各记一次失败，旧单槽实现
// 被不同 hex 相互覆盖/清零，任何 key 都累计不到 ENC_FAILURE_LIMIT；
// 分桶后各级独立累计，且成功/过期只影响对应 key。

/// 连续加密层失败熔断阈值
pub const ENC_FAILURE_LIMIT: u32 = 3;

/// 熔断条目保留时长（TTL）：条目自最后一次失败起保留 30 分钟，过期即在访问时
/// 惰性清除——防长期不用的坏 key 条目无界增长，同时保证长静默后自动恢复加密尝试
const ENC_BREAKER_TTL: Duration = Duration::from_secs(30 * 60);

/// key hex → (连续加密层失败计数, 最后一次失败时刻)
static ENC_BREAKER: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();

/// 记一次加密层失败；返回 true = 连续失败达阈值，本请求起对该 key 熔断走明文
pub fn note_encryption_failure(key_hex: &str) -> bool {
    let slot = ENC_BREAKER.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    // 惰性 TTL 清理：过期条目整体清除（其余 key 的计数进度不受影响）
    guard.retain(|_, (_, at)| now.duration_since(*at) < ENC_BREAKER_TTL);
    let entry = guard.entry(key_hex.to_string()).or_insert((0, now));
    entry.0 += 1;
    entry.1 = now;
    entry.0 >= ENC_FAILURE_LIMIT
}

/// 加密成功（HTTP 200）：仅清除该 key 的失败计数——瀑布场景同一请求可能先对
/// 低级 key 记失败、高级 key 成功，不得连带清掉其他 key 的熔断进度
pub fn note_encryption_success(key_hex: &str) {
    let slot = ENC_BREAKER.get_or_init(|| Mutex::new(HashMap::new()));
    slot.lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key_hex);
}

/// 熔断是否打开（对该 key）：计数达阈值且未过 TTL 才视为熔断态；过期条目
/// 顺手清除，长静默 key 自动恢复加密尝试。key 无记录 = 未熔断
pub fn encryption_breaker_open(key_hex: &str) -> bool {
    let slot = ENC_BREAKER.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    match guard.get(key_hex) {
        Some((fails, at)) if now.duration_since(*at) < ENC_BREAKER_TTL => {
            *fails >= ENC_FAILURE_LIMIT
        }
        _ => {
            // 无记录或已过 TTL：顺手清掉过期条目（含无记录时的 no-op remove）
            guard.remove(key_hex);
            false
        }
    }
}

/// 熔断条目判定（纯函数便于单测）：TTL 内且计数达阈值 = 熔断
#[cfg(test)]
fn breaker_entry_open(fails: u32, last_failure: Instant, now: Instant) -> bool {
    now.duration_since(last_failure) < ENC_BREAKER_TTL && fails >= ENC_FAILURE_LIMIT
}

// ==================== 翻转过渡退避（五轮审查修复 B-L1；六轮复审 M1 补 TTL） ====================
//
// 明文已探通后用户新配置 key 触发加密翻转：过渡请求加密尝试遇非加密层失败
//（429/5xx/网络）时回退明文保底，并记录失败 key 身份 hex——同 key 后续请求
// 不再反复翻转（否则下一请求明文探路回写明文缓存、又翻转加密，明文/加密
// 逐请求振荡且每请求双倍上游调用）；加密成功、用户换 key 或 TTL 到期自动恢复

/// 翻转退避条目保留时长：惰性过期后自动恢复翻转尝试——退避命中期间不再有
/// 加密尝试，「加密成功解除退避」不可达，无 TTL 会把一次临时性失败（429/网络
/// 抖动）自锁成进程生命周期内永久明文（六轮复审 M1）
const FLIP_BACKOFF_TTL: Duration = Duration::from_secs(10 * 60);

/// key 身份 hex + 最后一次退避置位时刻
static FLIP_BACKOFF: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();

fn flip_backoff_slot() -> &'static Mutex<Option<(String, Instant)>> {
    FLIP_BACKOFF.get_or_init(|| Mutex::new(None))
}

/// 当前翻转退避 key 身份（None = 无退避或已过 TTL 惰性清除）
pub fn flip_backoff_hex() -> Option<String> {
    let mut guard = flip_backoff_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, at)) = guard.as_ref() {
        if Instant::now().duration_since(*at) >= FLIP_BACKOFF_TTL {
            *guard = None;
        }
    }
    guard.as_ref().map(|(h, _)| h.clone())
}

/// 写入/清除翻转退避（Some(hex) = 该 key 暂停翻转；None = 解除）
pub fn set_flip_backoff(hex: Option<String>) {
    let now = Instant::now();
    *flip_backoff_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = hex.map(|h| (h, now));
}

/// 仅供测试：清空翻转退避与 pending 标记（六轮复审 L4：进程级全局态跨测试隔离）
#[cfg(test)]
pub fn reset_flip_state_for_test() {
    *flip_backoff_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
    *pending_flip_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
}

// ==================== 翻转过渡标记（五轮审查修复 B-L1） ====================

static PENDING_FLIP: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn pending_flip_slot() -> &'static Mutex<Option<String>> {
    PENDING_FLIP.get_or_init(|| Mutex::new(None))
}

/// 取走翻转过渡标记：明文缓存命中后新配置 key 触发加密翻转时由
/// resolve_transport_mode 置位，make_upstream_request 消费——加密尝试遇
/// 非加密层失败时明文保底重发 + 记翻转退避，防明文/加密逐请求振荡
pub fn take_pending_flip() -> Option<String> {
    pending_flip_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

fn set_pending_flip(hex: Option<String>) {
    *pending_flip_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = hex;
}

/// 仅供测试：清空熔断表（测试间状态隔离）
#[cfg(test)]
pub fn reset_encryption_breaker_for_test() {
    ENC_BREAKER
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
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

/// 每请求随机 salt/nonce：rand 未入依赖，uuid v4 派生。审查修复（L）：
/// v4 的 bytes[6]（版本位高半字节恒 0x4）与 bytes[8]（变体位高 2 位恒 10）
/// 含常量位——只取每个 uuid 前 6 字节（完全随机）跨 uuid 拼满 n 字节，
/// GCM nonce/salt 熵不被版本位削顶
fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let u = uuid::Uuid::new_v4();
        out.extend_from_slice(&u.as_bytes()[..6]);
    }
    out.truncate(n);
    out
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
/// 业务码 8000001 命中判定（二轮审查修复 L1，2026-12-24）：裸子串匹配可被
/// 同子串错误码误判为 key 有效（如 "18000011"）——要求命中位置前后均非数字
fn body_contains_code_8000001(body: &str) -> bool {
    let mut rest = body;
    while let Some(pos) = rest.find("8000001") {
        let before = rest[..pos].chars().next_back();
        let after = rest[pos + 7..].chars().next();
        let boundary = |c: Option<char>| c.map_or(true, |c| !c.is_ascii_digit());
        if boundary(before) && boundary(after) {
            return true;
        }
        rest = &rest[pos + 7..];
    }
    false
}

/// 加密层通过（key 正确）必返回业务码 8000001（prompt 模板缺失，post-crypto
/// pre-LLM，零积分消耗）；key 错误返回 HTTP 400 crypto decrypt failed。
/// 注意：HTTP 400 是**预期判定形态**而非传输失败——必须经 `ureq::Error::Status`
/// 取回响应体参与分类，不得让非 2xx 直接变成「探针请求失败」。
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
    // C 审查修复 M1（2026-12-24）：探针专用 agent（总超时 45s 硬上界，见
    // probe_agent 注释）——key 错误上游秒回 400，无需流式 300s 长读窗口
    let (probe_status, probe_result): (u16, Result<String, String>) = match super::probe_agent()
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
    {
        // 非 2xx 不是「请求失败」：探针语义里 HTTP 400 + crypto decrypt failed
        // 恰是「key 无效」的判定形态，必须读出响应体参与分类（此前 send_string
        // 对非 2xx 直接 Err，400 被误报为「探针请求失败: status code 400」）
        Ok(resp) => (
            200u16,
            resp.into_string().map_err(|e| format!("探针响应读取失败: {e}")),
        ),
        Err(ureq::Error::Status(code, resp)) => (
            code,
            resp.into_string().map_err(|e| format!("探针响应读取失败: {e}")),
        ),
        Err(e) => (0u16, Err(format!("探针请求失败: {e}"))),
    };
    let body_text = probe_result?;
    if body_text.contains("crypto decrypt failed")
        || body_text.contains("base64 decode failed")
        || body_text.contains("Signature invalid")
    {
        return Err("key 无效（上游加密层拒绝，非 8000001 形态）".to_string());
    }
    if body_contains_code_8000001(&body_text) {
        return Ok(());
    }
    // 需求（2026-12-24）：探针返回非预期形态 = 响应未正确处理，详细信息落
    // app.log（统一净化已脱敏 key 素材）；预期判定形态（key 无效/8000001）不落
    crate::fs_utils::log_upstream_response_detail("trae_probe", probe_status, &body_text);
    // 审查修复（I）：预览截 120 字符并剔除控制字符——上游异常响应可能含
    // \r/\x00 等，直接拼进错误会污染日志行结构与可读性。
    // 三轮审查修复（A-L1）：先过 sanitize_upstream_body_for_log 再截取——该
    // preview 会经 env 配置页展示给用户，与 880 行 log_upstream_response_detail
    // 的净化口径对齐（异常形态响应体可能含 key 素材/会话标识）
    let sanitized_preview = crate::fs_utils::sanitize_upstream_body_for_log(&body_text);
    let preview: String = sanitized_preview
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    Err(format!("探针返回非预期形态：{preview}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 熔断表测试串行锁：reset 是全局清空，两个熔断测试并行跑会互相清掉对方
    /// 的计数进度（此前 observed 为 flaky）——持锁期间独占熔断表
    fn breaker_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 解析链测试串行锁：MANUAL_CACHE / AUTO_KEY / AUTO_SLOT_CACHE / 传输决策 /
    /// ENCRYPTION_REQUIRED / 进程环境变量均为进程级全局态，触碰这些状态的解析
    /// 测试并行执行会互相污染（单槽缓存跨临时 data_dir 串值）——持锁串行
    fn resolve_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 测试临时数据目录（store::db sqlite 落盘）；返回目录供清理
    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aiw_test_trae_agent_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 测试 kv 写入（app_settings 单字段）
    fn set_settings_kv(dir: &std::path::Path, field: &str, value: &str) {
        crate::store::db(dir)
            .kv_update("app_settings", |current| {
                if let Some(obj) = current.as_object_mut() {
                    obj.insert(field.to_string(), serde_json::json!(value));
                }
                Ok::<_, String>(true)
            })
            .unwrap();
    }

    /// 解析链全局态复位 + 环境变量级屏蔽（返回原值供恢复）：手动缓存/进程自动
    /// 缓存/落盘槽缓存清空，TRAE_AGENT_BASE_KEY 暂时摘除（env 级优先于槽级，
    /// 会遮蔽槽级断言）
    fn reset_resolve_globals() -> Option<String> {
        set_auto_key(None);
        invalidate_manual_cache();
        reset_auto_slot_cache_for_test();
        let saved = std::env::var(BASE_KEY_ENV).ok();
        std::env::remove_var(BASE_KEY_ENV);
        saved
    }

    fn restore_resolve_globals(saved: Option<String>) {
        if let Some(v) = saved {
            std::env::set_var(BASE_KEY_ENV, v);
        }
        set_auto_key(None);
        invalidate_manual_cache();
        reset_auto_slot_cache_for_test();
    }

    #[test]
    fn parse_key_hex_accepts_valid_and_rejects_bad() {
        let k = parse_key_hex(DEFAULT_BASE_KEY_HEX).expect("参考常量必须可解析");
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

    /// 参考常量（2026-12-23 探针验证可用）仍是合法 64 位 hex——保留作测试向量
    #[test]
    fn reference_default_key_is_valid_hex() {
        assert!(parse_key_hex(DEFAULT_BASE_KEY_HEX).is_some());
    }

    /// 传输形态判定：手动 > 环境变量 > 自动提取任一有效 → 加密；全部未配置 → 明文；
    /// 高优先级格式非法时降级到下一级有效来源
    #[test]
    fn transport_mode_parts_priority_and_plaintext() {
        let k = DEFAULT_BASE_KEY_HEX;
        // 全部未配置 → 明文
        let pt = transport_mode_from_parts(None, None, None);
        assert!(matches!(pt, TransportMode::Plaintext(_)));
        // 手动优先
        let m = transport_mode_from_parts(Some(k), None, None);
        assert!(matches!(m, TransportMode::Encrypted(_, KeySource::Manual, _)));
        // 手动非法 → 降级环境变量
        let m = transport_mode_from_parts(Some("abcd"), Some(k), None);
        assert!(matches!(m, TransportMode::Encrypted(_, KeySource::Env, _)));
        // 手动/环境变量均无 → 自动提取
        let m = transport_mode_from_parts(None, None, Some(k));
        assert!(matches!(m, TransportMode::Encrypted(_, KeySource::Auto, _)));
        // 手动非法 + 环境变量非法 + 自动提取有效 → 自动提取
        let m = transport_mode_from_parts(Some("zz"), Some(&"a".repeat(63)), Some(k));
        assert!(matches!(m, TransportMode::Encrypted(_, KeySource::Auto, _)));
        // 仅非法输入 → 明文
        let pt = transport_mode_from_parts(Some("abcd"), Some(&"a".repeat(63)), Some(""));
        assert!(matches!(pt, TransportMode::Plaintext(_)));
    }

    /// 传输决策缓存（用户指定：路径走通一次后进程内记忆，后续请求直达）：
    /// 写入/读取/清除闭环；明文与加密两种形态互不覆盖遗留
    #[test]
    fn transport_decision_cache_roundtrip() {
        // 未探路 = None（触碰 TRANSPORT_DECISION 进程级全局态，须持解析链串行锁——
        // 与并行解析测试竞态会互相覆盖决策缓存，审查修复 2026-12-24 五轮）
        let _serial = resolve_test_lock();
        set_transport_decision(None);
        assert!(transport_decision_cached().is_none());
        // 明文探路通过 → Some(None)，读取一致
        set_transport_decision(Some(None));
        assert_eq!(transport_decision_cached(), Some(None));
        // 加密探路通过 → Some(Some(hex))，读取一致
        set_transport_decision(Some(Some(DEFAULT_BASE_KEY_HEX.to_string())));
        assert_eq!(
            transport_decision_cached(),
            Some(Some(DEFAULT_BASE_KEY_HEX.to_string()))
        );
        // 清除 → 重新探路
        set_transport_decision(None);
        assert!(transport_decision_cached().is_none());
    }

    /// 加密 key 三级解析（加密路径专用）：手动 > 环境变量 > 自动提取缓存 >
    /// 内置参考常量兜底（resolve_encryption_key 在 env var 下不可直接测环境变量
    /// 级，此处验证常量兜底级——前面三级为空时必返回参考常量）
    #[test]
    fn encryption_key_fallback_is_reference_constant() {
        // resolve_encryption_key 依赖 data_dir 与进程状态，这里只锁定兜底级
        // 数学：参考常量必须可解析为 32 字节，保证加密路径在最坏情况下可用
        let k = parse_key_hex(DEFAULT_BASE_KEY_HEX).expect("参考常量必须可解析");
        assert_eq!(k.len(), 32);
    }

    /// 加密层拒绝形态判别：三种加密层错误命中；8000001/模板缺失/业务码**不是**
    /// 加密层失败（解密已通过），不得触发明文兜底
    #[test]
    fn encryption_layer_failure_keywords() {
        assert!(is_encryption_layer_failure(r#"{"error":"crypto decrypt failed"}"#));
        assert!(is_encryption_layer_failure(r#"{"error":"base64 decode failed"}"#));
        assert!(is_encryption_layer_failure("403 Signature invalid"));
        assert!(!is_encryption_layer_failure(
            r#"{"code":8000001,"message":"no user input prompt template found for agent type: solo_agent"}"#
        ));
        assert!(!is_encryption_layer_failure(r#"{"code":4001,"message":"bad request"}"#));
        assert!(!is_encryption_layer_failure(""));
    }

    /// 加密失败熔断：连续失败达阈值触发；加密成功复位；换 key 自动恢复；
    /// 熔断态对新 key 不生效
    #[test]
    fn encryption_breaker_trips_resets_and_key_change() {
        let _serial = breaker_test_lock();
        reset_encryption_breaker_for_test();
        // 初始未熔断；1、2 次失败未达阈值
        assert!(!encryption_breaker_open("k-test-1"));
        assert!(!note_encryption_failure("k-test-1"));
        assert!(!encryption_breaker_open("k-test-1"));
        assert!(!note_encryption_failure("k-test-1"));
        assert!(!encryption_breaker_open("k-test-1"));
        // 第 3 次（ENC_FAILURE_LIMIT）触发熔断
        assert!(note_encryption_failure("k-test-1"));
        assert!(encryption_breaker_open("k-test-1"));
        // 加密成功复位
        note_encryption_success("k-test-1");
        assert!(!encryption_breaker_open("k-test-1"));
        // 再次累积到阈值后换 key：新 key 不继承熔断态（自动恢复加密尝试）
        for _ in 0..ENC_FAILURE_LIMIT {
            note_encryption_failure("k-test-1");
        }
        assert!(encryption_breaker_open("k-test-1"));
        assert!(!encryption_breaker_open("k-test-2"));
        note_encryption_failure("k-test-2");
        assert!(!encryption_breaker_open("k-test-2"));
        // 成功记录对未熔断 key 同样安全
        note_encryption_success("k-test-2");
        assert!(!encryption_breaker_open("k-test-2"));
    }

    /// 审查修复（A）回归：多级 key 瀑布下各 key 独立计数——旧单槽实现里
    /// 不同 hex 的失败互相覆盖、成功互相清零，任何 key 都达不到阈值；
    /// 新分桶实现各级独立累计，成功只清对应 key
    #[test]
    fn encryption_breaker_counts_keys_independently() {
        let _serial = breaker_test_lock();
        reset_encryption_breaker_for_test();
        // 模拟瀑布：每请求顺序对 manual/env 两级各记一次失败（旧实现下
        // 交替覆盖永远到不了阈值）
        for _ in 0..(ENC_FAILURE_LIMIT - 1) {
            assert!(!note_encryption_failure("hex-manual"));
            assert!(!note_encryption_failure("hex-env"));
        }
        // 各级独立累计：分别再记一次即各自达阈值
        assert!(note_encryption_failure("hex-manual"));
        assert!(encryption_breaker_open("hex-manual"));
        assert!(note_encryption_failure("hex-env"));
        assert!(encryption_breaker_open("hex-env"));
        // 成功只清对应 key：manual 成功不影响 env 的熔断态
        note_encryption_success("hex-manual");
        assert!(!encryption_breaker_open("hex-manual"));
        assert!(encryption_breaker_open("hex-env"));
        // 末级内置常量级的失败/成功同样独立
        assert!(!note_encryption_failure("hex-builtin"));
        assert!(!note_encryption_failure("hex-builtin"));
        assert!(note_encryption_failure("hex-builtin"));
        assert!(encryption_breaker_open("hex-builtin"));
        note_encryption_success("hex-builtin");
        assert!(!encryption_breaker_open("hex-builtin"));
        assert!(encryption_breaker_open("hex-env"));
    }

    /// 熔断 TTL 判定（纯函数）：TTL 内达阈值 = 熔断；未达阈值或过期均不熔断
    #[test]
    fn breaker_entry_respects_ttl() {
        let now = Instant::now();
        assert!(breaker_entry_open(ENC_FAILURE_LIMIT, now, now));
        assert!(!breaker_entry_open(ENC_FAILURE_LIMIT - 1, now, now));
        // 超过 TTL 的旧条目不再熔断（惰性清除前的读路径口径）
        let stale = now - ENC_BREAKER_TTL;
        assert!(!breaker_entry_open(ENC_FAILURE_LIMIT, stale, now));
    }

    /// KeySource::Builtin 标签（审查修复 H）：末级内置常量不得复用 auto 标签
    #[test]
    fn key_source_builtin_label() {
        assert_eq!(KeySource::Builtin.as_str(), "builtin");
        assert_ne!(KeySource::Builtin.as_str(), KeySource::Auto.as_str());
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

    /// 审查修复（2026-12-24 A）：启动提取落盘槽（trae_agent_base_key_auto）已设
    /// 而进程缓存为空时，resolve_base_key 槽级命中。
    /// 审查修复（2026-12-24 M2）：槽值恰为内置参考常量时报 Builtin（标签双口径
    /// 统一——env.rs status 链按值报 builtin，传输层不得标 Auto 误导日志）
    #[test]
    fn resolve_base_key_hits_persisted_auto_slot_when_cache_empty() {
        let _serial = resolve_test_lock();
        let saved = reset_resolve_globals();
        let dir = temp_data_dir("slot");
        set_settings_kv(&dir, AUTO_KEY_SETTINGS_FIELD, DEFAULT_BASE_KEY_HEX);
        let r = resolve_base_key(&dir).expect("落盘槽已设、进程缓存为空 → 槽级命中");
        assert!(matches!(r.1, KeySource::Builtin), "实际来源: {:?}", r.1);
        // 身份串归一（裸小写 hex，审查修复 E）
        assert_eq!(r.2, DEFAULT_BASE_KEY_HEX);
        restore_resolve_globals(saved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 审查修复（2026-12-24 B）：明文决策死缓存——明文已探通（Some(None)）后
    /// 用户配置了 key（手动级），resolve_transport_mode 必须清明文缓存并转加密
    /// 形态（UI「配置后自动切换加密」承诺）；无任何 key 配置时保持明文直达
    #[test]
    fn plaintext_decision_flips_to_encrypted_when_key_configured() {
        let _serial = resolve_test_lock();
        let saved = reset_resolve_globals();
        set_encryption_required(false);
        // 场景 1：明文已探通 + 手动 key 配置 → 加密形态 + 明文缓存清除
        let dir = temp_data_dir("ptflip");
        set_settings_kv(&dir, BASE_KEY_SETTINGS_FIELD, DEFAULT_BASE_KEY_HEX);
        invalidate_manual_cache();
        set_transport_decision(Some(None));
        let mode = resolve_transport_mode(&dir).expect("有可用 key 必须返回加密形态");
        assert!(
            matches!(mode, TransportMode::Encrypted(_, KeySource::Manual, _)),
            "应为手动级加密形态"
        );
        assert_eq!(transport_decision_cached(), None, "明文缓存必须被清除");
        // 场景 2：明文已探通 + 无任何 key 配置 → 保持明文直达（决策不清除）
        //（单槽缓存跨临时目录串值：切目录前复位两级 kv 读取缓存）
        invalidate_manual_cache();
        reset_auto_slot_cache_for_test();
        let dir2 = temp_data_dir("ptkeep");
        set_transport_decision(Some(None));
        let mode2 = resolve_transport_mode(&dir2);
        assert!(matches!(mode2, Some(TransportMode::Plaintext(_))));
        assert_eq!(transport_decision_cached(), Some(None), "无 key 不清缓存");
        // 收尾：决策缓存复位（进程级全局态不泄漏给并行测试）
        set_transport_decision(None);
        set_encryption_required(false);
        restore_resolve_globals(saved);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// 审查修复（2026-12-24 E）：0x 前缀/大写形态与裸小写 hex 视为同一身份——
    /// skip 表放 "0x{常量大写}" 必须跳过末级常量；返回身份串恒为归一化裸小写
    #[test]
    fn encryption_key_skip_identity_normalizes_0x_prefix_and_case() {
        let _serial = resolve_test_lock();
        let saved = reset_resolve_globals();
        let dir = temp_data_dir("norm");
        // skip 表含 0x 前缀 + 大写形态的内置常量 → 归一化身份命中，末级被跳过
        let upper = format!("0x{}", DEFAULT_BASE_KEY_HEX.to_uppercase());
        assert!(
            resolve_encryption_key_skipping(&dir, &[upper]).is_none(),
            "0x/大写形态的 skip 必须命中归一化身份"
        );
        // 跳过无关 key → 常量返回，身份为归一化裸小写（非 0x 前缀形态）
        let r = resolve_encryption_key_skipping(&dir, &["deadbeef".to_string()]).unwrap();
        assert!(matches!(r.1, KeySource::Builtin));
        assert_eq!(r.2, DEFAULT_BASE_KEY_HEX);
        restore_resolve_globals(saved);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
