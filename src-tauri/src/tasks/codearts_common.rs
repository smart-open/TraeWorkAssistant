//! CodeArts（华为云码道，国内站）tasks 层公共基础：凭据、账号 id、跨进程锁、
//! token store 的 vault 收敛与迁移。
//!
//! 设计要点（对齐 qoder_common / wb_common 模式）：
//! - 两种凭据共存：手工 AK/SK（长期密钥）与 OAuth 临时 AK/SK+security_token
//!   （PKCE+DPoP 换取，到期前静默续期，见 ensure_fresh_creds）；
//! - 凭证双源：「DB token store 占位行」× 「vault(ns=codearts) 明文」；
//! - 零明文红线：DB 的 token store 中 ak/sk/token/refresh 恒为空串，明文唯一驻留 vault；
//!   vault 写入失败时 DB 保持原状；续期新凭据暂存进程内缓存保本进程可用，
//!   下次续期落库成功即收敛（issue #316）；
//! - CrossProcLock 为 Windows 命名互斥体（单段点分名 + data_dir 短哈希），
//!   用于 CLI 计划任务与 GUI 进程同刻触发签到/积分时的幂等互斥；
//! - 本模块只依赖 store / vault / fs_utils / sha2，不引用任何 api_server 类型。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::state::AppState;

/// 暂态错误标记：网关/调度侧据此区分「网络/5xx 暂态失败」与「凭证永久失效」，
/// 避免一次抖动把本可自愈的账号永久禁用（对齐 qoder_common::TRANSIENT_ERR_TAG）。
pub const TRANSIENT_ERR_TAG: &str = "[codearts-transient]";

/// 凭据永久失效标记：OAuth refresh_token 被服务端拒绝 / 缺续期材料且旧凭据
/// 已过期——重试无解，必须重新登录。区别于 TRANSIENT_ERR_TAG（网络/5xx 抖动）。
/// 网关据此生成「请重新登录 CodeArts 账号」的用户可读提示。
pub const NEEDS_RELOGIN_TAG: &str = "[codearts-needs-relogin]";

/// 判断一段错误信息是否为暂态失败（两侧同源常量，无文案耦合面）。
pub fn is_transient_err(e: &str) -> bool {
    e.starts_with(TRANSIENT_ERR_TAG)
}

/// 判断是否凭据永久失效需重登（与 is_transient_err 互斥）
pub fn is_needs_relogin_err(e: &str) -> bool {
    e.starts_with(NEEDS_RELOGIN_TAG)
}

/// 标记账号需重新登录（回写池 needs_relogin 徽标 + 原因落库 + 状态跃迁告警）。
///
/// 各任务（签到/用量/积分/目录/刷新）识别出 NEEDS_RELOGIN_TAG 时统一调用此函数：
/// 修复前只有 codearts_refresh 一条链路回写徽标，其余任务命中后只写 message，
/// 看板徽标与调度跳过最长滞后 6h 才生效。此处持有 codearts_pool_lock 与
/// refresh 链路同一把锁，保证并发写不互相覆盖。
///
/// issue #311 修复两点：
/// 1. 入口统一剥掉 NEEDS_RELOGIN_TAG 前缀——refresh 链路透传 ensure_fresh 的
///    Err 原文（带前缀），其余链路传 trim 后版本，精确等值去重恒 miss，
///    永久失效账号每轮刷新重复整池读写 + 重复日志（带/不带前缀交替出现）。
/// 2. 置位/已置位补发 notify_account_state 告警（桌面 + 渠道，对照
///    wb_common::mark_needs_relogin 同款；此前零通知，账号死后只能靠用户
///    偶然打开面板发现）。同账号同事件 24h 冷却在 notify 内部，重复调用不刷屏。
pub fn mark_needs_relogin(state: &AppState, acct_id: &str, reason: &str) {
    let reason = reason.trim_start_matches(NEEDS_RELOGIN_TAG).trim_start();
    let _guard = state
        .codearts_pool_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 进程级全局写锁（与 clear_relogin_badge 共用，issue #316）：实例级
    // codearts_pool_lock 在调度器/CLI 各建独立 AppState 时互不互斥，
    // 整池读改写补一把进程内全局锁防互相覆盖。
    let _global = pool_write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::db(&state.data_dir);
    let mut pool = crate::store::docs::codearts_pool_load_checked(&db)
        .unwrap_or_else(|_| crate::store::docs::codearts_pool_load(&db));
    let mut changed = false;
    let mut already_marked = false;
    if let Some(accounts) = pool.get_mut("accounts").and_then(Value::as_array_mut) {
        for a in accounts.iter_mut() {
            if a.get("id").and_then(Value::as_str) == Some(acct_id) {
                // 幂等守卫：已标 needs_relogin 且原因相同则跳过——新调用点在每请求的
                // identity 失败路径上，凭证失效期间高并发会每请求触发一次
                // 读池 JSON→整表写回（池锁串行化 + SQLite 写放大）
                let already = a.get("needs_relogin").and_then(Value::as_bool) == Some(true);
                let same_reason = a.get("relogin_reason").and_then(Value::as_str) == Some(reason);
                if already && same_reason {
                    already_marked = true;
                    continue;
                }
                a["needs_relogin"] = json!(true);
                a["relogin_reason"] = json!(reason);
                changed = true;
            }
        }
    }
    if changed {
        let _ = crate::store::docs::codearts_pool_save(&db, &pool);
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("[codearts] 账号 {acct_id} 已标记需重新登录（{reason}）"),
        );
    }
    // 告警在 changed 与 already_marked 两分支都要发：冷却记忆在 notify 内部
    // （kv 时刻戳），不在本函数的 changed 落库里——去重命中轮不再写库但仍要
    // 保证至少推送过一次（推送失败不写冷却，下轮状态跃迁重试）。
    if changed || already_marked {
        crate::notify::notify_account_state(
            crate::notify::global_app(),
            &state.data_dir,
            acct_id,
            "needs_relogin",
            "CodeArts 账号需重新登录",
            &format!("账号 {acct_id}：{reason}。请重新登录，签到已跳过该账号（网关请求对其会报错；重新登录或续期恢复后徽标自动清除）"),
        );
    }
}

/// CodeArts 凭据（手写 Debug 脱敏，避免 derive 把任何密钥片段打进日志）。
///
/// 两种来源共存：
/// - 手工 AK/SK（`credential_source="manual"`）：长期密钥，无 security_token；
/// - OAuth（`credential_source="oauth"`）：PKCE+DPoP 换取的一次性 AK/SK +
///   security_token + refresh_token，到期前静默续期。
///
/// 所有敏感字段明文唯一驻留 vault（ns=codearts），DB 恒占位空串。
#[derive(Clone)]
pub struct CodeartsCreds {
    pub ak: String,
    pub sk: String,
    /// STS 临时安全令牌（OAuth 模式必填；手工 AK/SK 为空）
    pub security_token: String,
    /// 凭据到期时间（Unix 秒；0 = 未知/长期）
    pub expires_at: i64,
    /// 静默续期用 refresh_token（OAuth 模式）
    pub refresh_token: String,
    /// 静默续期用 PKCE code_verifier（OAuth 模式）
    pub code_verifier: String,
    /// 静默续期用 DPoP P-256 私钥（PKCS#8 PEM，OAuth 模式）
    pub dpop_key_pem: String,
    /// 来源标记："manual" | "oauth"（仅展示/分流，不含密钥）
    pub credential_source: String,
}

impl Default for CodeartsCreds {
    fn default() -> Self {
        Self {
            ak: String::new(),
            sk: String::new(),
            security_token: String::new(),
            expires_at: 0,
            refresh_token: String::new(),
            code_verifier: String::new(),
            dpop_key_pem: String::new(),
            credential_source: String::new(),
        }
    }
}

impl CodeartsCreds {
    /// 手工 AK/SK 构造函数（保持其他模块既有调用）。
    pub fn new(ak: impl Into<String>, sk: impl Into<String>) -> Self {
        Self {
            ak: ak.into(),
            sk: sk.into(),
            credential_source: "manual".into(),
            ..Default::default()
        }
    }

    /// 凭据是否可用于签名（ak/sk 两侧均非空白）。
    pub fn is_valid(&self) -> bool {
        !self.ak.trim().is_empty() && !self.sk.trim().is_empty()
    }

    /// 是否为 OAuth 临时凭据（需带 security_token 参与签名）。
    pub fn is_oauth(&self) -> bool {
        self.credential_source == "oauth" || !self.security_token.is_empty()
    }

    /// 距过期是否进入续期窗口（提前 30 分钟；0/unknown 视为无需续期）。
    pub fn needs_refresh(&self, lead_secs: i64) -> bool {
        if self.expires_at <= 0 {
            return false;
        }
        self.expires_at.saturating_sub(chrono::Utc::now().timestamp()) <= lead_secs
    }

    /// 凭据是否**此刻仍可签名**（未到期；expires_at 未知视为可用）。
    /// 续期失败时据此判断能否沿用旧凭据：STS 临时凭据在到期前一直有效，
    /// 续期只是提前准备，失败不该让一个还能用的账号直接掉线。
    pub fn usable_now(&self) -> bool {
        self.is_valid()
            && (self.expires_at <= 0 || self.expires_at > chrono::Utc::now().timestamp())
    }
}

impl std::fmt::Debug for CodeartsCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = |s: &str| if s.is_empty() { "" } else { "**" };
        f.debug_struct("CodeartsCreds")
            .field("ak", &mask(&self.ak))
            .field("sk", &mask(&self.sk))
            .field("security_token", &mask(&self.security_token))
            .field("refresh_token", &mask(&self.refresh_token))
            .field("code_verifier", &mask(&self.code_verifier))
            .field("dpop_key_pem", &mask(&self.dpop_key_pem))
            .field("expires_at", &self.expires_at)
            .field("credential_source", &self.credential_source)
            .finish()
    }
}

// ── 账号 id ─────────────────────────────────────────────────────────────────

/// 稳定账号 id：`ca-` + sha256("{ak}:{sk}") 前 12 位小写 hex。
/// 同 AK/SK 稳定同 id（防重复入池）；不含任何明文片段。
pub fn account_id_of(ak: &str, sk: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{ak}:{sk}").as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("ca-{}", &hex[..12])
}

/// OAuth 账号稳定 id：`ca-o-` + sha256(稳定标识) 前 12 位小写 hex。
/// OAuth 凭据是一次性的（每次登录 AK/SK 都变），不能用 AK/SK 派生 id，
/// 改用上游稳定 user_id；无 user_id 时回退 domain_id。
///
/// **不再回退 refresh_token**：refresh_token 会被上游轮换，用它派生 id 会在
/// 凭据轮换后产生新 id —— 同一账号被当成新账号重复入池（旧账号凭据失效但
/// 池内条目残留）。user_id 与 domain_id 均缺失时返回 Err，由调用方决定重试
/// 还是放弃入池。
pub fn oauth_account_id_of(user_id: &str, domain_id: &str) -> Result<String, String> {
    let seed = if !user_id.trim().is_empty() {
        format!("u:{user_id}")
    } else if !domain_id.trim().is_empty() {
        format!("d:{domain_id}")
    } else {
        return Err("无法确定账号稳定标识（user_id 与 domain_id 均为空）".into());
    };
    let mut h = Sha256::new();
    h.update(seed.as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("ca-o-{}", &hex[..12]))
}

// ── token store（vault 收敛 + DB 占位）──────────────────────────────────────

/// token store 整表读改写互斥：load→merge→save 非原子，签到/积分/导入多通道
/// 并发写会互相覆盖丢更新；进程内全局锁串行化表级读改写（仅本地 IO）。
static TOKEN_STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// DB token store 记录里的敏感字段（明文唯一驻留 vault，DB 恒占位空串）。
/// OAuth 模式下 refresh_token/verifier/dpop 私钥同样是敏感字段，一并占位。
const SENSITIVE_KEYS: [&str; 6] = [
    "ak", "sk", "security_token", "refresh_token", "code_verifier", "dpop_key_pem",
];

/// 宽容取字符串（兼容 ak/access_key/accessKey、sk/secret_key/secretKey 候选键）。
fn s_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

fn cred_from(v: Option<&Value>) -> CodeartsCreds {
    match v.filter(|x| x.is_object()) {
        Some(rec) => CodeartsCreds {
            ak: s_of(crate::fs_utils::dig(rec, &["ak", "access_key", "accessKey", "access_key_id"])),
            sk: s_of(crate::fs_utils::dig(rec, &["sk", "secret_key", "secretKey", "secret_access_key"])),
            security_token: s_of(crate::fs_utils::dig(rec, &["security_token", "securityToken", "x_security_token"])),
            expires_at: rec.get("expires_at").and_then(Value::as_i64).unwrap_or(0),
            refresh_token: s_of(crate::fs_utils::dig(rec, &["refresh_token", "refreshToken"])),
            code_verifier: s_of(crate::fs_utils::dig(rec, &["code_verifier", "codeVerifier"])),
            dpop_key_pem: s_of(crate::fs_utils::dig(rec, &["dpop_key_pem", "dpopKeyPem"])),
            credential_source: s_of(crate::fs_utils::dig(rec, &["credential_source"])),
        },
        None => CodeartsCreds::default(),
    }
}

/// 从 vault 读取指定账号的明文凭据（ns=codearts，键为账号 id）。
/// vault 不可用 / 无记录 → 返回空凭据（上层按 permanent_auth 处理，fail-secure）。
fn vault_creds(data_dir: &std::path::Path, account_id: &str) -> CodeartsCreds {
    let Some(sec) = crate::vault::ns_get(data_dir, "codearts", account_id) else {
        return CodeartsCreds::default();
    };
    cred_from(Some(&sec))
}

/// 生效凭证：优先读 vault(ns=codearts) 明文（明文唯一驻留地）；vault 无记录时
/// 回退 DB 行明文作为 legacy 迁移兜底（迁移前旧数据），下次 save_token 会收敛。
pub fn effective_creds(
    data_dir: &std::path::Path,
    account_id: &str,
) -> Result<CodeartsCreds, String> {
    let db = crate::store::db(data_dir);
    let store = crate::store::docs::codearts_token_store_load(&db);
    let row = store
        .get("tokens")
        .and_then(|t| t.get(account_id))
        .cloned();
    // vault 明文优先（正常路径）；为空再回退 DB 残留明文（legacy）
    let mut creds = vault_creds(data_dir, account_id);
    let legacy = cred_from(row.as_ref());
    if creds.ak.is_empty() {
        creds.ak = legacy.ak.clone();
    }
    if creds.sk.is_empty() {
        creds.sk = legacy.sk.clone();
    }
    if creds.security_token.is_empty() {
        creds.security_token = legacy.security_token.clone();
    }
    if creds.expires_at == 0 {
        creds.expires_at = legacy.expires_at;
    }
    if creds.refresh_token.is_empty() {
        creds.refresh_token = legacy.refresh_token.clone();
    }
    if creds.code_verifier.is_empty() {
        creds.code_verifier = legacy.code_verifier.clone();
    }
    if creds.dpop_key_pem.is_empty() {
        creds.dpop_key_pem = legacy.dpop_key_pem.clone();
    }
    if creds.credential_source.is_empty() {
        creds.credential_source = legacy.credential_source;
    }
    // P1（issue #316）：vault 落库失败期间，进程内缓存持有更新的凭据
    //（vault 残存旧 refresh_token 已被上游一次性消耗）——优先返回缓存新值，
    // 消除「内存新/磁盘旧」分叉引发的下一轮 1806 误标。纯内存判定，热路径零 I/O。
    if let Some(pending) = pending_creds_newer(data_dir, account_id, creds.expires_at) {
        return Ok(pending);
    }
    Ok(creds)
}

/// 生效凭证 + 静默续期：OAuth 凭据距到期 ≤30min 时用 refresh_token 换新并落 vault；
/// 手工 AK/SK（无 refresh 材料）与未到期凭据直接返回。所有上游热路径统一走此函数，
/// 确保 OAuth 账号无需再次打开浏览器。
pub fn ensure_fresh_creds(data_dir: &std::path::Path, account_id: &str) -> Result<CodeartsCreds, String> {
    ensure_fresh_creds_with_lead(data_dir, account_id, 30 * 60)
}

/// `ensure_fresh_creds` 的可调提前量版本：`lead_secs` 为续期窗口（距到期多少秒
/// 内开始续期）。调度器兜底刷新任务传 7h（窗口 > 6h 调度间隔保证必命中），否则
/// 兜底任务拿 30min 窗口去撞 6h 间隔，形同虚设。
pub fn ensure_fresh_creds_with_lead(
    data_dir: &std::path::Path,
    account_id: &str,
    lead_secs: i64,
) -> Result<CodeartsCreds, String> {
    // 快路径：未到续期窗口的绝大多数请求不进临界区
    let initial = effective_creds(data_dir, account_id)?;
    if !initial.is_oauth() || !initial.needs_refresh(lead_secs) {
        return Ok(initial);
    }
    // 按账号串行化续期（H-1 同构）：并发请求排队后重读，后到者直接拿刚写入的新凭据，
    // 避免 refresh_token 轮转下重复续期导致一方失效。
    let lock = refresh_lock_for(account_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let creds = effective_creds(data_dir, account_id)?;
    if !creds.needs_refresh(lead_secs) {
        return Ok(creds);
    }
    // 跨进程续期互斥：GUI 与 CLI 计划任务同刻续期同账号时，双方各持陈旧快照、
    // 用同一 refresh_token 各自轮换——先到者成功消耗 token，后到者被上游拒绝并
    // 误标 needs_relogin（STS5.1806 事故同型，只是发生在轮换 API 上）。
    // 抢锁失败 → 重读 vault（他进程可能刚轮换完写回，vault 侧 mtime 重载会拿到
    // 新 refresh_token）：能用就直接用；仍需续期且已过期 → 按暂态交调度器重试。
    let (cross, lock_fail) = CrossProcLock::try_acquire(
        data_dir,
        &format!("renew-{account_id}"),
        8_000,
    );
    if cross.is_none() {
        let again = effective_creds(data_dir, account_id)?;
        if !again.needs_refresh(lead_secs) {
            return Ok(again);
        }
        if again.usable_now() {
            return Ok(again);
        }
        return Err(format!(
            "{TRANSIENT_ERR_TAG} 续期锁被其他进程持有（{lock_fail}），稍后重试"
        ));
    }
    // 跨进程锁拿到后必须重读凭据（而非沿用锁前快照）：等待间隙他进程可能已
    // 轮换 refresh_token 并写回 vault——旧 refresh_token 已被上游一次性消耗，
    // 拿旧值续期必 invalid_grant，且旧凭据恰好过期时会被误标永久失效。
    let creds = effective_creds(data_dir, account_id)?;
    if creds.refresh_token.is_empty() || creds.code_verifier.is_empty() || creds.dpop_key_pem.is_empty() {
        return Err(format!("{NEEDS_RELOGIN_TAG} CodeArts OAuth 凭据缺少续期材料，请重新登录"));
    }
    // 续期失败不得一票否决：STS 临时凭据在 expires_at 之前一直可签名，
    // 提前 30 分钟续期只是「提前准备」，换新失败说明不了当前凭据已失效。
    // 修复前这里直接 `?` 上抛 → 一个还剩 20 分钟有效的健康账号被判死，
    // 用户侧表现为「CodeArts 反代突然全挂」，而真实原因只是 refresh_token
    // 被别处用过一次（STS5.1806）。
    match crate::tasks::codearts_oauth::refresh_credential(&creds) {
        Ok(next) => match save_token_with_retry(data_dir, account_id, &next) {
            Ok(()) => {
                // P1 收敛 + P3 清徽标（issue #316）：落库成功即清 pending 缓存；
                // 续期成功清除「需重新登录」徽标——徽标此前只有人工重登路径清除，
                // 误标（如落库分叉引发的下轮 1806）后会永久滞留 true。
                clear_pending_creds(data_dir, account_id);
                clear_relogin_badge(data_dir, account_id);
                Ok(next)
            }
            Err(e) => {
                // P1（issue #316）：落库失败不再静默分叉。旧 refresh_token 已被
                // 上游一次性消耗，vault 残存旧值下一轮续期必 1806 误标需重登。
                // 新凭据暂存进程内缓存：effective_creds 优先返回缓存新值（本进程
                // 请求不断、且不会拿旧 token 去续期），下次续期落库成功即清除收敛。
                // 跨进程残余（审查 M2）：他进程无本缓存，仍可能读 vault 旧值续期
                // →1806 误标；自愈路径真实存在——误标不影响 checkin/usage/credits
                // 每日路径的 ensure_fresh 调用，本进程（持 pending）续期成功落库后
                // clear_relogin_badge 清除徽标，最长 1 天闭环，无死路。
                stash_pending_creds(data_dir, account_id, next.clone());
                crate::fs_utils::app_log(
                    data_dir,
                    &format!("CodeArts 续期凭据写入 vault 失败（重试耗尽，新凭据已暂存内存缓存保本进程可用，请检查加密存储）: {e}"),
                );
                Ok(next)
            }
        },
        Err(e) => {
            if creds.usable_now() {
                let left = creds.expires_at - chrono::Utc::now().timestamp();
                crate::fs_utils::app_log(
                    data_dir,
                    &format!("CodeArts 续期失败但旧凭据仍有效（剩余 {left}s），本轮沿用: {e}"),
                );
                Ok(creds)
            } else if is_transient_err(&e) {
                // 已过期 + 暂态失败（网络抖动/服务端 5xx）：不能升级为永久失效——
                // 一次断网不等于 refresh_token 失效，网络恢复后续期即可自愈。
                // 保持暂态语义交调度器 30min 冷却重试（错误原文已带 TRANSIENT 前缀）。
                Err(e)
            } else {
                // 确实已过期且续期被永久拒绝（refresh_token 被拒/一次性轮换已消耗）：
                // 重试无解，标记永久失效让上层提示重新登录，而不是当暂态反复重试
                Err(format!("{NEEDS_RELOGIN_TAG} {e}；请重新登录 CodeArts 账号"))
            }
        }
    }
}

/// 每账号续期互斥锁（进程内，Arc 共享；账号删除不主动回收，条目数随账号量有界）。
static REFRESH_LOCKS: OnceLock<Mutex<std::collections::HashMap<String, std::sync::Arc<Mutex<()>>>>> =
    OnceLock::new();

fn refresh_lock_for(account_id: &str) -> std::sync::Arc<Mutex<()>> {
    let map = REFRESH_LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(account_id.to_string())
        .or_insert_with(|| std::sync::Arc::new(Mutex::new(())))
        .clone()
}

/// 池徽标写入的进程级全局互斥（issue #316）：`mark_needs_relogin` 与
/// `clear_relogin_badge` 都是整池读改写。`AppState.codearts_pool_lock` 是实例级
/// 锁，调度器/CLI 各建独立 AppState 时互不互斥——补一把进程内全局锁防互相覆盖。
fn pool_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 清除账号「需重新登录」徽标（issue #316 P3）：续期成功落库后调用。
///
/// 此前徽标只有人工路径会清（OAuth 重登 / AK-SK 重录），续期成功不清——
/// 一旦徽标被误标（如 vault 落库分叉引发的下一轮 STS5.1806），即使续期已
/// 自愈也永久滞留 true：账号被调度跳过、看板持续告警，只能人工重录清除。
/// 幂等：徽标本为 false 时不写库（续期成功是常态路径，避免写放大）。
pub fn clear_relogin_badge(data_dir: &std::path::Path, acct_id: &str) {
    let _guard = pool_write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::db(data_dir);
    let mut pool = crate::store::docs::codearts_pool_load_checked(&db)
        .unwrap_or_else(|_| crate::store::docs::codearts_pool_load(&db));
    let mut changed = false;
    if let Some(accounts) = pool.get_mut("accounts").and_then(Value::as_array_mut) {
        for a in accounts.iter_mut() {
            if a.get("id").and_then(Value::as_str) == Some(acct_id)
                && a.get("needs_relogin").and_then(Value::as_bool) == Some(true)
            {
                a["needs_relogin"] = json!(false);
                a["relogin_reason"] = json!("");
                changed = true;
            }
        }
    }
    if changed {
        let _ = crate::store::docs::codearts_pool_save(&db, &pool);
        crate::fs_utils::app_log(
            data_dir,
            &format!("[codearts] 账号 {acct_id} 续期成功落库，已清除「需重新登录」徽标"),
        );
    }
}

/// pending 凭据缓存（issue #316 P1）：续期成功但 vault 落库失败时，新凭据
///（refresh_token 已轮转，vault 残存旧值必被上游拒绝）暂存于此。键：
/// data_dir → account_id（测试临时目录互不串扰；仅内存，进程重启丢失后
/// 由「重新录入可恢复」的人工路径兜底）。
fn pending_creds_map() -> &'static Mutex<HashMap<String, HashMap<String, CodeartsCreds>>> {
    static PENDING: OnceLock<Mutex<HashMap<String, HashMap<String, CodeartsCreds>>>> =
        OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stash_pending_creds(data_dir: &std::path::Path, account_id: &str, creds: CodeartsCreds) {
    let mut map = pending_creds_map().lock().unwrap_or_else(|e| e.into_inner());
    map.entry(data_dir.to_string_lossy().to_string())
        .or_default()
        .insert(account_id.to_string(), creds);
}

/// 取 pending 缓存中比 `vault_expires_at` 新的凭据；缓存值已陈旧（vault 已有
/// 更新凭据，如用户重新登录）时顺手清除。纯内存无 I/O——读路径不在此处补
/// 落库（vault 写锁竞争时会阻塞请求），收敛统一走下一轮续期落库成功路径。
/// 账号删除由 remove_token 同步清缓存（防「已删账号幽灵凭据」命中）。
fn pending_creds_newer(
    data_dir: &std::path::Path,
    account_id: &str,
    vault_expires_at: i64,
) -> Option<CodeartsCreds> {
    let mut map = pending_creds_map().lock().unwrap_or_else(|e| e.into_inner());
    let key = data_dir.to_string_lossy().to_string();
    let inner = map.get_mut(&key)?;
    let stale = match inner.get(account_id) {
        Some(c) if c.expires_at > vault_expires_at => return Some(c.clone()),
        // 陈旧 / vault 同样新：缓存失去意义，清除（防账号删除后残留）
        Some(_) => true,
        None => false,
    };
    if stale {
        inner.remove(account_id);
    }
    None
}

fn clear_pending_creds(data_dir: &std::path::Path, account_id: &str) {
    let mut map = pending_creds_map().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(inner) = map.get_mut(&data_dir.to_string_lossy().to_string()) {
        inner.remove(account_id);
    }
}

/// `save_token` 带退避重试（issue #316 P1）：vault 写锁是全局单锁（四池共用，
/// 高频池长期占锁时单次等待也可能超时）。退避 1s/2s/4s 共 4 次尝试覆盖锁
/// 竞争消退窗口；全部失败返回最后一次错误。仅在续期路径调用（低频），
/// 不在请求热路径。
///
/// 最坏持锁时长（审查 M1）：重试期间持有 per-account refresh 锁与跨进程
/// renew 锁可达 ~2min（4 次 × 30s vault 等待 + 7s sleep），本进程该账号的
/// 后续请求会在 refresh 锁上排队。他进程 renew 抢锁失败走「重读 vault 沿用/
/// 暂态上报」分支，不会误判永久失效——残余影响仅延迟放大。vault 系统性
/// 故障（非锁竞争）时每次尝试快速失败，总耗时 ≈ 7s。
fn save_token_with_retry(
    data_dir: &std::path::Path,
    id: &str,
    creds: &CodeartsCreds,
) -> Result<(), String> {
    const RETRY_DELAYS_MS: [u64; 4] = [0, 1_000, 2_000, 4_000];
    let mut last = String::new();
    for (attempt, delay_ms) in RETRY_DELAYS_MS.iter().enumerate() {
        if *delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(*delay_ms));
        }
        match save_token(data_dir, id, creds) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e;
                if attempt + 1 < RETRY_DELAYS_MS.len() {
                    crate::fs_utils::app_log(
                        data_dir,
                        &format!(
                            "CodeArts 续期凭据写入 vault 失败（第 {}/{} 次尝试，退避重试）: {last}",
                            attempt + 1,
                            RETRY_DELAYS_MS.len()
                        ),
                    );
                }
            }
        }
    }
    Err(last)
}

/// 写凭证：敏感字段进 vault（ns=codearts），DB token store 落占位行(ak/sk="")。
/// 顺序保证：vault 写入成功才落 DB；vault 失败时 DB 完全不动
///（否则会把未收敛的明文写进 SQLite，红线倒退）。
pub fn save_token(
    data_dir: &std::path::Path,
    id: &str,
    creds: &CodeartsCreds,
) -> Result<(), String> {
    let _guard = TOKEN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // ① vault 先写（失败直接返回，DB 保持原状）；全部敏感字段明文唯一驻留 vault
    let entry = json!({
        "ak": creds.ak,
        "sk": creds.sk,
        "security_token": creds.security_token,
        "expires_at": creds.expires_at,
        "refresh_token": creds.refresh_token,
        "code_verifier": creds.code_verifier,
        "dpop_key_pem": creds.dpop_key_pem,
        "credential_source": creds.credential_source,
    });
    crate::vault::ns_set(data_dir, "codearts", id, &entry).map_err(|e| {
        format!("CodeArts 凭据加密存储失败（数据库未改动，重新录入可恢复）: {e}")
    })?;
    // ② DB 落占位行（整表读改写，保留其他账号未知字段）
    let db = crate::store::db(data_dir);
    let mut store = crate::store::docs::codearts_token_store_load(&db);
    if !store.is_object() {
        store = json!({});
    }
    let obj = store.as_object_mut().unwrap();
    obj.insert("version".into(), json!(1));
    let tokens = obj.entry("tokens").or_insert_with(|| json!({}));
    let tokens_obj = tokens
        .as_object_mut()
        .ok_or_else(|| "token store 结构异常（tokens 非对象）".to_string())?;
    let mut rec = tokens_obj.get(id).cloned().unwrap_or_else(|| json!({}));
    if let Some(rm) = rec.as_object_mut() {
        for k in SENSITIVE_KEYS {
            rm.insert(k.to_string(), json!(""));
        }
        // 非敏感存在标记：DB 的 ak/sk 恒占位，commands 层判断 has_credential
        // 不能靠 ak 非空，应读此字段（或查 vault）；值不含任何密钥片段。
        rm.insert("credential_source".into(), json!("vault"));
        // 非敏感到期时间（issue #236）：续期链路（ensure_fresh_creds_with_lead →
        // save_token）是唯一恒写点，DB 占位行带上 expires_at 后账号列表命令
        // 无需读 vault 即可展示续期后的最新到期时间（旧值只存在池表，永不更新）
        rm.insert("expires_at".into(), json!(creds.expires_at));
        rm.insert("updated_at".into(), json!(crate::fs_utils::now_iso()));
    }
    tokens_obj.insert(id.to_string(), rec);
    crate::store::docs::codearts_token_store_save(&db, &store)
}

/// 删除凭证：先落 DB 摘行（成功才清 vault），避免「库里还在、密钥已删」悬挂态。
pub fn remove_token(data_dir: &std::path::Path, id: &str) -> Result<(), String> {
    let _guard = TOKEN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // pending 缓存同步清除（issue #316 审查 L1）：vault/DB 已删而缓存仍持有
    // 该账号凭据时，effective_creds 会因缓存 expires_at > 0 优先命中「已删
    // 账号」的幽灵凭据（仅内存残留、无调用方，但语义上应随删除立即消失）
    clear_pending_creds(data_dir, id);
    // 必须读 DB 原始占位表，不可走 vault 回填后的整表（会把其他账号明文重新落库）
    let db = crate::store::db(data_dir);
    let mut store = crate::store::docs::codearts_token_store_load(&db);
    if let Some(t) = store.get_mut("tokens").and_then(Value::as_object_mut) {
        t.remove(id);
    }
    crate::store::docs::codearts_token_store_save(&db, &store)?;
    crate::vault::ns_remove(data_dir, "codearts", id);
    Ok(())
}

/// 启动迁移：DB 中残留的 ak/sk 明文收敛进 vault + DB 占位化（幂等，无明文时零写入）。
pub fn migrate_token_store(data_dir: &std::path::Path) -> Result<(), String> {
    let _guard = TOKEN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::db(data_dir);
    let mut store = crate::store::docs::codearts_token_store_load(&db);
    let Some(tokens) = store.get_mut("tokens").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let ids: Vec<String> = tokens.keys().cloned().collect();
    let mut dirty = false;
    for id in ids {
        let plain = cred_from(tokens.get(&id));
        if plain.ak.is_empty() && plain.sk.is_empty() {
            continue;
        }
        let mut entry = crate::vault::ns_get(data_dir, "codearts", &id)
            .unwrap_or_else(|| json!({}));
        if let Some(em) = entry.as_object_mut() {
            if !plain.ak.is_empty() {
                em.insert("ak".into(), json!(plain.ak));
            }
            if !plain.sk.is_empty() {
                em.insert("sk".into(), json!(plain.sk));
            }
        }
        crate::vault::ns_set(data_dir, "codearts", &id, &entry)?;
        if let Some(rm) = tokens.get_mut(&id).and_then(Value::as_object_mut) {
            for k in SENSITIVE_KEYS {
                rm.insert(k.to_string(), json!(""));
            }
        }
        dirty = true;
    }
    if dirty {
        crate::store::docs::codearts_token_store_save(&db, &store)?;
    }
    Ok(())
}

// ── 跨进程互斥（Windows 命名 Mutex；RAII 释放）────────────────────────────

/// 跨进程锁获取失败描述（字符串化，调用方直接拼日志/事件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockFail {
    /// CreateMutexW 内核错误码（锁机制不可用，非他方占用）
    CreateFailed(u32),
    /// 对方持有中，等待超时（真占用，幂等跳过无损失）
    Busy,
    /// WaitForSingleObject 内核错误码
    WaitFailed(u32),
}

impl LockFail {
    pub fn describe(&self) -> String {
        match self {
            Self::CreateFailed(e) => format!("锁创建失败（Win32 err={e}，非他方占用）"),
            Self::Busy => "他方进程持有中（等待超时）".to_string(),
            Self::WaitFailed(e) => format!("锁等待系统失败（Win32 err={e}）"),
        }
    }
}

/// 跨进程锁持有句柄（RAII：Drop 释放；进程崩溃由 OS 回收 Mutex）。
/// 显式 !Send（PhantomData，对齐 qoder_common 同名结构）：ReleaseMutex 要求由
/// 获得所有权的线程调用，跨线程释放是静默失败（返回 false 不报错）→ 后续
/// 竞争者全部假 busy。句柄绝不可移动到其他线程；未来若需跨线程，须改为
/// 线程内重新获取而非移动。
#[cfg(windows)]
pub struct CrossProcLock {
    handle: windows_sys::Win32::Foundation::HANDLE,
    /// 仅占类型（零大小），使 Self 不实现 Send
    _not_send: std::marker::PhantomData<*mut ()>,
}

#[cfg(windows)]
impl CrossProcLock {
    /// 尝试在 wait_ms 内获取命名互斥体：
    /// 成功 → (Some(guard), "")；失败 → (None, 原因字符串)。
    /// 锁名单段点分 `Global\AIWorkAssistant.codearts.{scope}.{data_dir哈希前16}`：
    /// ⚠ 内核对象命名空间下无中间目录，多段路径（`Global\a\b\c`）会恒报 err=3，
    /// 故 scope 必须是单段名（如 "checkin"/"credits"）。
    pub fn try_acquire(
        data_dir: &std::path::Path,
        scope: &str,
        wait_ms: u64,
    ) -> (Option<Self>, String) {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let mut h = Sha256::new();
        h.update(data_dir.to_string_lossy().as_bytes());
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let name: Vec<u16> = format!(
            "Global\\AIWorkAssistant.codearts.{scope}.{}",
            &hex[..16]
        )
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
        // SAFETY：name 以 NUL 结尾；CreateMutexW 不拥有调用方内存
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            return (None, LockFail::CreateFailed(err).describe());
        }
        // SAFETY：handle 由 CreateMutexW 返回且非 null
        let waited = unsafe { WaitForSingleObject(handle, wait_ms.min(u32::MAX as u64) as u32) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            // ABANDONED：前持有进程崩溃，所有权已转移给本进程——正常获取
            (Some(Self { handle, _not_send: std::marker::PhantomData }), String::new())
        } else {
            let fail = if waited == WAIT_TIMEOUT {
                LockFail::Busy
            } else {
                LockFail::WaitFailed(unsafe { GetLastError() })
            };
            let reason = fail.describe();
            unsafe { CloseHandle(handle) };
            (None, reason)
        }
    }
}

#[cfg(windows)]
impl Drop for CrossProcLock {
    fn drop(&mut self) {
        // 仅 CloseHandle 不 Release 时：若他方尚持打开句柄，所有权仍挂本线程 → 后续
        // 竞争者全部超时假 busy；故先 ReleaseMutex 再 CloseHandle。
        unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(self.handle) };
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
    }
}

/// 非 Windows 平台占位（项目仅 Windows 发布，保 CI 单测可编译）。
#[cfg(not(windows))]
pub struct CrossProcLock;

#[cfg(not(windows))]
impl CrossProcLock {
    pub fn try_acquire(
        _data_dir: &std::path::Path,
        _scope: &str,
        _wait_ms: u64,
    ) -> (Option<Self>, String) {
        (Some(Self), String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oauth_creds(expires_at: i64) -> CodeartsCreds {
        CodeartsCreds {
            ak: "AK".into(),
            sk: "SK".into(),
            security_token: "ST".into(),
            expires_at,
            refresh_token: "rt".into(),
            code_verifier: "cv".into(),
            dpop_key_pem: "pem".into(),
            credential_source: "oauth".into(),
        }
    }

    /// 续期窗口内的凭据**仍是可用凭据**：STS 在到期前一直能签名。
    /// 修复前 ensure_fresh_creds 把「续期失败」等同于「账号失效」，
    /// 一个还剩 20 分钟的有效账号会被判死，网关整池掉线。
    #[test]
    fn usable_now_true_while_not_yet_expired() {
        let now = chrono::Utc::now().timestamp();
        // 还剩 20 分钟（已进 30 分钟续期窗口，但未过期）
        let c = oauth_creds(now + 20 * 60);
        assert!(c.needs_refresh(30 * 60), "应已进入续期窗口");
        assert!(c.usable_now(), "未过期就必须仍可用于签名");
    }

    #[test]
    fn usable_now_false_after_expiry() {
        let now = chrono::Utc::now().timestamp();
        assert!(!oauth_creds(now - 1).usable_now(), "已过期不得再用");
    }

    /// expires_at 未知（0）= 长期凭据，视为可用
    #[test]
    fn usable_now_treats_unknown_expiry_as_usable() {
        assert!(oauth_creds(0).usable_now());
        // 但 ak/sk 为空仍然不可用
        let mut c = oauth_creds(0);
        c.ak.clear();
        assert!(!c.usable_now());
    }

    /// 永久失效 vs 暂态失败的标记必须互斥：网关据此决定「提示重登」还是「换号重试」
    #[test]
    fn transient_and_needs_relogin_errors_are_disjoint() {
        let transient = format!("{TRANSIENT_ERR_TAG} 网络抖动");
        let permanent = format!("{NEEDS_RELOGIN_TAG} refresh token 已被使用");
        assert!(is_transient_err(&transient));
        assert!(!is_needs_relogin_err(&transient));
        assert!(is_needs_relogin_err(&permanent));
        assert!(!is_transient_err(&permanent));
    }

    /// needs_refresh 与 usable_now 的边界关系：窗口内且未过期 = 两者皆真
    #[test]
    fn refresh_window_and_usability_are_independent() {
        let now = chrono::Utc::now().timestamp();
        let in_window = oauth_creds(now + 10 * 60);
        assert!(in_window.needs_refresh(30 * 60));
        assert!(in_window.usable_now());

        let fresh = oauth_creds(now + 6 * 3600);
        assert!(!fresh.needs_refresh(30 * 60));
        assert!(fresh.usable_now());
    }

    /// OAuth id 派生约束：user_id 优先、domain_id 兜底均稳定幂等；
    /// 两者皆空必须报错而非回退 refresh_token（refresh_token 会轮换，
    /// 回退它会在凭据轮换后让同一账号以新 id 重复入池）
    #[test]
    fn oauth_account_id_requires_stable_identity() {
        let by_uid = oauth_account_id_of("user-1", "").unwrap();
        let by_uid_again = oauth_account_id_of("user-1", "").unwrap();
        assert_eq!(by_uid, by_uid_again, "同 user_id 必须派生同 id");
        assert!(by_uid.starts_with("ca-o-"));

        let by_dom = oauth_account_id_of("", "domain-1").unwrap();
        assert_ne!(by_uid, by_dom, "user_id 与 domain_id 派生空间必须可区分");
        assert_eq!(by_dom, oauth_account_id_of("", "domain-1").unwrap());

        // user_id 优先于 domain_id：两者齐备时恒取 user_id
        assert_eq!(oauth_account_id_of("user-1", "domain-1").unwrap(), by_uid);

        assert!(oauth_account_id_of("", "").is_err(), "无稳定标识必须报错");
        assert!(oauth_account_id_of("  ", "").is_err(), "空白 user_id 视为缺失");
    }

    fn temp_state(tag: &str) -> AppState {
        let dir = std::env::temp_dir().join(format!("aiwork_cacommon_{tag}_{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("data"));
        AppState {
            data_dir: dir,
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            doubao_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    /// issue #311 修复 1：reason 入口归一 NEEDS_RELOGIN_TAG 前缀——refresh 链路
    /// 透传 ensure_fresh 的 Err 原文（带前缀），其余链路传 trim 后版本，精确等值
    /// 去重恒 miss，永久失效账号每轮刷新重复整池读写 + 重复日志（带/不带前缀
    /// 交替出现）。归一后两种形态必须等值去重，且落库 reason 不带内部标签。
    #[test]
    fn mark_needs_relogin_normalizes_tag_prefix_and_dedups() {
        let st = temp_state("relogin_dedup");
        let store = crate::store::db(&st.data_dir);
        let _ = crate::store::docs::codearts_pool_save(
            &store,
            &serde_json::json!({"accounts": [{"id": "ca-dedup-1", "needs_relogin": false}]}),
        );
        let detail = "CodeArts 续期失败（HTTP 400）：{\"error_code\":\"STS5.1806\"}";
        let body = format!("{detail}；请重新登录 CodeArts 账号");
        // refresh 链路形态：ensure_fresh Err 原文带前缀
        mark_needs_relogin(&st, "ca-dedup-1", &format!("{NEEDS_RELOGIN_TAG} {body}"));
        let pool = crate::store::docs::codearts_pool_load(&store);
        assert_eq!(pool["accounts"][0]["needs_relogin"], serde_json::json!(true));
        let first = pool["accounts"][0]["relogin_reason"].as_str().unwrap().to_string();
        assert!(!first.starts_with(NEEDS_RELOGIN_TAG), "落库 reason 不得带内部标签前缀");

        // 其余链路形态：trim 后无前缀（调用点未 trim_start 的残留空格也要归一）
        mark_needs_relogin(&st, "ca-dedup-1", &format!(" {body}"));
        let pool = crate::store::docs::codearts_pool_load(&store);
        assert_eq!(
            pool["accounts"][0]["relogin_reason"].as_str().unwrap(),
            first,
            "归一后同文必须去重命中，不得覆盖首次 reason 重复落库"
        );

        // 原因变化：正常重置
        mark_needs_relogin(&st, "ca-dedup-1", "凭据缺少续期材料（refresh_token/verifier/DPoP key）");
        let pool = crate::store::docs::codearts_pool_load(&store);
        assert_eq!(
            pool["accounts"][0]["relogin_reason"],
            serde_json::json!("凭据缺少续期材料（refresh_token/verifier/DPoP key）"),
            "reason 变化应正常重置"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// issue #316 P1：pending 缓存取值语义——比 vault 新则返回（读路径幂等
    /// 不消费）；vault 更新（用户重登）后回落 None 且陈旧缓存被顺手清除；
    /// 显式清除（续期落库成功路径）后不再命中。
    #[test]
    fn pending_creds_newer_semantics() {
        // 键仅参与缓存分桶，无需真实存在的目录
        let dir = std::path::Path::new("aiwork_cacommon_pending_test_key");
        let now = chrono::Utc::now().timestamp();
        let old = oauth_creds(now + 600);
        let new = oauth_creds(now + 3600);

        stash_pending_creds(dir, "ca-p1", new.clone());
        assert_eq!(
            pending_creds_newer(dir, "ca-p1", old.expires_at).unwrap().expires_at,
            new.expires_at,
            "落库失败期间必须优先返回缓存新凭据"
        );
        assert!(
            pending_creds_newer(dir, "ca-p1", old.expires_at).is_some(),
            "取值不得消费缓存（读路径幂等，可重复命中）"
        );

        // vault 侧更新：缓存陈旧，回落 None 且被顺手清除
        assert!(pending_creds_newer(dir, "ca-p1", new.expires_at + 1).is_none());
        assert!(
            pending_creds_newer(dir, "ca-p1", old.expires_at).is_none(),
            "陈旧缓存必须已被清除，不得再次命中"
        );

        // 续期落库成功的收敛路径：显式清除后不再命中
        stash_pending_creds(dir, "ca-p1", new);
        clear_pending_creds(dir, "ca-p1");
        assert!(pending_creds_newer(dir, "ca-p1", 0).is_none());
    }

    /// issue #316 P3：续期成功清徽标——needs_relogin=true 的账号被置回 false
    /// 并清空 reason；无关账号不受影响；幂等重复调用安全。
    #[test]
    fn clear_relogin_badge_clears_only_marked_account() {
        let st = temp_state("clear_badge");
        let store = crate::store::db(&st.data_dir);
        let _ = crate::store::docs::codearts_pool_save(
            &store,
            &serde_json::json!({"accounts": [
                {"id": "ca-b1", "needs_relogin": true, "relogin_reason": "STS5.1806"},
                {"id": "ca-b2", "needs_relogin": false}
            ]}),
        );
        clear_relogin_badge(&st.data_dir, "ca-b1");
        let pool = crate::store::docs::codearts_pool_load(&store);
        assert_eq!(pool["accounts"][0]["needs_relogin"], serde_json::json!(false));
        assert_eq!(pool["accounts"][0]["relogin_reason"], serde_json::json!(""));
        assert_eq!(
            pool["accounts"][1]["needs_relogin"],
            serde_json::json!(false),
            "无关账号不得被波及"
        );

        // 幂等：重复调用（徽标本为 false）安全，整池不变
        clear_relogin_badge(&st.data_dir, "ca-b1");
        let pool = crate::store::docs::codearts_pool_load(&store);
        assert_eq!(pool["accounts"][0]["needs_relogin"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }
}
