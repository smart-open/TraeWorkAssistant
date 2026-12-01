//! CodeArts 积分命令域：积分查询（带缓存）/ 历史快照读取。
//! Web 化改造：async 命令壳删除——cmd_bridge handler 统一 spawn_blocking，
//! 此处保留同步函数（阻塞 ureq 网络请求在工作线程执行，不占 async worker）。

use serde_json::Value;

use crate::state::AppState;
use crate::tasks::codearts_credits;

/// 积分查询（user_id=Some 单账号 / None 全池；fresh=true 跳过缓存）。
pub fn codearts_credits_fetch(
    state: &AppState,
    user_id: Option<String>,
    fresh: Option<bool>,
) -> Result<Value, String> {
    codearts_credits::fetch_credits(state, user_id.as_deref(), fresh.unwrap_or(false))
}

/// 积分每日快照历史（365 天）。
/// 返回 {snapshots:[...]} 包装形状——与 workbuddy/qoder 的 *_credits_history_list
/// 同一契约（wb 侧注释「形状与 usage_fallback 读取侧一致」）；此前返裸数组，
/// 三平台契约分裂，前端被迫按平台特判。
pub fn codearts_credits_history_list(state: &AppState) -> Result<Value, String> {
    let snapshots =
        crate::store::docs::codearts_credits_history_load(&crate::store::db(&state.data_dir));
    Ok(serde_json::json!({ "snapshots": snapshots }))
}
