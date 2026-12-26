//! CodeArts OAuth 凭据定时刷新兜底（对齐 qoder_refresh）。
//!
//! 现有 `ensure_fresh_creds` 为「用时惰性刷新」（请求前临期才刷，窗口 30min）：
//! 应用长开但用户不触发请求时，凭证可能静默过期；且 30min 窗口太短，一旦
//! refresh_token 因他进程争抢被消耗（STS5.1806「has been used」），健康账号
//! 立即掉线。本任务后台兜底：
//! - 调度间隔可配 1..=6h，默认 1h（issue #236），遍历池内 OAuth 账号，提前 7h
//!   窗口执行续期（窗口 > 间隔上限保证必命中）；
//! - 跨进程互斥：安装版调度 tick 与 CLI `--task-run` 同刻刷新同账号会以同一
//!   refresh_token 轮换，后到者拿到失效 token 被误标 needs_relogin（实测事故根因）；
//! - 永久失败（refresh_token 被拒/无续期材料）：落池 needs_relogin 徽标，停止
//!   无效重试；暂态失败（网络/服务端）返 Err 交调度器 30min 冷却后重试。
//! 空池空转；单账号失败不阻塞其余账号。

use serde_json::{json, Value};

use crate::state::AppState;

use super::codearts_common;

/// 惰性刷新窗口（小时）：必须大于调度间隔上限 6h，保证任一兜底 tick 落在窗口内。
/// 对 OAuth STS 临时凭据（有效期数小时）用 7h 意味着「到期前 7h 就开始续」——
/// 比用时惰性 30min 提前得多，留足重试余量。
const LAZY_HOURS: i64 = 7;

/// 标记账号需重新登录：已提取到 codearts_common::mark_needs_relogin（pub），
/// 供签到/用量/积分/目录各任务命中 NEEDS_RELOGIN 时共用落库。

/// 单账号续期结果分类（供计数与提示）
enum RenewOutcome {
    /// 凭据已刷新并落库
    Refreshed,
    /// 未到窗口 / 手工 AK/SK（无需刷新）
    Fresh,
    /// 暂态失败（网络/服务端/vault）：可重试
    Transient,
    /// 永久失败（refresh_token 被拒 / 缺材料）：需重新登录
    Permanent(String),
}

/// 按指定惰性窗口续期单账号（调度任务与 CLI 共用核心）。
fn renew_account(state: &AppState, acct_id: &str) -> RenewOutcome {
    let data_dir = &state.data_dir;
    let initial = match codearts_common::effective_creds(data_dir, acct_id) {
        Ok(c) => c,
        Err(e) => {
            // vault 系统性故障凭证读空：暂态，不得标记永久需重登
            crate::fs_utils::app_log(data_dir, &format!("[codearts] 账号 {acct_id} 凭证读取失败: {e}"));
            return RenewOutcome::Transient;
        }
    };
    if !initial.is_oauth() {
        return RenewOutcome::Fresh; // 手工 AK/SK 长期有效，无需续期
    }
    let lead = LAZY_HOURS * 3600;
    if !initial.needs_refresh(lead) && initial.expires_at > 0 {
        return RenewOutcome::Fresh;
    }
    if initial.refresh_token.is_empty()
        || initial.code_verifier.is_empty()
        || initial.dpop_key_pem.is_empty()
    {
        return RenewOutcome::Permanent("凭据缺少续期材料（refresh_token/verifier/DPoP key）".into());
    }
    // 进程内互斥（`ensure_fresh_creds` 用同一把锁，避免与请求热路径并发刷新）。
    // 传与门槛一致的 7h 窗口（否则内部 30min 窗口小于外部间隔上限 6h，兜底落空）。
    let creds = match codearts_common::ensure_fresh_creds_with_lead(data_dir, acct_id, lead) {
        Ok(c) => c,
        Err(e) => {
            // ensure_fresh_creds 仅在「旧凭据也已过期」时才 Err（未过期时沿用旧凭据）。
            // 错误分类：暂态（网络抖动/续期锁争抢）绝不能 mark_needs_relogin 永久写池——
            // 修复前不看标签一律按 Permanent 处理，一次断网/锁竞争把健康账号永久禁用。
            if codearts_common::is_transient_err(&e) {
                crate::fs_utils::app_log(
                    data_dir,
                    &format!("[codearts] 账号 {acct_id} 凭证刷新暂态失败（30min 后重试）: {e}"),
                );
                return RenewOutcome::Transient;
            }
            return RenewOutcome::Permanent(e);
        }
    };
    // 真的换了新凭据（到期时间推后）才算 refreshed
    if creds.expires_at > initial.expires_at {
        RenewOutcome::Refreshed
    } else {
        RenewOutcome::Fresh
    }
}

/// 调度器/CLI 共用入口：全池凭证兜底刷新
pub fn run_task(state: &AppState) -> Result<Value, String> {
    // 跨进程互斥：6h 调度 tick 与 schtasks CLI 同刻双进程刷新同账号会互相
    // 消耗一次性 refresh_token（STS5.1806）。抢锁失败幂等跳过。
    let (_cross, lock_fail) = codearts_common::CrossProcLock::try_acquire(
        &state.data_dir,
        "refresh",
        3_000,
    );
    let Some(_cross) = _cross else {
        let reason = lock_fail;
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!("[codearts] 凭证刷新未执行（{reason}），本轮幂等跳过"),
        );
        return Ok(json!({ "ok": true, "skipped": format!("{reason}，本轮幂等跳过"), "skipped_busy": true }));
    };

    let db = crate::store::db(&state.data_dir);
    let pool = crate::store::docs::codearts_pool_load_checked(&db)
        .map_err(|e| format!("CodeArts 账号池读取失败: {e}"))?;
    let accounts: Vec<Value> = pool
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if accounts.is_empty() {
        return Ok(json!({ "ok": true, "skipped": "无 CodeArts 账号" }));
    }

    let mut refreshed = 0u32;
    let mut transient = 0u32;
    let mut permanent = 0u32;
    let mut skipped_relogin = 0u32;
    for a in &accounts {
        let Some(id) = a.get("id").and_then(Value::as_str) else {
            continue;
        };
        // issue #311：永久失效账号（needs_relogin 已置位）直接跳过——重登前
        // 每轮续期必然失败，真发请求只会消耗上游调用并重复写库/打标；重新登录
        // 置位清除徽标后自然重新参与续期。徽标与 relogin_reason 由
        // mark_needs_relogin 落库，本任务只在状态变化时留痕（不再重复打标）。
        if a.get("needs_relogin").and_then(Value::as_bool) == Some(true) {
            skipped_relogin += 1;
            continue;
        }
        match renew_account(state, id) {
            RenewOutcome::Refreshed => refreshed += 1,
            RenewOutcome::Fresh => {}
            RenewOutcome::Transient => transient += 1,
            RenewOutcome::Permanent(reason) => {
                permanent += 1;
                codearts_common::mark_needs_relogin(state, id, &reason);
            }
        }
    }
    if transient > 0 {
        return Err(format!(
            "CodeArts 凭证刷新：{refreshed} 成功 / {transient} 暂态失败 / {permanent} 需重登（共 {} 账号，30 分钟后重试）",
            accounts.len()
        ));
    }
    Ok(json!({
        "ok": true,
        "accounts": accounts.len(),
        "refreshed": refreshed,
        "failed": 0,
        "needs_relogin": permanent,
        "skipped_relogin": skipped_relogin,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 惰性窗口必须大于调度间隔（6h），保证兜底 tick 必命中
    #[test]
    fn lazy_window_covers_schedule_interval() {
        assert!(LAZY_HOURS > 6, "LAZY_HOURS={LAZY_HOURS} 未覆盖 6h 调度间隔");
    }
}
