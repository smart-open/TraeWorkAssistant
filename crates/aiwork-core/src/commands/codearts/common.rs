//! CodeArts 共享底层（自 main 平移）：账号池/设置读写、AK/SK 脱敏。
//!
//! 账号池记录结构对齐前端 CodeartsAccountView；AK/SK 明文不入池，
//! 只经 tasks::codearts_common 写 vault，池里仅存掩码与 has_credential 徽标。

use crate::state::AppState;

/// 账号池记录。id = "ca-" + sha256(AK:SK)[..12]（同凭据稳定同 id，防重复入池）。
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub struct CodeartsAccount {
    #[serde(default)]
    pub id: String,
    /// 展示名（用户录入或默认 "CodeArts <尾号>"）
    #[serde(default)]
    pub name: String,
    /// AK 掩码（前4+****+后4，脱敏展示）
    #[serde(default)]
    pub ak_masked: String,
    #[serde(default)]
    pub group_id: String,
    #[serde(default)]
    pub note: String,
    /// token store 中有可用凭证（由列表组装时按需计算，持久化亦保留便于快照）
    #[serde(default)]
    pub has_credential: bool,
    /// 凭证来源："manual"=手工 AK/SK 入池 / "oauth"=华为云 OAuth 登录。
    /// 入池时写入；列表展示来源徽标与文案区分（OAuth 账号没有 AK/SK 概念）。
    /// 旧池记录缺省空串（按 manual 兜底展示）。
    #[serde(default)]
    pub credential_source: String,
    /// 凭据到期时间戳（秒，0=未知/长期）。OAuth 凭据在 save_token 后由登录链路
    /// 回填，前端展示续期状态；manual AK/SK 恒 0（长期有效）。
    #[serde(default)]
    pub cred_expires_at: i64,
    #[serde(default)]
    pub credits_balance: Option<f64>,
    #[serde(default)]
    pub credits_fetched_at: Option<String>,
    #[serde(default)]
    pub credits_expire_at: Option<i64>,
    /// 是否参与每日签到
    #[serde(default = "default_true")]
    pub auto_checkin: bool,
    /// 入池时间戳（Unix 秒）
    #[serde(default)]
    pub added_at: i64,
    /// OAuth 凭据永久失效（refresh_token 被拒/缺续期材料），需用户重新登录。
    /// 由 6h 兜底刷新任务落库；徽标即时生效，重登成功后清除。
    #[serde(default)]
    pub needs_relogin: bool,
    /// 需重登原因（静态描述，不含凭证）
    #[serde(default)]
    pub relogin_reason: String,
}

fn default_true() -> bool {
    true
}

/// CodeArts 设置（kv `codearts_settings`）。
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct CodeartsSettings {
    #[serde(default = "default_true")]
    pub auto_checkin: bool,
    #[serde(default = "default_checkin_hhmm")]
    pub checkin_hhmm: String,
    /// 每日签到随机时刻开关（默认关 = 固定时刻调度；tasks/random_checkin.rs）
    #[serde(default)]
    pub checkin_random: bool,
    /// Token 定时续期开关（默认开）：调度器 codearts-refresh 按配置间隔惰性兜底
    /// 刷新临期 OAuth 凭证（lazy 7h 窗口；真正是否刷新由到期时间判定，轮换次数不增加）。
    /// 关闭后仅签到/同步等任务内部各自的刷新链路仍生效
    #[serde(default = "default_true")]
    pub token_renew_enabled: bool,
    /// Token 续期调度间隔（小时，1..=6，默认 1；issue #236）：STS 临时凭据有效期
    /// 仅约 2h，旧默认 6h 长于凭据寿命——新导入临期账号在无请求触发用时刷新时
    /// 可能在下一次调度前先过期。间隔必须 ≤6h（lazy 窗口 7h > 间隔才保证必命中），
    /// 非法值在调度器侧 clamp 回默认
    #[serde(default = "default_renew_interval_hours")]
    pub token_renew_interval_hours: i64,
    /// 官方用量数据同步模式（对齐各平台积分同步五模式，默认 daily）：
    /// off/hourly/every_hours/daily——同步官网每日用量明细
    ///（SyncUserDailyIndicators：Token/缓存/会话等官方源数据，积分看板官方源 tab 数据源）
    #[serde(default = "default_usage_sync_mode")]
    pub usage_sync_mode: String,
    /// 官方用量同步 daily 模式触发时刻 HH:MM（默认 23:50，错峰积分快照 23:40）
    #[serde(default = "default_usage_sync_hhmm")]
    pub usage_sync_hhmm: String,
    /// 诊断落盘开关（`codearts-diag` CLI 任务）：默认关。诊断会把上游原始
    /// 响应（含对话内容片段）写入 data/codearts_diag.json，仅在主动排查时
    /// 临时打开，避免敏感内容长期驻留磁盘。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diag_enabled: bool,
}

fn default_checkin_hhmm() -> String {
    "10:15".into()
}

fn default_usage_sync_mode() -> String {
    "daily".into()
}

fn default_usage_sync_hhmm() -> String {
    "23:50".into()
}

/// Token 续期调度间隔默认 1h：STS 有效期约 2h，1h 间隔保证任一临期账号在
/// 过期前至少被两个调度 tick 覆盖（间隔 > 寿命/2 时单次失败就要等下轮）
fn default_renew_interval_hours() -> i64 {
    1
}

impl Default for CodeartsSettings {
    fn default() -> Self {
        Self {
            auto_checkin: true,
            checkin_hhmm: default_checkin_hhmm(),
            checkin_random: false,
            token_renew_enabled: true,
            token_renew_interval_hours: default_renew_interval_hours(),
            usage_sync_mode: default_usage_sync_mode(),
            usage_sync_hhmm: default_usage_sync_hhmm(),
            diag_enabled: false,
        }
    }
}

/// AK 掩码：前4 + **** + 后4；短串整体打码。
pub fn mask_ak(ak: &str) -> String {
    let n = ak.chars().count();
    if n <= 8 {
        return "****".into();
    }
    let head: String = ak.chars().take(4).collect();
    let tail: String = ak.chars().skip(n - 4).collect();
    format!("{head}****{tail}")
}

// ── 账号池读写 ───────────────────────────────────────────────────────────────

pub(crate) fn load_pool(state: &AppState) -> Vec<CodeartsAccount> {
    load_pool_rows(state).0
}

fn load_pool_rows(state: &AppState) -> (Vec<CodeartsAccount>, Vec<serde_json::Value>) {
    let v = crate::store::docs::codearts_pool_load(&crate::store::db(&state.data_dir));
    let Some(rows) = v.get("accounts").and_then(|a| a.as_array()) else {
        return (Vec::new(), Vec::new());
    };
    let mut ok = Vec::new();
    let mut corrupt = Vec::new();
    for r in rows {
        match serde_json::from_value::<CodeartsAccount>(r.clone()) {
            Ok(a) => ok.push(a),
            Err(_) => corrupt.push(r.clone()),
        }
    }
    (ok, corrupt)
}

pub(crate) fn load_pool_checked(state: &AppState) -> Result<Vec<CodeartsAccount>, String> {
    let (accounts, corrupt) = load_pool_rows(state);
    if corrupt.is_empty() {
        return Ok(accounts);
    }
    let backup = state.data_dir.join("codearts_pool.corrupt.json");
    let _ = crate::fs_utils::write_json(&backup, &serde_json::json!({ "corrupt_rows": corrupt }));
    Err("CodeArts 账号池存在损坏行，已备份到 codearts_pool.corrupt.json；本次修改已取消以保护其余账号".into())
}

pub(crate) fn save_pool(state: &AppState, accounts: &[CodeartsAccount]) -> Result<(), String> {
    let v = serde_json::to_value(accounts).map_err(|e| format!("序列化失败: {e}"))?;
    crate::store::docs::codearts_pool_save(
        &crate::store::db(&state.data_dir),
        &serde_json::json!({ "accounts": v }),
    )
}

/// 池读-改-写互斥执行（持 state.codearts_pool_lock，防并发整池覆盖丢账号）。
pub(crate) fn with_pool_mut<T>(
    state: &AppState,
    f: impl FnOnce(&mut Vec<CodeartsAccount>) -> Result<T, String>,
) -> Result<T, String> {
    let _guard = state.codearts_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut accounts = load_pool_checked(state)?;
    let out = f(&mut accounts)?;
    save_pool(state, &accounts)?;
    Ok(out)
}

pub fn load_settings(state: &AppState) -> CodeartsSettings {
    crate::store::db(&state.data_dir).kv_get("codearts_settings")
}

/// CodeArts 设置读取（main 版 #[tauri::command] 转普通函数；cmd_bridge 白名单分发）
pub fn codearts_settings_get(state: &AppState) -> CodeartsSettings {
    load_settings(state)
}

/// HH:MM 形态校验（2026-12-01 审查修复，移植 main 98d6c44f 的入口校验）：
/// 与前端 CodeArtsSettings.tsx isValidHHMM 同口径
fn validate_hhmm(s: &str) -> Result<(), String> {
    let b = s.as_bytes();
    let ok = b.len() == 5
        && b[2] == b':'
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && (b[0] < b'2' || (b[0] == b'2' && b[1] <= b'3'))
        && b[3] <= b'5';
    if ok {
        Ok(())
    } else {
        Err(format!("时刻格式无效：{s:?}（应为 HH:MM）"))
    }
}

/// CodeArts 设置写入（patch 全量覆盖单字段设置）
pub fn codearts_settings_set(state: &AppState, patch: CodeartsSettings) -> Result<(), String> {
    // 入口校验（与前端 CodeArtsSettings.tsx 同口径）：此前 patch 直接落库，
    // 畸形时刻/模式会让调度器对应分支静默空转
    validate_hhmm(&patch.checkin_hhmm)?;
    if !matches!(
        patch.usage_sync_mode.as_str(),
        "off" | "hourly" | "every_hours" | "daily"
    ) {
        return Err(format!(
            "usage_sync_mode 仅支持 off/hourly/every_hours/daily，收到 {:?}",
            patch.usage_sync_mode
        ));
    }
    // hhmm 仅 daily 必填：hourly/every_hours 不消费该字段，off 无同步
    if patch.usage_sync_mode == "daily" {
        validate_hhmm(&patch.usage_sync_hhmm)?;
    }
    // 续期间隔入口归一（与调度器 clamp 同口径）：手编 API 落 0/99 时设置页
    // 回显与实际生效值不一致——保存即归一到 1..=6
    let mut patch = patch;
    patch.token_renew_interval_hours = patch.token_renew_interval_hours.clamp(1, 6);
    crate::store::db(&state.data_dir).kv_set("codearts_settings", &patch)
}

/// 账号 id（ca- + sha256("{ak}:{sk}")[..12]，单一实现在 tasks::codearts_common）。
pub(crate) use crate::tasks::codearts_common::account_id_of;
