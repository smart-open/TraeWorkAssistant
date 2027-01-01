//! API 服务网关管理命令（自 src-tauri/src/commands/api_server.rs 平移，T5）。
//! server 单体中网关常驻运行（main.rs 启动即注册共享状态）：启停命令、托盘同步、
//! 运行时句柄（ApiServerRuntime）不平移；原句柄参数改经
//! `crate::api_server::runtime::gateway_shared()` 读全局注册的共享状态。

use crate::models::{ApiPoolFile, PoolStatus, RemainingCreditsFile};
use crate::state::AppState;

use crate::api_server::models_sync;
use crate::api_server::{ApiLogRecentResult, ApiLogger};

// ==================== 池管理命令 ====================

pub fn pool_list(state: &AppState) -> ApiPoolFile {
    // 统一走迁移入口：直读 kv_get 会落 serde default（旧共享字段已退役），
    // 保证未启动服务时 pool_list 展示与启动热应用取值一致
    crate::api_server::runtime::load_pool_file(&state.data_dir)
}

/// 各池「账号保留剩余积分」生效值（issue #91 per-pool 化，纯函数便于单测）：
/// 本池显式值（Some）优先；None = 未单独设置，跟随全局 dispatch_policy.reserve_credits
/// （存量迁移口径：默认取原全局配置）；负值防御归零（0 = 关闭本池过滤）
pub(crate) fn effective_reserve(pool: Option<f64>, global: f64) -> f64 {
    pool.unwrap_or(global).max(0.0)
}

/// 清除某池「账号保留剩余积分」显式值，恢复跟随全局 dispatch_policy.reserve_credits
/// （issue #91 per-pool 化）：pool_set 的 None = 保留原值语义与「未设置」编码撞车，
/// 显式值一经设置无法经 pool_set 清除（前端 null 双语义）——本命令补上显式清除入口。
/// R1 fail-closed：读基线走严格版，读失败放弃写；POOL_CFG_LOCK 互斥对齐 pool_set 写点。
/// 未知池名 Err 拒绝（防调用方拼写漂移）。返回清除后的生效值（follow_global），
/// 供前端 toast 回显。
pub fn pool_reserve_reset(state: &AppState, pool: String) -> Result<f64, String> {
    // 池名合法性校验（写侧字段选择用 if/else 直接改，避免 match 分支闭包生命周期）
    match pool.as_str() {
        "trae" | "buddy" | "qoder" | "buddy-ai" | "codearts" => {}
        other => return Err(format!("未知资源池: {other}")),
    };
    let _cfg = crate::api_server::runtime::api_pool_cfg_lock();
    let mut pool_file = crate::api_server::runtime::load_pool_file_checked(&state.data_dir)?;
    let field = match pool.as_str() {
        "trae" => &mut pool_file.trae_reserve_credits,
        "buddy" => &mut pool_file.wb_reserve_credits,
        "qoder" => &mut pool_file.qoder_reserve_credits,
        "buddy-ai" => &mut pool_file.buddy_ai_reserve_credits,
        // 上方白名单已拦未知池名，此臂实际只可能是 "codearts"（二轮复审 L5：防御
        // 性兜底收敛到唯一合法值，防未来白名单扩项时静默错写 codearts 字段）
        _ => &mut pool_file.codearts_reserve_credits,
    };
    let existed = field.is_some();
    *field = None;
    if existed {
        crate::store::db(&state.data_dir).kv_set("api_pool", &pool_file)?;
    }
    drop(_cfg);
    // 热应用（配置锁外，对齐 pool_set）：运行中网关恢复该池跟随全局值；
    // 网关未注册时 no-op（启动装配按池文件 None 跟随全局，runtime build_shared 已同口径）
    if let Some(shared) = crate::api_server::runtime::gateway_shared() {
        let reserve_global =
            crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits;
        match pool.as_str() {
            "trae" => shared.pool.set_reserve_credits(reserve_global),
            "buddy" => shared.wb_pool.set_reserve_credits(reserve_global),
            "qoder" => shared.qoder_pool.set_reserve_credits(reserve_global),
            "buddy-ai" => shared.buddy_ai_pool.set_reserve_credits(reserve_global),
            "codearts" => shared.codearts_pool.set_reserve_credits(reserve_global),
            _ => unreachable!("field 映射已校验池名"),
        }
    }
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!(
            "[api_pool] {pool} 池保留积分显式值已清除，恢复跟随全局 dispatch_policy（显式值原先在位: {existed}）"
        ),
    );
    Ok(crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits)
}

/// pool_set 字段合并（纯函数，便于单测）：未传（None）保留 existing 原值，传值覆盖。
/// 注意 strategy/wb_strategy 的显式空串是合法值（"跟随默认"语义），与 None（未传）区分；
/// group_ids 显式空数组 = 清空分组，None = 保留（语义与其他字段统一）。
fn merge_pool_set(
    existing: &ApiPoolFile,
    uids: Vec<String>,
    strategy: Option<String>,
    wb_strategy: Option<String>,
    group_ids: Option<Vec<String>>,
    wb_group_ids: Option<Vec<String>>,
    wb_enabled: Option<bool>,
    wb_default_thinking: Option<bool>,
    wb_tool_exec: Option<bool>,
    wb_bg_downgrade: Option<bool>,
    wb_longctx_downgrade: Option<bool>,
    wb_hedge_threshold_ms: Option<u64>,
    trae_account_concurrency_limit: Option<u32>,
    trae_pool_sticky_ttl_secs: Option<u64>,
    wb_sticky_ttl_secs: Option<u64>,
    // per-pool 三参数拆分（F-76②/F-77）：Trae/Buddy/Qoder 三池各自的并发上限与
    // 池粘性/会话粘性 TTL；None = 保留原值。旧共用参数 account_concurrency_limit /
    // pool_sticky_ttl_secs 已退役（Trae 池按默认值落地，不沿用旧共享值）
    trae_sticky_ttl_secs: Option<u64>,
    // Trae 池竞速对冲阈值毫秒（0 = 关闭）；None = 保留原值
    trae_hedge_threshold_ms: Option<u64>,
    wb_account_concurrency_limit: Option<u32>,
    wb_pool_sticky_ttl_secs: Option<u64>,
    qoder_account_concurrency_limit: Option<u32>,
    qoder_pool_sticky_ttl_secs: Option<u64>,
    qoder_sticky_ttl_secs: Option<u64>,
    wb_uids: Option<Vec<String>>,
    // Qoder 上游开关（p3-3）；None = 保留原值
    qoder_enabled: Option<bool>,
    // Qoder 竞速对冲阈值毫秒（F-80-余 v2，0 = 关闭）；None = 保留原值
    qoder_hedge_threshold_ms: Option<u64>,
    // Qoder 会话粘性开关（F-80-余 v2）；None = 保留原值
    qoder_sticky_enabled: Option<bool>,
    // Qwen3.8-Flash 免费活动倍率覆盖开关（issue #111）；None = 保留原值
    qoder_flash_free_rate: Option<bool>,
    // Qoder 池入池白名单（qd- 前缀账号 id）；None = 保留原值，
    // Some(list) = 覆盖（Qoder 页账号池勾选保存；空数组 = fail-open 全量入池）
    qoder_uids: Option<Vec<String>>,
    // Qoder 池分组筛选（共享分组 shg_ 前缀 id）；None = 保留原值
    qoder_group_ids: Option<Vec<String>>,
    // Qoder 池内调度策略；空串 = 跟随 Trae 池（wb_strategy 已改公平轮转专属默认，不在此列）；None = 保留原值
    qoder_strategy: Option<String>,
    trae_enabled: Option<bool>,
    // buddy-ai（国际版）显式会话粘性开关 + 池粘性 TTL（§4.2）；None = 保留原值
    buddy_ai_sticky_enabled: Option<bool>,
    buddy_ai_pool_sticky_ttl_secs: Option<u64>,
    // 各池账号保留剩余积分阈值（issue #91 per-pool 化）；None = 保留原值，
    // Some(v) = 覆盖本池显式值（0 = 关闭本池过滤；运行时 None 池跟随全局值）
    trae_reserve_credits: Option<f64>,
    wb_reserve_credits: Option<f64>,
    qoder_reserve_credits: Option<f64>,
    buddy_ai_reserve_credits: Option<f64>,
    codearts_reserve_credits: Option<f64>,
) -> ApiPoolFile {
    // Trae 池白名单剥离 wb- 前缀条目：WB 账号归属独立白名单 wb_enabled_uids，
    // 旧版混存于共享 enabled_uids（历史兼容形态），保存时迁移归位防丢失
    let trae_uids: Vec<String> = uids
        .into_iter()
        .filter(|u| !u.starts_with("wb-"))
        .collect();
    let wb_enabled_uids = wb_uids.unwrap_or_else(|| {
        // 未显式传 WB 白名单（如仅改 Trae 池配置的保存）：迁移 existing 中混存的
        // wb- 条目，避免 Trae 页保存把 Buddy 池成员清空
        let legacy: Vec<String> = existing
            .enabled_uids
            .iter()
            .filter(|u| u.starts_with("wb-"))
            .cloned()
            .collect();
        if existing.wb_enabled_uids.is_empty() && !legacy.is_empty() {
            legacy
        } else {
            existing.wb_enabled_uids.clone()
        }
    });
    ApiPoolFile {
        trae_enabled: trae_enabled.unwrap_or(existing.trae_enabled),
        enabled_uids: trae_uids,
        strategy: strategy.unwrap_or_else(|| existing.strategy.clone()),
        wb_strategy: wb_strategy.unwrap_or_else(|| existing.wb_strategy.clone()),
        group_ids: group_ids.unwrap_or_else(|| existing.group_ids.clone()),
        wb_group_ids: wb_group_ids.unwrap_or_else(|| existing.wb_group_ids.clone()),
        wb_enabled: wb_enabled.unwrap_or(existing.wb_enabled),
        wb_default_thinking: wb_default_thinking.unwrap_or(existing.wb_default_thinking),
        wb_tool_exec: wb_tool_exec.unwrap_or(existing.wb_tool_exec),
        wb_bg_downgrade: wb_bg_downgrade.unwrap_or(existing.wb_bg_downgrade),
        wb_longctx_downgrade: wb_longctx_downgrade.unwrap_or(existing.wb_longctx_downgrade),
        wb_hedge_threshold_ms: wb_hedge_threshold_ms.unwrap_or(existing.wb_hedge_threshold_ms),
        trae_account_concurrency_limit: trae_account_concurrency_limit
            .unwrap_or(existing.trae_account_concurrency_limit),
        trae_pool_sticky_ttl_secs: trae_pool_sticky_ttl_secs
            .unwrap_or(existing.trae_pool_sticky_ttl_secs),
        trae_sticky_ttl_secs: trae_sticky_ttl_secs.unwrap_or(existing.trae_sticky_ttl_secs),
        trae_hedge_threshold_ms: trae_hedge_threshold_ms
            .unwrap_or(existing.trae_hedge_threshold_ms),
        wb_sticky_ttl_secs: wb_sticky_ttl_secs.unwrap_or(existing.wb_sticky_ttl_secs),
        wb_account_concurrency_limit: wb_account_concurrency_limit
            .unwrap_or(existing.wb_account_concurrency_limit),
        wb_pool_sticky_ttl_secs: wb_pool_sticky_ttl_secs
            .unwrap_or(existing.wb_pool_sticky_ttl_secs),
        qoder_account_concurrency_limit: qoder_account_concurrency_limit
            .unwrap_or(existing.qoder_account_concurrency_limit),
        qoder_pool_sticky_ttl_secs: qoder_pool_sticky_ttl_secs
            .unwrap_or(existing.qoder_pool_sticky_ttl_secs),
        qoder_sticky_ttl_secs: qoder_sticky_ttl_secs.unwrap_or(existing.qoder_sticky_ttl_secs),
        wb_enabled_uids,
        qoder_enabled: qoder_enabled.unwrap_or(existing.qoder_enabled),
        qoder_enabled_uids: qoder_uids.unwrap_or_else(|| existing.qoder_enabled_uids.clone()),
        qoder_hedge_threshold_ms: qoder_hedge_threshold_ms
            .unwrap_or(existing.qoder_hedge_threshold_ms),
        qoder_sticky_enabled: qoder_sticky_enabled.unwrap_or(existing.qoder_sticky_enabled),
        qoder_flash_free_rate: qoder_flash_free_rate.unwrap_or(existing.qoder_flash_free_rate),
        qoder_group_ids: qoder_group_ids.unwrap_or_else(|| existing.qoder_group_ids.clone()),
        qoder_strategy: qoder_strategy.unwrap_or_else(|| existing.qoder_strategy.clone()),
        // 标签筛选不参与 merge_pool_set（pool_set 命令在 merge 后追加应用），原样保留
        trae_tag_ids: existing.trae_tag_ids.clone(),
        wb_tag_ids: existing.wb_tag_ids.clone(),
        qoder_tag_ids: existing.qoder_tag_ids.clone(),
        // buddy-ai 开关同 tag_ids 口径：pool_set 命令在 merge 后追加应用（热应用 AtomicBool）
        buddy_ai_enabled: existing.buddy_ai_enabled,
        buddy_ai_sticky_enabled: buddy_ai_sticky_enabled.unwrap_or(existing.buddy_ai_sticky_enabled),
        buddy_ai_pool_sticky_ttl_secs: buddy_ai_pool_sticky_ttl_secs
            .unwrap_or(existing.buddy_ai_pool_sticky_ttl_secs),
        // buddy-ai per-pool 三参数 + 分组/标签筛选：pool_set 命令在 merge 后追加应用
        buddy_ai_account_concurrency_limit: existing.buddy_ai_account_concurrency_limit,
        buddy_ai_sticky_ttl_secs: existing.buddy_ai_sticky_ttl_secs,
        buddy_ai_hedge_threshold_ms: existing.buddy_ai_hedge_threshold_ms,
        buddy_ai_group_ids: existing.buddy_ai_group_ids.clone(),
        buddy_ai_tag_ids: existing.buddy_ai_tag_ids.clone(),
        // buddy-ai 池内调度策略：pool_set 命令在 merge 后追加应用
        buddy_ai_strategy: existing.buddy_ai_strategy.clone(),
        // issue #213：伪流式/重试预算/keep-alive 间隔——pool_set merge 不消费这些
        // 字段（配置页接线在后续阶段），原样保留防往返丢失
        wb_pseudo_stream: existing.wb_pseudo_stream,
        buddy_ai_pseudo_stream: existing.buddy_ai_pseudo_stream,
        trae_pseudo_stream: existing.trae_pseudo_stream,
        pseudo_keepalive_secs: existing.pseudo_keepalive_secs,
        wb_retry_budget: existing.wb_retry_budget,
        buddy_ai_retry_budget: existing.buddy_ai_retry_budget,
        pseudo_ttft_fallback_secs: existing.pseudo_ttft_fallback_secs,
        // CodeArts 全套配置：pool_set 命令在 merge 后追加应用（同 buddy-ai 先例，
        // merge_pool_set 纯函数签名不动，存量单测零改动）
        codearts_enabled: existing.codearts_enabled,
        codearts_strategy: existing.codearts_strategy.clone(),
        codearts_enabled_uids: existing.codearts_enabled_uids.clone(),
        codearts_group_ids: existing.codearts_group_ids.clone(),
        codearts_tag_ids: existing.codearts_tag_ids.clone(),
        codearts_hedge_threshold_ms: existing.codearts_hedge_threshold_ms,
        codearts_sticky_enabled: existing.codearts_sticky_enabled,
        codearts_account_concurrency_limit: existing.codearts_account_concurrency_limit,
        codearts_pool_sticky_ttl_secs: existing.codearts_pool_sticky_ttl_secs,
        codearts_sticky_ttl_secs: existing.codearts_sticky_ttl_secs,
        // 各池保留积分阈值（issue #91 per-pool 化）：Some 覆盖本池显式值（含 0 = 关闭
        // 过滤），None = 保留原值（未设置池运行时跟随全局 dispatch_policy 值）
        trae_reserve_credits: trae_reserve_credits.or(existing.trae_reserve_credits),
        wb_reserve_credits: wb_reserve_credits.or(existing.wb_reserve_credits),
        qoder_reserve_credits: qoder_reserve_credits.or(existing.qoder_reserve_credits),
        buddy_ai_reserve_credits: buddy_ai_reserve_credits.or(existing.buddy_ai_reserve_credits),
        codearts_reserve_credits: codearts_reserve_credits.or(existing.codearts_reserve_credits),
    }
}

/// 批量设置池中的账号 UID 列表 + 调度策略 + 分组筛选（T10）+ WB 上游开关（T2.1）
/// + T5.3 默认深度思考 / T5.5 工具代执行 / T5.6③ 后台任务降级（未传字段保留原值）。
/// + F-76/F-77 热参数：长上下文降档 / 慢请求对冲阈值 / 账号并发上限 /
/// 池粘性 TTL / wb_sticky TTL（未传字段保留原值）。
/// 策略部分热应用：网关常驻运行（共享状态已注册）立即生效。
#[allow(clippy::too_many_arguments)]
pub fn pool_set(
    state: &AppState,
    uids: Vec<String>,
    strategy: Option<String>,
    wb_strategy: Option<String>,
    group_ids: Option<Vec<String>>,
    wb_group_ids: Option<Vec<String>>,
    wb_enabled: Option<bool>,
    wb_default_thinking: Option<bool>,
    wb_tool_exec: Option<bool>,
    wb_bg_downgrade: Option<bool>,
    wb_longctx_downgrade: Option<bool>,
    wb_hedge_threshold_ms: Option<u64>,
    trae_account_concurrency_limit: Option<u32>,
    trae_pool_sticky_ttl_secs: Option<u64>,
    wb_sticky_ttl_secs: Option<u64>,
    // per-pool 三参数拆分（F-76②/F-77，旧共用参数已退役）；None = 保留原值
    trae_sticky_ttl_secs: Option<u64>,
    // Trae 池竞速对冲阈值毫秒（0 = 关闭）；None = 保留原值
    trae_hedge_threshold_ms: Option<u64>,
    wb_account_concurrency_limit: Option<u32>,
    wb_pool_sticky_ttl_secs: Option<u64>,
    qoder_account_concurrency_limit: Option<u32>,
    qoder_pool_sticky_ttl_secs: Option<u64>,
    qoder_sticky_ttl_secs: Option<u64>,
    // Buddy 池入池白名单（wb- 前缀账号 id）；None = 保留原值（含旧数据迁移），
    // Some(list) = 覆盖（Buddy 页账号池勾选保存）
    wb_uids: Option<Vec<String>>,
    // Qoder 上游开关（p3-3）；None = 保留原值
    qoder_enabled: Option<bool>,
    // Qoder 竞速对冲阈值毫秒（0 = 关闭）；None = 保留原值
    qoder_hedge_threshold_ms: Option<u64>,
    // Qoder 会话粘性开关；None = 保留原值
    qoder_sticky_enabled: Option<bool>,
    // Qwen3.8-Flash 免费活动倍率覆盖开关（issue #111，默认开）；None = 保留原值
    qoder_flash_free_rate: Option<bool>,
    // Qoder 池入池白名单（qd- 前缀账号 id）；None = 保留原值，
    // Some(list) = 覆盖（Qoder 页账号池勾选保存；空数组 = fail-open 全量入池）
    qoder_uids: Option<Vec<String>>,
    // Qoder 池分组筛选（qoder_groups 分组 id）；None = 保留原值，
    // Some(list) = 覆盖（Qoder 页分组筛选保存；空数组 = 不限分组）
    qoder_group_ids: Option<Vec<String>>,
    // Qoder 池内调度策略；空串 = 跟随 Trae 池（wb_strategy 已改公平轮转专属默认，不在此列）；None = 保留原值
    qoder_strategy: Option<String>,
    // Trae 池参与调度开关（默认开）；None = 保留原值
    trae_enabled: Option<bool>,
    // buddy-ai（国际版）池上游开关（默认关，dispatch 显式开启制）；None = 保留原值
    buddy_ai_enabled: Option<bool>,
    // buddy-ai 显式会话粘性开关 + 池粘性 TTL（§4.2）；None = 保留原值
    buddy_ai_sticky_enabled: Option<bool>,
    buddy_ai_pool_sticky_ttl_secs: Option<u64>,
    // buddy-ai per-pool 三参数（并发上限 / 显式会话粘性 TTL / 竞速对冲阈值）；
    // None = 保留原值（对齐 Qoder 池同型参数）
    buddy_ai_account_concurrency_limit: Option<u32>,
    buddy_ai_sticky_ttl_secs: Option<u64>,
    buddy_ai_hedge_threshold_ms: Option<u64>,
    // buddy-ai 池分组/标签筛选；None = 保留原值，Some(list) = 覆盖
    buddy_ai_group_ids: Option<Vec<String>>,
    buddy_ai_tag_ids: Option<Vec<String>>,
    // buddy-ai 池内调度策略（空串 = 跟随 Trae 池）；None = 保留原值
    buddy_ai_strategy: Option<String>,
    // 各池共享标签筛选（tag_ 前缀 id）；None = 保留原值，Some(list) = 覆盖
    // （与分组筛选取交集，D5 池语义）
    trae_tag_ids: Option<Vec<String>>,
    wb_tag_ids: Option<Vec<String>>,
    qoder_tag_ids: Option<Vec<String>>,
    // CodeArts 池配置（阶段2）；None = 保留原值，merge 后追加应用
    codearts_enabled: Option<bool>,
    codearts_strategy: Option<String>,
    // 白名单参数名沿用各池 `*_uids` 口径（前端 codeartsUids → codearts_uids 自动映射）
    codearts_uids: Option<Vec<String>>,
    codearts_group_ids: Option<Vec<String>>,
    codearts_tag_ids: Option<Vec<String>>,
    codearts_account_concurrency_limit: Option<u32>,
    codearts_pool_sticky_ttl_secs: Option<u64>,
    codearts_sticky_ttl_secs: Option<u64>,
    codearts_hedge_threshold_ms: Option<u64>,
    codearts_sticky_enabled: Option<bool>,
    // 各池账号保留剩余积分阈值（issue #91 per-pool 化）；None = 保留原值，
    // Some(v) = 覆盖（0 = 关闭本池过滤；未设置池运行时跟随全局 dispatch_policy 值）
    trae_reserve_credits: Option<f64>,
    wb_reserve_credits: Option<f64>,
    qoder_reserve_credits: Option<f64>,
    buddy_ai_reserve_credits: Option<f64>,
    codearts_reserve_credits: Option<f64>,
) -> Result<(), String> {
    // 读-改-写互斥（审查 B1）：整文档覆盖写，防与其他写点并发时旧副本覆盖丢更新
    let _pool_cfg = crate::api_server::runtime::api_pool_cfg_lock();
    // R1 fail-closed（审查修复）：读改写基线走严格版读取——读失败上抛放弃写，
    // 绝不以 Default 为基线整键写回（否则 api_pool 全量配置覆盖丢失）
    let existing: ApiPoolFile = crate::api_server::runtime::load_pool_file_checked(&state.data_dir)?;
    let mut pool_file = merge_pool_set(
        &existing,
        uids,
        strategy,
        wb_strategy,
        group_ids,
        wb_group_ids,
        wb_enabled,
        wb_default_thinking,
        wb_tool_exec,
        wb_bg_downgrade,
        wb_longctx_downgrade,
        wb_hedge_threshold_ms,
        trae_account_concurrency_limit,
        trae_pool_sticky_ttl_secs,
        wb_sticky_ttl_secs,
        trae_sticky_ttl_secs,
        trae_hedge_threshold_ms,
        wb_account_concurrency_limit,
        wb_pool_sticky_ttl_secs,
        qoder_account_concurrency_limit,
        qoder_pool_sticky_ttl_secs,
        qoder_sticky_ttl_secs,
        wb_uids,
        qoder_enabled,
        qoder_hedge_threshold_ms,
        qoder_sticky_enabled,
        qoder_flash_free_rate,
        qoder_uids,
        qoder_group_ids,
        qoder_strategy,
        trae_enabled,
        buddy_ai_sticky_enabled,
        buddy_ai_pool_sticky_ttl_secs,
        trae_reserve_credits,
        wb_reserve_credits,
        qoder_reserve_credits,
        buddy_ai_reserve_credits,
        codearts_reserve_credits,
    );
    // 标签筛选在 merge 后追加应用（merge_pool_set 纯函数签名不动，存量单测零改动）：
    // 显式空数组 = 清空标签筛选，None = 保留
    if let Some(v) = trae_tag_ids {
        pool_file.trae_tag_ids = v;
    }
    if let Some(v) = wb_tag_ids {
        pool_file.wb_tag_ids = v;
    }
    if let Some(v) = qoder_tag_ids {
        pool_file.qoder_tag_ids = v;
    }
    // buddy-ai 开关在 merge 后追加应用（对齐 tag_ids 先例：merge_pool_set 纯函数
    // 签名不动，存量单测零改动）；运行中热应用到 AtomicBool
    if let Some(v) = buddy_ai_enabled {
        pool_file.buddy_ai_enabled = v;
    }
    // buddy-ai per-pool 三参数 + 分组/标签筛选（merge 后追加应用，对齐 buddy_ai_enabled
    // 与 tag_ids 先例：merge_pool_set 纯函数签名不动，存量单测零改动）
    if let Some(v) = buddy_ai_account_concurrency_limit {
        pool_file.buddy_ai_account_concurrency_limit = v;
    }
    if let Some(v) = buddy_ai_sticky_ttl_secs {
        pool_file.buddy_ai_sticky_ttl_secs = v;
    }
    if let Some(v) = buddy_ai_hedge_threshold_ms {
        pool_file.buddy_ai_hedge_threshold_ms = v;
    }
    if let Some(v) = buddy_ai_group_ids {
        pool_file.buddy_ai_group_ids = v;
    }
    if let Some(v) = buddy_ai_tag_ids {
        pool_file.buddy_ai_tag_ids = v;
    }
    // buddy-ai 池内调度策略（merge 后追加应用，对齐 buddy_ai_* 先例：
    // merge_pool_set 纯函数签名不动，存量单测零改动）
    if let Some(v) = buddy_ai_strategy {
        pool_file.buddy_ai_strategy = v;
    }
    // CodeArts 全套配置 merge 后追加应用（None = 保留原值）
    if let Some(v) = codearts_enabled {
        pool_file.codearts_enabled = v;
    }
    if let Some(v) = codearts_strategy {
        pool_file.codearts_strategy = v;
    }
    if let Some(v) = codearts_uids {
        pool_file.codearts_enabled_uids = v;
    }
    if let Some(v) = codearts_group_ids {
        pool_file.codearts_group_ids = v;
    }
    if let Some(v) = codearts_tag_ids {
        pool_file.codearts_tag_ids = v;
    }
    if let Some(v) = codearts_account_concurrency_limit {
        pool_file.codearts_account_concurrency_limit = v;
    }
    if let Some(v) = codearts_pool_sticky_ttl_secs {
        pool_file.codearts_pool_sticky_ttl_secs = v;
    }
    if let Some(v) = codearts_sticky_ttl_secs {
        pool_file.codearts_sticky_ttl_secs = v;
    }
    if let Some(v) = codearts_hedge_threshold_ms {
        pool_file.codearts_hedge_threshold_ms = v;
    }
    if let Some(v) = codearts_sticky_enabled {
        pool_file.codearts_sticky_enabled = v;
    }
    crate::store::db(&state.data_dir).kv_set("api_pool", &pool_file)?;
    drop(_pool_cfg); // 写回完成即释放；下方热应用段读内存值，不持配置锁
    // 热应用：网关运行中即改内存池策略（Buddy 池空 = 加权公平轮转 fair_rotation
    //（WB 专属默认，PR #187）；Qoder/buddy-ai 空 = 跟随 Trae 池，与启动逻辑一致）
    if let Some(shared) = crate::api_server::runtime::gateway_shared() {
        shared
            .pool
            .set_strategy(crate::api_server::pool::PoolStrategy::parse(&pool_file.strategy));
        shared.wb_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_wb(&pool_file.strategy, &pool_file.wb_strategy),
        );
        // Qoder 池策略热应用（空 = 跟随 Trae 池，与启动逻辑一致；wb_strategy
        // 已改公平轮转专属默认，不在此列）
        shared.qoder_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_qoder(&pool_file.strategy, &pool_file.qoder_strategy),
        );
        // buddy-ai 池策略热应用（空 = 跟随 Trae 池，与 Qoder 池同语义——
        // wb_strategy 已改公平轮转专属默认，不在此列）
        shared.buddy_ai_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_buddy_ai(
                &pool_file.strategy,
                &pool_file.buddy_ai_strategy,
            ),
        );
        // per-pool 三参数热应用（F-76②/F-77 拆分版）：并发上限 / 池粘性 TTL /
        // 显式会话粘性 TTL 三池各自生效
        shared
            .pool
            .set_concurrency_limit(pool_file.trae_account_concurrency_limit);
        shared
            .wb_pool
            .set_concurrency_limit(pool_file.wb_account_concurrency_limit);
        shared
            .qoder_pool
            .set_concurrency_limit(pool_file.qoder_account_concurrency_limit);
        shared
            .trae_sticky
            .set_explicit_ttl(pool_file.trae_sticky_ttl_secs as i64);
        // Trae 池竞速对冲阈值热应用（F-76③ 同构，per-pool 独立配置）
        shared.trae_hedge_threshold_ms.store(
            pool_file.trae_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.wb_sticky.set_explicit_ttl(pool_file.wb_sticky_ttl_secs as i64);
        shared
            .qoder_sticky
            .set_explicit_ttl(pool_file.qoder_sticky_ttl_secs as i64);
        // buddy-ai 池粘性 TTL + 显式会话粘性热应用（§4.2）
        shared.buddy_ai_pool_sticky_ttl_secs.store(
            pool_file.buddy_ai_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.buddy_ai_sticky_enabled.store(
            pool_file.buddy_ai_sticky_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // buddy-ai per-pool 三参数热应用（并发上限 / 显式会话粘性 TTL / 对冲阈值）
        shared
            .buddy_ai_pool
            .set_concurrency_limit(pool_file.buddy_ai_account_concurrency_limit);
        shared
            .buddy_ai_sticky
            .set_explicit_ttl(pool_file.buddy_ai_sticky_ttl_secs as i64);
        shared.buddy_ai_hedge_threshold_ms.store(
            pool_file.buddy_ai_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        // buddy-ai 上游开关热应用（dispatch 显式开启制）
        shared.buddy_ai_enabled.store(
            pool_file.buddy_ai_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.wb_longctx_downgrade.store(
            pool_file.wb_longctx_downgrade,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.wb_hedge_threshold_ms.store(
            pool_file.wb_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.trae_pool_sticky_ttl_secs.store(
            pool_file.trae_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.wb_pool_sticky_ttl_secs.store(
            pool_file.wb_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.qoder_pool_sticky_ttl_secs.store(
            pool_file.qoder_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Buddy 资源开关热应用（此前仅启动时读取，改动需重启服务生效）
        shared
            .wb_enabled
            .store(pool_file.wb_enabled, std::sync::atomic::Ordering::Relaxed);
        // Trae 池开关热应用（每池自管开关，默认开）
        shared.trae_enabled.store(
            pool_file.trae_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.wb_default_thinking.store(
            pool_file.wb_default_thinking,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared
            .wb_tool_exec
            .store(pool_file.wb_tool_exec, std::sync::atomic::Ordering::Relaxed);
        shared
            .wb_bg_downgrade
            .store(pool_file.wb_bg_downgrade, std::sync::atomic::Ordering::Relaxed);
        // Qoder 上游开关 + 竞速对冲阈值 + 会话粘性热应用（p3-3 / F-80-余 v2）
        shared
            .qoder_enabled
            .store(pool_file.qoder_enabled, std::sync::atomic::Ordering::Relaxed);
        shared.qoder_hedge_threshold_ms.store(
            pool_file.qoder_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.qoder_sticky_enabled.store(
            pool_file.qoder_sticky_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Qwen3.8-Flash 免费活动倍率覆盖热应用（issue #111）
        shared.qoder_flash_free_rate.store(
            pool_file.qoder_flash_free_rate,
            std::sync::atomic::Ordering::Relaxed,
        );
        // CodeArts 池策略/并发/开关热应用（阶段2）
        shared.codearts_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_codearts(
                &pool_file.strategy,
                &pool_file.codearts_strategy,
            ),
        );
        shared
            .codearts_pool
            .set_concurrency_limit(pool_file.codearts_account_concurrency_limit);
        shared.codearts_enabled.store(
            pool_file.codearts_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.codearts_sticky_enabled.store(
            pool_file.codearts_sticky_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.codearts_hedge_threshold_ms.store(
            pool_file.codearts_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared.codearts_pool_sticky_ttl_secs.store(
            pool_file.codearts_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        shared
            .codearts_sticky
            .set_explicit_ttl(pool_file.codearts_sticky_ttl_secs as i64);
        // 各池保留积分阈值热应用（issue #91 per-pool 化）：显式值优先，
        // 未设置（None）池跟随全局 dispatch_policy.reserve_credits——全局值取
        // save_policy 写盘后的最新值（与 dispatch_policy_set 热应用同一读法），
        // dispatch_policy 自带缓存，无读库开销
        let reserve_global =
            crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits;
        shared
            .pool
            .set_reserve_credits(effective_reserve(pool_file.trae_reserve_credits, reserve_global));
        shared.wb_pool.set_reserve_credits(effective_reserve(
            pool_file.wb_reserve_credits,
            reserve_global,
        ));
        shared
            .qoder_pool
            .set_reserve_credits(effective_reserve(pool_file.qoder_reserve_credits, reserve_global));
        shared.buddy_ai_pool.set_reserve_credits(effective_reserve(
            pool_file.buddy_ai_reserve_credits,
            reserve_global,
        ));
        shared
            .codearts_pool
            .set_reserve_credits(effective_reserve(pool_file.codearts_reserve_credits, reserve_global));
    }
    // 成员/分组热应用：此前仅策略/参数热生效，成员变更要求重启服务；
    // 现统一走凭据/成员变更联动热重载，保存账号池后立即生效
    crate::api_server::runtime::reload_pools_after_change(state);
    Ok(())
}

/// 返回运行中池的实时状态（冷却/积分等）；网关未注册时返回空数组
pub fn pool_status() -> Vec<PoolStatus> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.pool.status_list(),
        None => vec![],
    }
}

/// 返回运行中 WB 池的实时状态（F-77⑤ 可观测：含 per-account inflight 在途计数）；
/// 网关未注册时返回空数组
pub fn wb_pool_status() -> Vec<PoolStatus> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.wb_pool.status_list(),
        None => vec![],
    }
}

/// WB 池逐账号诊断（移植 main a64f0157..origin/main 批审查修复 #1，池管理页
/// 「一键恢复」配套）：透出 per-账号归因链（落库禁用/热禁用/硬冷却/积分过期/
/// 陈旧到期 fail-open），诊断面板止血动作据此区分恢复路径
pub fn wb_pool_diagnose() -> Vec<crate::api_server::pool::PoolDiagnosis> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.wb_pool.diagnose(),
        None => vec![],
    }
}

/// WB 池一键重新启用（池管理页止血配套）：按 uid 清除运行态热禁用标记
///（sync_disabled，禁用归因见 diagnose 的 disabled(<reason>) 分支），不动落库
/// 同步侧（disabled=true 属 needs_relogin 装配，重新 OAuth 后 sync 快照重建
/// 自然恢复）。三态契约：Ok(true)=已复位恢复调度；Ok(false)=本就健康/无运行态
/// 标记；Err=账号不在池内或属落库禁用（需重新登录，不可强启）
pub fn wb_pool_reenable(uid: String) -> Result<bool, String> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.wb_pool.clear_runtime_disabled_for(&uid),
        None => Err("网关未就绪".to_string()),
    }
}

/// 返回运行中 Qoder 池的实时状态（Qoder「资源调度」页可观测，含 per-account
/// inflight 在途计数）；网关未注册时返回空数组
pub fn qoder_pool_status() -> Vec<PoolStatus> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.qoder_pool.status_list(),
        None => vec![],
    }
}

/// 返回运行中 Buddy 国际版（buddy-ai）池的实时状态（全局 API 管理·API Keys
/// 调度配置候选 + 摘要卡可观测，含 per-account inflight 在途计数）；
/// 网关未注册时返回空数组
pub fn buddy_ai_pool_status() -> Vec<PoolStatus> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.buddy_ai_pool.status_list(),
        None => vec![],
    }
}

/// 返回运行中 CodeArts 池的实时状态（阶段2「资源调度」页可观测，含 per-account
/// inflight 在途计数）；服务未运行时返回空数组
pub fn codearts_pool_status() -> Vec<PoolStatus> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => shared.codearts_pool.status_list(),
        None => vec![],
    }
}

/// issue #289：模型级冷却快照（资源总览可观测）——当前冷却中的模型、剩余秒数、
/// 成因（queued 上游排队限流 / server 上游 5xx / timeout 首字超时）与最近探测
/// 时刻。冷却表为进程级内存态（重启清零、不落盘），快照直接读静态表，服务未
/// 运行时残留条目随窗口自然过期，无需运行时判空。
pub fn api_server_model_cooldowns() -> Vec<crate::api_server::qoder_route::ModelCooldownSnapshot> {
    crate::api_server::qoder_route::model_cooldown_snapshots()
}

/// 手动同步 CodeArts 模型目录（资源调度页「立即同步」按钮；与 scheduler/CLI 同款）。
pub fn codearts_catalog_sync(state: &AppState) -> Result<usize, String> {
    let out = crate::tasks::codearts_catalog::run_task(state)?;
    Ok(out.get("models").and_then(serde_json::Value::as_u64).unwrap_or(0) as usize)
}

// ==================== 池级指纹清洗开关（issue #158 P1-4，移植 main@be198af） ====================

/// 池级指纹清洗开关视图：`wb_sanitize`（wb + Trae 池共用）与 `qoder_sanitize`
/// （Qoder 池独立，池级风控画像分开治理）。清洗是防风控手段，默认恒开；
/// 网关未注册时返回错误（与 api_debug_toggle 同口径）——前端按加载失败
/// 置灰展示，避免「可点但保存必失败」的误导态（审查修复：此前回显默认值，
/// 置灰设计失效）
pub fn sanitize_switches_get() -> Result<serde_json::Value, String> {
    let shared = crate::api_server::runtime::gateway_shared()
        .ok_or_else(|| "API 服务未运行，开关不可用".to_string())?;
    Ok(serde_json::json!({
        "wb": shared.wb_sanitize.load(std::sync::atomic::Ordering::Relaxed),
        "qoder": shared
            .qoder_sanitize
            .load(std::sync::atomic::Ordering::Relaxed),
    }))
}

/// 池级指纹清洗开关热切换：仅改内存 AtomicBool，下一请求即生效，无持久化
/// （重启复位默认开——关清洗属临时排障手段，不做持久默认）
pub fn sanitize_switch_set(pool: &str, enabled: bool) -> Result<(), String> {
    let shared = crate::api_server::runtime::gateway_shared()
        .ok_or_else(|| "API 服务未运行，开关不可用".to_string())?;
    let (flag, label) = match pool {
        "wb" => (&shared.wb_sanitize, "wb/Trae"),
        "qoder" => (&shared.qoder_sanitize, "qoder"),
        "codearts" => (&shared.codearts_sanitize, "codearts"),
        other => return Err(format!("未知清洗开关池: {other}")),
    };
    flag.store(enabled, std::sync::atomic::Ordering::Relaxed);
    // 关清洗是排障动作（会重新暴露客户端指纹、可能触发渠道风控），落一行
    // app.log 留痕：事后复盘「何时关过哪个池」可查，无需依赖用户记忆
    crate::fs_utils::app_log(
        &shared.data_dir,
        &format!(
            "指纹清洗开关热切换：pool={label} enabled={enabled}（仅内存生效，网关重启复位为开启）"
        ),
    );
    Ok(())
}

// ==================== 伪流式开关 / 重试预算 / keep-alive 间隔（issue #213 S7） ====================

/// issue #213 P3-1a：伪流式相关配置持久化写回（api_pool kv）。
/// 持久化值作启动默认、运行时仍可临时改（Atomic 即时生效）、重启回持久化值。
/// 必须整函数持 POOL_CFG_LOCK：读盘最新值 → 字段覆写 → 整文档写回，与
/// pool_set / shared_groups / tags 三个写点互斥（B1 审查口径），防并发覆盖丢配置。
fn persist_pseudo_pool_fields(
    data_dir: &std::path::Path,
    apply: impl FnOnce(&mut ApiPoolFile),
) -> Result<(), String> {
    let _cfg = crate::api_server::runtime::api_pool_cfg_lock();
    // R1 fail-closed（审查修复）：读失败上抛放弃写，不以 Default 为基线整键写回
    let mut pf = crate::api_server::runtime::load_pool_file_checked(data_dir)?;
    apply(&mut pf);
    crate::store::db(data_dir).kv_set("api_pool", &pf)
}

/// 池级伪流式开关视图（issue #213）：`wb_pseudo_stream`（Buddy CN 档）与
/// `buddy_ai_pseudo_stream`（BuddyAI Intl 档独立灰度）。运行中回内存热切换值；
/// 服务未运行时回读持久化值（P3-1a：UI 可见启动默认，不再置灰误显默认关）
pub fn pseudo_stream_switches_get(state: &AppState) -> Result<serde_json::Value, String> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => Ok(serde_json::json!({
            "wb": shared
                .wb_pseudo_stream
                .load(std::sync::atomic::Ordering::Relaxed),
            "buddy_ai": shared
                .buddy_ai_pseudo_stream
                .load(std::sync::atomic::Ordering::Relaxed),
            "trae": shared
                .trae_pseudo_stream
                .load(std::sync::atomic::Ordering::Relaxed),
        })),
        None => {
            let pf = crate::api_server::runtime::load_pool_file(&state.data_dir);
            Ok(serde_json::json!({
                "wb": pf.wb_pseudo_stream,
                "buddy_ai": pf.buddy_ai_pseudo_stream,
                "trae": pf.trae_pseudo_stream,
            }))
        }
    }
}

/// 池级伪流式开关切换（issue #213 P3-1a）：内存 AtomicBool 即时生效 +
/// api_pool 持久化写回（重启保留）；持久化值作启动默认，运行时可随时改。
/// 服务未运行时仅持久化（启动即按该值装载），不再硬性拒绝
pub fn pseudo_stream_switch_set(state: &AppState, pool: &str, enabled: bool) -> Result<(), String> {
    let (label, data_dir) = match crate::api_server::runtime::gateway_shared() {
        Some(shared) => {
            let flag = match pool {
                "wb" => &shared.wb_pseudo_stream,
                "buddy_ai" => &shared.buddy_ai_pseudo_stream,
                "trae" => &shared.trae_pseudo_stream,
                other => return Err(format!("未知伪流式开关池: {other}")),
            };
            flag.store(enabled, std::sync::atomic::Ordering::Relaxed);
            (
                match pool {
                    "wb" => "wb",
                    "buddy_ai" => "buddy-ai",
                    "trae" => "trae",
                    _ => unreachable!("上方 match 已拒绝未知池"),
                },
                shared.data_dir.clone(),
            )
        }
        None => {
            // 服务未运行也要校验 pool（审查修复）：未知池此前会静默假成功
            //（不写任何字段却返回 Ok + 落「已切换」日志失真）
            if pool != "wb" && pool != "buddy_ai" && pool != "trae" {
                return Err(format!("未知伪流式开关池: {pool}"));
            }
            (
                match pool {
                    "wb" => "wb",
                    "buddy_ai" => "buddy-ai",
                    "trae" => "trae",
                    _ => unreachable!("上方已校验"),
                },
                state.data_dir.clone(),
            )
        }
    };
    let pool_key = pool.to_string();
    persist_pseudo_pool_fields(&data_dir, move |pf| match pool_key.as_str() {
        "wb" => pf.wb_pseudo_stream = enabled,
        "buddy_ai" => pf.buddy_ai_pseudo_stream = enabled,
        "trae" => pf.trae_pseudo_stream = enabled,
        _ => {}
    })?;
    crate::fs_utils::app_log(
        &data_dir,
        &format!("伪流式开关切换：pool={label} enabled={enabled}（即时生效，已持久化，重启保留）"),
    );
    Ok(())
}

/// 池级换号重试预算视图（issue #213 阶段2）：0 = 旧行为（重试机会 = 池内账号数）。
/// 运行中回内存热切换值；服务未运行时回读持久化值（P3-1a，同伪流式开关口径）
pub fn retry_budgets_get(state: &AppState) -> Result<serde_json::Value, String> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => Ok(serde_json::json!({
            "wb": shared.retry_budget(false),
            "buddy_ai": shared.retry_budget(true),
        })),
        None => {
            let pf = crate::api_server::runtime::load_pool_file(&state.data_dir);
            Ok(serde_json::json!({
                "wb": pf.wb_retry_budget,
                "buddy_ai": pf.buddy_ai_retry_budget,
            }))
        }
    }
}

/// 池级换号重试预算设置（issue #213 P3-1a）：内存 AtomicU32 即时生效 +
/// api_pool 持久化写回（重启保留）；与 hedge 阈值同档；pool ∈ {"wb", "buddy_ai"}。
/// 服务未运行时仅持久化（启动即按该值装载）
pub fn retry_budget_set(state: &AppState, pool: &str, value: u32) -> Result<(), String> {
    // clamp 对齐前端 UI（BuddyApiService/BuddyAiApiService 0-16）：防御直调
    // invoke 设置超大值使换号轮数失去上限（budget_exhausted 恒 false）
    let value = value.min(16);
    let data_dir = match crate::api_server::runtime::gateway_shared() {
        Some(shared) => {
            match pool {
                "wb" => shared
                    .wb_retry_budget
                    .store(value, std::sync::atomic::Ordering::Relaxed),
                "buddy_ai" => shared
                    .buddy_ai_retry_budget
                    .store(value, std::sync::atomic::Ordering::Relaxed),
                other => return Err(format!("未知重试预算池: {other}")),
            }
            shared.data_dir.clone()
        }
        None => {
            if pool != "wb" && pool != "buddy_ai" {
                return Err(format!("未知重试预算池: {pool}"));
            }
            state.data_dir.clone()
        }
    };
    let pool_key = pool.to_string();
    persist_pseudo_pool_fields(&data_dir, move |pf| match pool_key.as_str() {
        "wb" => pf.wb_retry_budget = value,
        "buddy_ai" => pf.buddy_ai_retry_budget = value,
        _ => {}
    })?;
    crate::fs_utils::app_log(
        &data_dir,
        &format!("重试预算设置：pool={pool} budget={value}（即时生效，已持久化，重启保留）"),
    );
    Ok(())
}

/// 伪流式等待期 keep-alive 间隔秒回显（0 = 关闭）。
/// 运行中回内存热切换值；服务未运行时回读持久化值（P3-1a，同伪流式开关口径）
pub fn pseudo_keepalive_get(state: &AppState) -> Result<u64, String> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => Ok(shared
            .pseudo_keepalive_secs
            .load(std::sync::atomic::Ordering::Relaxed)),
        None => Ok(crate::api_server::runtime::load_pool_file(&state.data_dir).pseudo_keepalive_secs),
    }
}

/// 伪流式等待期 keep-alive 间隔设置（秒；clamp 0–60，0 = 关闭）；
/// 内存 AtomicU64 即时生效 + api_pool 持久化写回（issue #213 P3-1a，重启保留）。
/// 服务未运行时仅持久化（启动即按该值装载）
pub fn pseudo_keepalive_set(state: &AppState, secs: u64) -> Result<(), String> {
    let clamped = secs.clamp(0, 60);
    let data_dir = match crate::api_server::runtime::gateway_shared() {
        Some(shared) => {
            shared
                .pseudo_keepalive_secs
                .store(clamped, std::sync::atomic::Ordering::Relaxed);
            shared.data_dir.clone()
        }
        None => state.data_dir.clone(),
    };
    persist_pseudo_pool_fields(&data_dir, |pf| pf.pseudo_keepalive_secs = clamped)?;
    crate::fs_utils::app_log(
        &data_dir,
        &format!("伪流式 keep-alive 间隔设置：secs={clamped}（即时生效，已持久化，重启保留）"),
    );
    Ok(())
}

/// 伪流式首字降级阈值秒回显（issue #213 P3-3；0 = 关闭降级）。
/// 运行中回内存热切换值；服务未运行时回读持久化值（同伪流式开关口径）
pub fn pseudo_ttft_fallback_get(state: &AppState) -> Result<u64, String> {
    match crate::api_server::runtime::gateway_shared() {
        Some(shared) => Ok(shared.ttft_fallback_secs()),
        None => Ok(crate::api_server::runtime::load_pool_file(&state.data_dir).pseudo_ttft_fallback_secs),
    }
}

/// 伪流式首字降级阈值设置（秒；clamp 0–60，0 = 关闭降级）：内存 AtomicU64
/// 即时生效 + api_pool 持久化写回（issue #213 P3-3，重启保留）。
/// 服务未运行时仅持久化（启动即按该值装载）
pub fn pseudo_ttft_fallback_set(state: &AppState, secs: u64) -> Result<(), String> {
    let clamped = secs.clamp(0, 60);
    let data_dir = match crate::api_server::runtime::gateway_shared() {
        Some(shared) => {
            shared
                .pseudo_ttft_fallback_secs
                .store(clamped, std::sync::atomic::Ordering::Relaxed);
            shared.data_dir.clone()
        }
        None => state.data_dir.clone(),
    };
    persist_pseudo_pool_fields(&data_dir, |pf| pf.pseudo_ttft_fallback_secs = clamped)?;
    crate::fs_utils::app_log(
        &data_dir,
        &format!("伪流式首字降级阈值设置：secs={clamped}（即时生效，已持久化，重启保留；0 = 关闭降级）"),
    );
    Ok(())
}

/// 网关运行中回写 Trae 池积分快照（issue #67，移植 main@36d628f）：
/// refresh_remaining_credits 刷新后调用，让 expire_first 等策略基于最新积分选号。
/// 此前刷新只写库不回写池，秃号内存中 credits>0 永远 selectable、粘性/策略持续
/// 命中同一账号。网关未注册（启动早期）时 no-op；仅回写 Trae 池（WB/Qoder 池积分
/// 随各自 sync_* 数据链走，不适用）。
/// docker 适配：main 版取 `Mutex<Option<ApiServerRuntime>>` 句柄；server 单体网关
/// 常驻运行，改经 `gateway_shared()` 读全局注册的共享状态。
/// `fresh_uids`（移植 main a64f0157 审查问题1 逐 uid 门控）：本轮真实采集成功的
/// uid 集合。Some 时快照仅回写这些 uid——pool 侧 update_credits_snapshot 对命中
/// 的每个 uid 无条件拨新 credits_fetched_at，把「本轮查询失败、余额未变」的账号
/// 也判「新鲜」会让 reserve 过滤 fail-open（陈旧余额持续可取号），与 impl 侧
/// updated_at 的 ok_count 门控同口径；None = 不过滤（既有调用面语义保留）。
pub fn push_credits_if_running(
    state: &AppState,
    fresh_uids: Option<&std::collections::BTreeSet<String>>,
) {
    let Some(shared) = crate::api_server::runtime::gateway_shared() else {
        return;
    };
    let credits_file: RemainingCreditsFile =
        crate::store::docs::remaining_credits_load(&crate::store::db(&state.data_dir));
    // 三键拨新（issue #109）：此前只拨余额两键，credits_expire_at 钉死在装配时刻——
    // 网关启动后新登录/新刷新的账号池内 expire=None，被 expire_first
    // 「有过期时间者优先」恒压（调度持续命中带旧到期信息的老账号，新会话同样命中）；
    // 充值续期后的新到期也进不了池，旧值已过期的账号甚至被 selectable 整体排除。
    // 积分与到期均对齐 apply_pool_snapshot 装配口径：优先 general 表，到期用
    // merge_pool_expire_times（general 优先、混合口径兜底），池状态与重启后一致
    let expire_times = crate::api_server::runtime::merge_pool_expire_times(&credits_file);
    let pool_snapshot: std::collections::HashMap<String, (f64, Option<i64>)> = credits_file
        .credits
        .iter()
        .filter(|(uid, _)| fresh_uids.is_none_or(|s| s.contains(*uid)))
        .map(|(uid, c)| {
            (
                uid.clone(),
                (
                    credits_file.general.get(uid).copied().unwrap_or(*c),
                    expire_times.get(uid).copied(),
                ),
            )
        })
        .collect();
    shared.pool.update_credits_snapshot(&pool_snapshot);
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务池积分回写(运行期): n={}{}",
            pool_snapshot.len(),
            fresh_uids
                .map(|s| format!(
                    "（本轮采集成功 {} / 快照 {}，失败 uid 不拨新）",
                    s.len(),
                    credits_file.credits.len()
                ))
                .unwrap_or_default(),
        ),
    );
}

/// 池配置一致性巡检（PR #187 移植，docker 适配版）：每 60s 对比「DB 侧装配指纹 ↔
/// 运行池指纹」，不一致则整池热重载（apply_pool_snapshot 全量重建，与
/// reload_pools_after_change 同路径）。
///
/// 兜底场景：扫码入池 / 导入 / token 失效标记等未触发热重载的写库路径——
/// 网关内存快照滞后于 DB（新账号零请求、失效账号仍被派单）。
///
/// docker 适配：main 版按 Tauri runtime 句柄检测服务停止（runtime 取空 N tick 自退）；
/// server 单体网关常驻运行、gateway_shared 为 OnceLock 注册后不撤销，进程退出即
/// 线程随之终止，无需自退逻辑，仅保留原子闸门防重复拉起。
/// 退避逻辑保留：热重载后指纹仍未复现一致（疑似口径漂移）时跳过若干轮再重试，
/// 防每 60s 无限全量重建
pub fn spawn_pool_reconciler(state: AppState) {
    const RECONCILE_INTERVAL_SECS: u64 = 60;
    // 热重载未收敛退避 tick 数（审查修复）：重载后指纹仍未复现一致时跳过
    // 若干轮再重试，防口径漂移场景下每 60s 无限全量重建
    const RELOAD_BACKOFF_TICKS: u32 = 2;
    // 未收敛熔断阈值（卡死修复）：退避只是降频，不终止循环——口径漂移稳定存在时
    // 「重载→未收敛→退避 2 tick→再重载」会永久空转（实测 20:06–23:48 连续 3h42m、
    // 75 次全量重建，夜间重任务窗口叠加后把进程拖死）。连续未收敛达本阈值即
    // 停止重载（只留首次与熔断时的日志），直至迭代一次收敛成功才复位计数。
    const RELOAD_MAX_UNCONVERGED: u32 = 3;
    // 原子闸门：防重复拉起（OnceLock 语义下单次进程只会注册一次，闸门为防御冗余）
    static RECONCILER_RUNNING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if RECONCILER_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let spawn_result = std::thread::Builder::new()
        .name("wb-pool-reconciler".to_string())
        .spawn(move || {
            // panic 自愈（审查 2026-11-06）：巡检循环内任何 panic（如 DB 读盘异常）
            // 不应让巡检静默失效——服务器常驻进程里本巡检是「绕过热重载直接改库」
            // 场景的唯一兜底驱动，本函数又只在进程启动时被调用一次，单次 panic
            // 即永久失效（catch_unwind 仅释放闸门无济于事）。改为 while + catch_unwind
            // 自愈结构：panic → 记 [SYS] 日志 → 重启巡检循环（首个 tick 前 sleep 60s，
            // 不会紧绷重试）；reload_backoff 跨重启保留（panic 前若处于未收敛退避，
            // 不因重启清零而立即重载）。unwind 时持有中的锁 guard 随栈释放，
            // safe_lock 防毒化恢复，不会留下死锁。内层循环无 return/break，
            // catch_unwind 返回 Ok 仅在理论自退路径成立 → while 条件不成立，
            // 线程终止并在循环外统一释放闸门
            let mut reload_backoff: u32 = 0;
            // 连续未收敛计数（熔断用，跨 tick/panic 重启持久）：达 RELOAD_MAX_UNCONVERGED
            // 后停止重载，避免口径漂移下无限全量重建
            let mut unconverged: u32 = 0;
            // 熔断日志只记一次的标志（复位收敛时清零，使下一轮熔断仍能留痕）
            let mut unconverged_logged = false;
            while let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(RECONCILE_INTERVAL_SECS));
                // 网关未注册（CLI 任务模式 / 理论上不会到这）：本轮跳过
                let Some(shared) = crate::api_server::runtime::gateway_shared() else {
                    continue;
                };
                // ── DB 侧指纹：复刻 apply_pool_snapshot 的 WB 池装配口径 ──
                //（分组筛选 ∩ 标签筛选 → effective_wb_uids 白名单）
                let fingerprint_pair: Option<(String, String)> = (|| {
                    let pool_file = crate::api_server::runtime::load_pool_file(&state.data_dir);
                    if !pool_file.wb_enabled {
                        // WB 池未启用：跳过巡检（池仍可能保留旧账号，但路由层不派单）
                        return None;
                    }
                    let wb_accounts_all =
                        crate::api_server::runtime::wb_upstream_accounts(&state);
                    let wb_group_filter: Option<std::collections::HashSet<&str>> =
                        if pool_file.wb_group_ids.is_empty() {
                            None
                        } else {
                            Some(pool_file.wb_group_ids.iter().map(|s| s.as_str()).collect())
                        };
                    let tag_map =
                        crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));
                    let wb_tag_filter = crate::api_server::org_index::tag_uid_set(
                        &pool_file.wb_tag_ids,
                        &tag_map,
                    );
                    let wb_accounts: Vec<crate::api_server::pool::WbSyncAccount> =
                        match (&wb_group_filter, &wb_tag_filter) {
                            (Some(f), Some(t)) => wb_accounts_all
                                .into_iter()
                                .filter(|a| f.contains(a.group_id.as_str()) && t.contains(&a.uid))
                                .collect(),
                            (Some(f), None) => wb_accounts_all
                                .into_iter()
                                .filter(|a| f.contains(a.group_id.as_str()))
                                .collect(),
                            (None, Some(t)) => wb_accounts_all
                                .into_iter()
                                .filter(|a| t.contains(&a.uid))
                                .collect(),
                            (None, None) => wb_accounts_all,
                        };
                    let wb_uids: std::collections::HashSet<String> =
                        crate::api_server::runtime::effective_wb_uids(&pool_file, &wb_accounts)
                            .into_iter()
                            .collect();
                    let expected = wb_pool_fingerprint(
                        &wb_accounts,
                        &wb_uids,
                        &crate::api_server::pool::PoolStrategy::resolve_wb(
                            &pool_file.strategy,
                            &pool_file.wb_strategy,
                        )
                        .as_str(),
                    );
                    Some((expected, shared.wb_pool.config_fingerprint()))
                })();
                let Some((expected, actual)) = fingerprint_pair else {
                    continue; // wb_enabled=false：本轮跳过
                };
                if expected == actual {
                    // 一致：无事可做（绝大多数 tick 命中此分支）。
                    // 顺带复位熔断/退避计数：口径重新对齐后恢复重载能力（如用户改池
                    // 配置、重登账号），否则一次熔断会让巡检永久失效
                    if unconverged > 0 {
                        unconverged = 0;
                        unconverged_logged = false;
                        reload_backoff = 0;
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            "池一致性巡检: 指纹已重新收敛，恢复热重载能力",
                        );
                    }
                    continue; // 一致：无事可做（绝大多数 tick 命中此分支）
                }
                // 熔断（卡死修复）：连续未收敛达阈值即停止重载。口径漂移稳定存在时
                // 重载永远无法让两侧指纹相等，退避只能降频不改结局——继续重载只会
                // 持续空转全量重建、放大夜间任务窗口的锁争用。此处只降级为告警
                // （首次达阈值记一条），不再重建。
                // 恢复途径（如实披露，审查修复）：熔断期热重载停摆、运行侧指纹不再
                // 变化（rt_fp 仅 reload 可变），本巡检自身不会自然收敛——复位依赖
                // 事件驱动重载（凭据/成员变更联动 reload、pool_set 热应用后重算）
                // 或应用重启；重启后计数归零、恢复重载能力
                if unconverged >= RELOAD_MAX_UNCONVERGED {
                    if !unconverged_logged {
                        unconverged_logged = true;
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            &format!(
                                "池一致性巡检: 连续 {} 次热重载后指纹仍未收敛，判定口径漂移，已停止热重载（仅告警）。DB={expected} 运行={actual}",
                                RELOAD_MAX_UNCONVERGED
                            ),
                        );
                    }
                    continue;
                }
                // 退避中：跳过本轮重载（防口径漂移导致无限重载），计数递减
                if reload_backoff > 0 {
                    reload_backoff -= 1;
                    continue;
                }
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!("池一致性巡检: WB 池指纹不一致（DB={expected} 运行={actual}）→ 触发热重载"),
                );
                // ── 热重载：全量重建五池（与 reload_pools_after_change 同路径）──
                // 纯读装配（apply_pool_snapshot 内部自读 kv，不写 api_pool），
                // 不持 POOL_CFG_LOCK：cfg 锁为叶子锁，持锁期间严禁取池锁
                //（sync_from_* 会取池条目锁），规范热重载路径同样不持锁
                // 注意副作用：sync_from_* 全量重建会清零账号冷却/熔断计数
                //（err_count/until/cb_trips）——与人工配置变更触发的重载同口径；
                // 指纹不含冷却态，正常运行不会误触发，仅在 uid/策略真实漂移时发生
                match crate::api_server::runtime::apply_pool_snapshot(
                    &state,
                    &shared.pool,
                    &shared.wb_pool,
                    &shared.qoder_pool,
                    &shared.buddy_ai_pool,
                    &shared.codearts_pool,
                ) {
                    Ok((_, wb_n, wb_total, _, _)) => {
                        // 策略同步（审查修复）：apply_pool_snapshot 只重建账号条目；
                        // 绕过 pool_set 直写 kv 改策略的场景运行侧指纹含旧策略永不
                        // 收敛 → 每 3 tick 空转重载。四池口径与 pool_set 热应用段/
                        // 启动装配一致（Qoder/buddy-ai 空 = 跟随 Trae 池；WB 空 =
                        // fair_rotation 专属默认，resolve_wb 各自解析）。
                        // R1 fail-closed：读失败时跳过策略同步（运行态策略不被默认值
                        // 刷写），未收敛复验自然进入退避、下轮重试
                        match crate::api_server::runtime::load_pool_file_checked(&state.data_dir) {
                            Ok(pool_file_now) => {
                                shared.pool.set_strategy(crate::api_server::pool::PoolStrategy::parse(
                                    &pool_file_now.strategy,
                                ));
                                shared.wb_pool.set_strategy(crate::api_server::pool::PoolStrategy::resolve_wb(
                                    &pool_file_now.strategy,
                                    &pool_file_now.wb_strategy,
                                ));
                                shared.qoder_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_qoder(
                                        &pool_file_now.strategy,
                                        &pool_file_now.qoder_strategy,
                                    ),
                                );
                                shared.buddy_ai_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_buddy_ai(
                                        &pool_file_now.strategy,
                                        &pool_file_now.buddy_ai_strategy,
                                    ),
                                );
                                shared.codearts_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_codearts(
                                        &pool_file_now.strategy,
                                        &pool_file_now.codearts_strategy,
                                    ),
                                );
                            }
                            Err(e) => {
                                crate::fs_utils::app_log(
                                    &state.data_dir,
                                    &format!("池一致性巡检: 策略同步读取 api_pool 失败，本轮跳过（运行态策略保持不变）: {e}"),
                                );
                            }
                        }
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            &format!("池一致性巡检: WB 池热重载完成（入池 {wb_n} / 上游 {wb_total} 个账号）"),
                        );
                        // 收敛复验（审查修复）：重载后重算运行池指纹比对 DB 侧口径，
                        // 未收敛视为疑似口径漂移 → 进入退避，下轮重试
                        let converged = shared.wb_pool.config_fingerprint() == expected;
                        if converged {
                            reload_backoff = 0;
                            unconverged = 0;
                        } else {
                            reload_backoff = RELOAD_BACKOFF_TICKS;
                            unconverged += 1;
                            crate::fs_utils::app_log(
                                &state.data_dir,
                                &format!(
                                    "池一致性巡检: 热重载后指纹仍未收敛（疑似口径漂移，{}/{RELOAD_MAX_UNCONVERGED}），进入退避、下轮重试",
                                    unconverged
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        // 装配读取失败（lock_conn 超时兜底现实化）：池态保留（apply
                        // 内部已落日志），本轮不递增 unconverged 熔断额度（第三轮审查
                        // L：装配读失败 ≠ 口径漂移，瞬时锁超时不该消耗熔断额度），
                        // 仅进退避下轮重试
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            &format!("池一致性巡检: 装配读取 api_pool 失败，本轮跳过重载（池态保留），仅进退避: {e}"),
                        );
                        reload_backoff = RELOAD_BACKOFF_TICKS;
                    }
                }
            })) {
                // panic 恢复点（移植 main d04de4fc）：提取 payload 记日志（&str/String
                // 两种常见形态，其余 panic 值记占位符），随后 while 重新进入巡检循环
                // ——循环首行 sleep RECONCILE_INTERVAL_SECS，即 panic 后间隔 60s 自动重启
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "<non-string panic payload>".to_string());
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!(
                        "池一致性巡检: 巡检线程 panic（{msg}），{RECONCILE_INTERVAL_SECS}s 后自动重启巡检循环"
                    ),
                );
            }
            // 闸门统一在此释放（移植 main d04de4fc）：仅正常自退路径（内层 return）
            // 能到达——panic 路径在 while 分支记日志后重启循环，不会落到此处
            RECONCILER_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    if spawn_result.is_err() {
        // 线程拉起失败：释放闸门，保证后续重试
        RECONCILER_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// WB 池配置指纹（巡检 DB 侧，PR #187）：与运行池 entries 同构——
/// 仅统计「白名单命中 && token 非空」的账号（sync_from_wb 同门槛），
/// 条目态 = needs_relogin 取反；指纹含有效策略，**不含积分/时间戳**
///（余额波动不应触发整池重载）。运行侧 ApiPool::config_fingerprint 同口径
fn wb_pool_fingerprint(
    wb_accounts: &[crate::api_server::pool::WbSyncAccount],
    enabled_uids: &std::collections::HashSet<String>,
    strategy: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut enabled: Vec<(&str, u8)> = wb_accounts
        .iter()
        .filter(|a| enabled_uids.contains(&a.uid) && !a.token.is_empty())
        .map(|a| {
            let en = if a.needs_relogin { 0u8 } else { 1u8 };
            (a.uid.as_str(), en)
        })
        .collect();
    enabled.sort_unstable();
    let mut h = Sha256::new();
    for (uid, en) in &enabled {
        h.update(uid.as_bytes());
        h.update([*en]);
    }
    h.update(strategy.as_bytes());
    let digest = h.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// 列出 API 日志可用日期列表
pub fn api_logs_list(state: &AppState) -> Vec<String> {
    let logger = ApiLogger::for_query(state.logs_dir());
    logger.list_dates(30)
}

/// 读取指定日期的 API 日志内容
pub fn api_logs_detail(state: &AppState, date: String) -> Option<String> {
    let logger = ApiLogger::for_query(state.logs_dir());
    logger.read_log(&date)
}

/// 按时间段和关键字搜索 API 日志
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiLogSearchOpts {
    pub date: String,
    #[serde(default)]
    pub start_time: Option<String>,
    #[serde(default)]
    pub end_time: Option<String>,
    #[serde(default)]
    pub keyword: Option<String>,
}

pub fn api_logs_search(state: &AppState, opts: ApiLogSearchOpts) -> Option<String> {
    let logger = ApiLogger::for_query(state.logs_dir());
    logger.search_log(
        &opts.date,
        opts.start_time.as_deref().unwrap_or(""),
        opts.end_time.as_deref().unwrap_or(""),
        opts.keyword.as_deref().unwrap_or(""),
    )
}

/// F-84（issue #174 需求 5）：结构化「最近请求」查询——解析最近 N 天请求行为
/// 条目（新→旧），分页 + 池/结果筛选；池与账号取自既有落行字段，失败原因沿用
/// 日志管线脱敏口径
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiLogRecentOpts {
    /// 回看天数（1~30，默认 3）
    #[serde(default = "default_recent_days")]
    pub days: u32,
    #[serde(default = "default_recent_page")]
    pub page: u32,
    #[serde(default = "default_recent_page_size")]
    pub page_size: u32,
    #[serde(default)]
    pub pool: Option<String>,
    /// "ok" = 2xx / "fail" = 非 2xx / None = 全部
    #[serde(default)]
    pub result: Option<String>,
}

fn default_recent_days() -> u32 {
    3
}
fn default_recent_page() -> u32 {
    1
}
fn default_recent_page_size() -> u32 {
    50
}

pub fn api_logs_recent(state: &AppState, opts: ApiLogRecentOpts) -> ApiLogRecentResult {
    let logger = ApiLogger::for_query(state.logs_dir());
    logger.recent_entries(
        opts.days,
        opts.page,
        opts.page_size,
        opts.pool.as_deref(),
        opts.result.as_deref(),
    )
}

/// 切换 API Debug 模式（开启后记录完整请求/响应）
pub fn api_debug_toggle() -> Result<bool, String> {
    let Some(shared) = crate::api_server::runtime::gateway_shared() else {
        return Err("网关未启动".into());
    };
    let current = shared
        .debug_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let new_val = !current;
    shared
        .debug_enabled
        .store(new_val, std::sync::atomic::Ordering::Relaxed);
    Ok(new_val)
}

/// 查询 API Debug 模式状态
pub fn api_debug_status() -> bool {
    crate::api_server::runtime::gateway_shared()
        .map_or(false, |shared| {
            shared
                .debug_enabled
                .load(std::sync::atomic::Ordering::Relaxed)
        })
}

// ==================== 模型列表命令 ====================

/// 读取模型列表（api_models.json，缺失时写入默认列表）
pub fn api_models_list(state: &AppState) -> Vec<models_sync::ModelOption> {
    models_sync::load_models(&state.data_dir)
}

/// 从官网配置接口同步模型列表（batch_get_detail_param，不消耗积分）
pub async fn api_models_sync(state: &AppState) -> Result<Vec<models_sync::ModelOption>, String> {
    let data_dir = state.data_dir.clone();
    // 预先在调用方解密账号（vault 依赖 AppState，阻塞线程内不便访问）
    let accounts = crate::vault::load_accounts(state);
    // 阻塞网络请求放入阻塞线程池，避免卡住异步运行时
    tokio::task::spawn_blocking(move || models_sync::fetch_official(&data_dir, accounts))
        .await
        .map_err(|e| format!("同步任务执行失败: {e}"))?
}

/// WB 上游模型目录同步实现（手动同步命令与调度器 wb-catalog-sync 共用）：
/// accounts 由调用方取好（wb_upstream_accounts，避免双读 pool/token store），
/// 按池序逐可用账号尝试，任一成功即收口返回；全部失败才 Err（调度侧据此转
/// 静默跳过不计失败）。state 仅在交叉确认后回写 needs_relogin 徽标用。
pub(crate) fn wb_catalog_sync_impl(
    state: &AppState,
    accounts: &[crate::api_server::pool::WbSyncAccount],
) -> Result<usize, String> {
    wb_catalog_sync_impl_inner(state, accounts, |dir, uid, token, domain, eid, global| {
        crate::api_server::wb_catalog::fetch_and_replace(dir, uid, token, domain, eid, global)
    })
}

/// 逐号顺延核心逻辑（fetch 步骤注入化供单测）：state 仅在交叉确认后回写
/// needs_relogin 徽标用。其余注释见 wb_catalog_sync_impl。
fn wb_catalog_sync_impl_inner(
    state: &AppState,
    accounts: &[crate::api_server::pool::WbSyncAccount],
    fetch: impl Fn(
        &std::path::Path,
        &str,
        &str,
        &str,
        &str,
        bool,
    ) -> Result<usize, String>,
) -> Result<usize, String> {
    // uid 必须换成上游真实用户 id（X-User-Id 头）：WbSyncAccount.uid 是池键，
    // 对 WB 账号而言是工具侧哈希 id（wb-xxxx），直接发上游会被 APISIX 判
    // invalid_token → 目录接口恒 401。积分路径（wb_credits → effective_creds）
    // 取的是账号池条目的真 uid，同一 token 正常，这正是「积分能刷新、模型目录
    // 永远同步失败」的差异来源。此处按池键反查真 uid（issue #286/#287）。
    //
    // 逐账号顺延（issue #297）：修复前 find_map 只按「能否反查到真 uid」选出
    // 池内第一个账号调一次，首个账号 token 被吊销（needs_relogin=false 仍"健康"）
    // 时目录同步永久失败，池内健康账号从不被尝试——与 codearts_catalog::run_task
    // 的逐号 continue 范式对齐：反查过滤只决定单个账号「有没有资格被尝试」，
    // 不再决定「全局只试这一个」。needs_relogin=true 的死号预过滤跳过（此前
    // wb_upstream_accounts 拷贝该字段但从不使用）。
    //
    // 交叉置信回写徽标：单账号 401/403 但后续其他账号成功 → 该账号可判单号失效
    // （同池其他账号成功 = 排除全池风控/端点变更），经 wb_common::mark_needs_relogin
    // 回写徽标（网关取号与签到链路随之跳过）；全部账号都失败时不标记（可能
    // 全池风控或端点变更，误杀风险高），透传 last_err 交调度器冷却重试。
    // 交叉判定按档位（global_region）隔离：CN 与国际档上游域名不同，国际档同步
    // 成功不能交叉确认 CN 账号失效（反向同理）——混合池下跨档回写会误杀死号
    //（mark_needs_relogin 置位后需用户重新登录，不可逆，误杀代价高）。
    // (池键, 账号名, HTTP 状态码)——状态码进 reason 文案，403 场景不误标「401」
    let mut last_err: Option<String> = None;
    let mut auth_fail_uids: Vec<(String, String, String, bool)> = Vec::new();
    for a in accounts {
        if a.needs_relogin {
            last_err = Some(format!("账号 {} 已标记需重新登录，跳过", a.name));
            continue;
        }
        let Some(real_uid) = crate::commands::workbuddy::wb_upstream_uid_of(&state.data_dir, &a.uid)
        else {
            last_err = Some(format!("账号 {} 反查不到上游真 uid（疑似旧条目），跳过", a.name));
            continue;
        };
        match fetch(
            &state.data_dir,
            &real_uid,
            &a.token,
            &a.domain,
            &a.enterprise_id,
            a.global_region,
        ) {
            Ok(n) => {
                for (pool_key, name, code, global) in &auth_fail_uids {
                    if *global != a.global_region {
                        continue;
                    }
                    crate::tasks::wb_common::mark_needs_relogin(
                        state,
                        pool_key,
                        &format!(
                            "模型目录接口 HTTP {code}（同池同档账号 {name} 同步成功交叉确认，判定单号失效）"
                        ),
                    );
                }
                return Ok(n);
            }
            Err(e) => {
                if let Some(code) = wb_catalog_auth_reject_code(&e) {
                    auth_fail_uids.push((a.uid.clone(), a.name.clone(), code, a.global_region));
                }
                last_err = Some(format!("账号 {}: {e}", a.name));
                continue;
            }
        }
    }
    // 全部账号无凭证时 accounts 为空（调用侧已判空跳过），此处仅剩「有账号但
    // 全部失败」的路径；原实现「全部反查失败退回首账号原值硬试」在循环化后
    // 不再保留——反查不到真 uid 的账号发上游必 401（#286 结论），硬试只是
    // 浪费一次请求加噪音日志，改为逐账号计入 last_err 透传更诚实。
    Err(last_err.unwrap_or_else(|| "无可用 WB 账号凭证，无法拉取上游目录".into()))
}

/// 目录接口鉴权拒绝判定（issue #297 交叉置信回写用）：fetch_and_replace 的错误
/// 格式为 `目录接口 HTTP {code}: …`（wb_catalog.rs，国际档带 `Intl ` 前缀），
/// 返回命中的状态码字符串（401/403；含冒号匹配防「4010」这类更宽状态码被误吞），
/// None = 非鉴权拒绝（网络/解析/5xx，不进交叉回写集）。独立小函数避免调用侧
/// 散落裸前缀字符串。
/// 审查修复（H2，2026-12-24）：改 contains——starts_with 对国际档
/// `Intl 目录接口 HTTP {code}:` 恒不命中，国际档 401/403 此前永不进交叉回写集
///（#297 对国际账号静默失效）
fn wb_catalog_auth_reject_code(err: &str) -> Option<String> {
    for code in ["401", "403"] {
        if err.contains(&format!("目录接口 HTTP {code}:")) {
            return Some(code.to_string());
        }
    }
    None
}

#[cfg(test)]
mod wb_catalog_sync_tests {
    use super::{wb_catalog_auth_reject_code, wb_catalog_sync_impl_inner};
    use crate::api_server::pool::WbSyncAccount;
    use crate::state::AppState;

    fn tmp_state(tag: &str) -> AppState {
        let d = std::env::temp_dir().join(format!(
            "twa_wbcat_{tag}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        AppState {
            data_dir: d,
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            events: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn acct(pool_key: &str, name: &str, needs_relogin: bool) -> WbSyncAccount {
        WbSyncAccount {
            uid: pool_key.into(),
            name: name.into(),
            token: "tok".into(),
            domain: "www.workbuddy.cn".into(),
            enterprise_id: String::new(),
            global_region: false,
            credits: None,
            credits_expire_at: None,
            credits_fetched_at: None,
            needs_relogin,
            group_id: String::new(),
        }
    }

    /// 池内写入 wb_accounts（uid 反查数据源）：id=池键、uid=上游真 uid。
    fn seed_pool(state: &AppState, entries: &[(&str, &str)]) {
        let mut pool = serde_json::json!({ "accounts": [] });
        for (id, uid) in entries {
            pool["accounts"].as_array_mut().unwrap().push(serde_json::json!({
                "id": id, "uid": uid,
                "needs_relogin": false, "relogin_reason": "",
            }));
        }
        crate::store::docs::wb_pool_save(&crate::store::db(&state.data_dir), &pool).unwrap();
    }

    /// 回归（issue #297）：首账号 401 + 次账号成功 → 顺延次账号返回成功，
    /// 且首账号经交叉确认回写 needs_relogin 徽标（此前 find_map 恒选首个账号
    /// 调一次，401 直接 Err，健康账号从不被尝试）。
    #[test]
    fn first_account_401_falls_through_and_marks_badge() {
        let st = tmp_state("fallthrough");
        seed_pool(&st, &[("wb-aaa", "uid-aaa"), ("wb-bbb", "uid-bbb")]);
        let accounts = vec![acct("wb-aaa", "死号", false), acct("wb-bbb", "活号", false)];
        let tried = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let t2 = tried.clone();
        let out = wb_catalog_sync_impl_inner(&st, &accounts, move |_dir, uid, _tok, _dom, _eid, _g| {
            t2.lock().unwrap().push(uid.to_string());
            if uid == "uid-aaa" {
                Err("目录接口 HTTP 401: body 摘要: <html>401 Authorization Required</html>".into())
            } else {
                Ok(19)
            }
        });
        assert!(out.is_ok(), "次账号成功必须收口: {:?}", out.err());
        assert_eq!(*tried.lock().unwrap(), vec!["uid-aaa", "uid-bbb"], "必须顺延尝试两个账号");
        let pool = crate::store::docs::wb_pool_load(&crate::store::db(&st.data_dir));
        let aaa = pool["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "wb-aaa")
            .unwrap();
        assert_eq!(aaa["needs_relogin"], serde_json::json!(true));
        assert!(
            aaa["relogin_reason"].as_str().unwrap().contains("交叉确认"),
            "reason 应含交叉确认归因: {}",
            aaa["relogin_reason"]
        );
        let bbb = pool["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "wb-bbb")
            .unwrap();
        assert_eq!(bbb["needs_relogin"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 全部账号 401（疑似全池风控/端点变更）→ Err 透传，且零标记（防误杀）。
    #[test]
    fn all_accounts_401_errs_without_marking() {
        let st = tmp_state("allfail");
        seed_pool(&st, &[("wb-aaa", "uid-aaa"), ("wb-bbb", "uid-bbb")]);
        let accounts = vec![acct("wb-aaa", "甲", false), acct("wb-bbb", "乙", false)];
        let tried = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let t2 = tried.clone();
        let out = wb_catalog_sync_impl_inner(&st, &accounts, move |_dir, _uid, _tok, _dom, _eid, _g| {
            *t2.lock().unwrap() += 1;
            Err("目录接口 HTTP 401: body 摘要: <html>".into())
        });
        assert!(out.is_err(), "全部失败必须 Err: {:?}", out);
        assert_eq!(*tried.lock().unwrap(), 2, "两个账号都应被尝试");
        let pool = crate::store::docs::wb_pool_load(&crate::store::db(&st.data_dir));
        for a in pool["accounts"].as_array().unwrap() {
            assert_eq!(
                a["needs_relogin"], serde_json::json!(false),
                "全池失败不得标记任何账号（误杀风险）"
            );
        }
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// needs_relogin=true 的死号预过滤跳过，不消耗一次 fetch；
    /// 反查不到真 uid 的账号（旧条目）同样跳过并计入 last_err。
    #[test]
    fn relogin_badge_and_legacy_uidless_accounts_are_skipped() {
        let st = tmp_state("skip");
        seed_pool(&st, &[("wb-bbb", "uid-bbb")]); // wb-dead / wb-legacy 不入池
        let accounts = vec![
            acct("wb-dead", "死号", true),
            acct("wb-legacy", "旧条目", false),
            acct("wb-bbb", "活号", false),
        ];
        let tried = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let t2 = tried.clone();
        let out = wb_catalog_sync_impl_inner(&st, &accounts, move |_dir, uid, _tok, _dom, _eid, _g| {
            t2.lock().unwrap().push(uid.to_string());
            Ok(7)
        });
        assert!(out.is_ok());
        assert_eq!(
            *tried.lock().unwrap(),
            vec!["uid-bbb"],
            "死号与旧条目都不应发起 fetch，只有健康账号被尝试"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 401 分类判定：只认目录接口的鉴权拒绝形态（返回命中状态码供 reason 文案
    /// 使用），网络/解析类失败不进交叉回写集。
    #[test]
    fn auth_reject_classifier_scoping() {
        assert_eq!(
            wb_catalog_auth_reject_code("目录接口 HTTP 401: body 摘要: <html>").as_deref(),
            Some("401")
        );
        assert_eq!(
            wb_catalog_auth_reject_code("Intl 目录接口 HTTP 401: body 摘要: x").as_deref(),
            Some("401"),
            "国际档前缀同样命中（H2 contains 修复）"
        );
        assert_eq!(
            wb_catalog_auth_reject_code("目录接口 HTTP 403: body 摘要: x").as_deref(),
            Some("403")
        );
        assert_eq!(wb_catalog_auth_reject_code("目录请求失败: connection refused"), None);
        assert_eq!(wb_catalog_auth_reject_code("目录响应解析失败: bad json"), None);
        assert_eq!(wb_catalog_auth_reject_code("目录接口 HTTP 500: body 摘要: x"), None);
        assert_eq!(wb_catalog_auth_reject_code("目录接口 HTTP 4010: x"), None);
    }

    /// 403 交叉回写的 reason 必须携带真实状态码（此前硬编码「401」文案，
    /// 账号级 403 场景落库徽标失真误导排障）。
    #[test]
    fn auth_reject_reason_carries_actual_status_code() {
        let st = tmp_state("code403");
        seed_pool(&st, &[("wb-aaa", "uid-aaa"), ("wb-bbb", "uid-bbb")]);
        let accounts = vec![acct("wb-aaa", "死号", false), acct("wb-bbb", "活号", false)];
        let out = wb_catalog_sync_impl_inner(&st, &accounts, |_dir, uid, _tok, _dom, _eid, _g| {
            if uid == "uid-aaa" {
                Err("目录接口 HTTP 403: body 摘要: forbidden".into())
            } else {
                Ok(5)
            }
        });
        assert!(out.is_ok());
        let pool = crate::store::docs::wb_pool_load(&crate::store::db(&st.data_dir));
        let aaa = pool["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "wb-aaa")
            .unwrap();
        assert_eq!(aaa["needs_relogin"], serde_json::json!(true));
        assert!(
            aaa["relogin_reason"].as_str().unwrap().contains("HTTP 403"),
            "reason 应含真实状态码 403: {}",
            aaa["relogin_reason"]
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 交叉判定跨档隔离（issue #298 审查修复②）：混合池下国际档账号先同步成功
    /// 收口时，此前 CN 账号的 401 不得被国际档的成功「交叉确认」误标死号——
    /// 上游域名不同，mark_needs_relogin 置位后需重新登录不可逆，误杀代价高。
    #[test]
    fn cross_confirm_isolated_by_region() {
        let st = tmp_state("region-iso");
        seed_pool(&st, &[("wb-cn1", "uid-cn1"), ("wb-intl", "uid-intl")]);
        let mut intl = acct("wb-intl", "国际号", false);
        intl.domain = "www.workbuddy.ai".into();
        intl.global_region = true;
        let accounts = vec![acct("wb-cn1", "CN死号", false), intl];
        let out = wb_catalog_sync_impl_inner(&st, &accounts, |_dir, uid, _tok, _dom, _eid, global| {
            if uid == "uid-cn1" {
                Err("目录接口 HTTP 401: body 摘要: x".into())
            } else {
                assert!(global, "国际档应走 global 分支");
                Ok(3)
            }
        });
        assert!(out.is_ok());
        let pool = crate::store::docs::wb_pool_load(&crate::store::db(&st.data_dir));
        let cn1 = pool["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == serde_json::json!("wb-cn1"))
            .unwrap();
        assert_eq!(cn1["needs_relogin"], serde_json::json!(false),
            "国际档成功不得交叉确认 CN 账号失效（跨档隔离）");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }
}

/// 从 WB 上游模型目录接口同步 wb_model_catalog.json（T5.1/F-37，动态替换；
/// 网关启动时已自动做一次，此命令供手动刷新）。与调度器 wb-catalog-sync 共用
/// wb_catalog_sync_impl（真 uid 反查 + 顺延选号，80aa03aa/37f3d30b 修复两入口
/// 必须同源——此前手动入口内联旧逻辑仍发池键恒 401，与定时路径行为分叉）。
pub async fn api_wb_catalog_sync(state: &AppState) -> Result<usize, String> {
    // 阻塞网络请求放入阻塞线程池，避免卡住异步运行时
    let state2 = state.clone();
    // accounts 由调用方取好（issue #297 起 impl 按 pool 序逐号顺延）
    let accounts = crate::api_server::runtime::wb_upstream_accounts(state);
    tokio::task::spawn_blocking(move || wb_catalog_sync_impl(&state2, &accounts))
        .await
        .map_err(|e| format!("同步任务执行失败: {e}"))?
}

/// 列出 wb_model_catalog.json 中的 WB 模型（Buddy API 服务页展示模型 id/倍率/档位）
pub fn api_wb_catalog_list(state: &AppState) -> Vec<crate::api_server::wb_catalog::WbModel> {
    crate::api_server::wb_catalog::load(&state.data_dir)
}

/// Buddy 国际版（buddy-ai）模型目录：kv 动态目录（/v3/config 同步落盘）优先，
/// 缺失回落内置静态表（§4.4）。此前恒回静态表（倍率占位 1.0、能力字段全空），
/// 「同步官网模型」落盘后表格仍不更新的根因。
pub fn api_buddy_ai_catalog_list(state: &AppState) -> Vec<crate::api_server::wb_catalog::WbModel> {
    crate::api_server::wb_catalog::buddy_ai_load(&state.data_dir)
}

/// 查询最近 N 天的 API 用量统计（Trae 模型请求桶，按日聚合，直接读盘，服务未运行也可查）
pub fn api_usage_stats(state: &AppState, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent(&state.data_dir, days, false)
}

/// 查询最近 N 天的 WB 上游用量统计（wb_days 桶，Buddy「API 服务」页专用，与 Trae 侧分账）
pub fn api_wb_usage_stats(state: &AppState, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent(&state.data_dir, days, true)
}

/// 查询最近 N 天的自定义模型用量统计（custom_days 桶，API 管理·用量统计「自定义」筛选专用）
pub fn api_custom_usage_stats(state: &AppState, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::Custom,
    )
}

/// 查询最近 N 天的 buddy-ai 国际池用量统计（buddy_ai_days 桶，BuddyAI「积分看板·模型消耗排行」专用）
pub fn api_buddy_ai_usage_stats(
    state: &AppState,
    days: Option<u32>,
) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(30).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::BuddyAi,
    )
}

/// 手动同步 Qoder 模型目录（Qoder「资源调度」页；复用每日调度任务入口
/// qoder_catalog::run_task，按池序逐可用账号拉取 CN 区 model/list 并原子采纳）。
/// 返回采纳的模型数；无账号/无凭证返回 Ok(0) 语义的信息（与调度器静默跳过一致）
pub async fn api_qoder_catalog_sync(state: &AppState) -> Result<usize, String> {
    // AppState 可 Clone 语义的字段快照（Arc 锁与真实状态共享，token 刷新互斥不失效）
    let st = AppState {
        data_dir: state.data_dir.clone(),
        jwt_refresh_lock: state.jwt_refresh_lock.clone(),
        qoder_pool_lock: state.qoder_pool_lock.clone(),
        wb_pool_lock: state.wb_pool_lock.clone(),
        buddy_ai_pool_lock: state.buddy_ai_pool_lock.clone(),
        codearts_pool_lock: state.codearts_pool_lock.clone(),
        group_defs_lock: state.group_defs_lock.clone(),
        events: state.events.clone(),
    };
    // 阻塞网络请求放入阻塞线程池，避免卡住异步运行时
    tokio::task::spawn_blocking(move || {
        // run_task 返回 json：{ok:true, models:n} 或 {ok:true, skipped:...}
        let out = crate::tasks::qoder_catalog::run_task(&st)?;
        if let Some(n) = out.get("models").and_then(serde_json::Value::as_u64) {
            Ok(n as usize)
        } else {
            // 审查 #14：空池/无可用账号属正常跳过（qoder_catalog 空池返回
            // {ok:true,skipped:...}），按 0 个模型采纳成功返回，不再映射 500 误报失败
            Ok(0)
        }
    })
    .await
    .map_err(|e| format!("同步任务执行失败: {e}"))?
}

/// 查询最近 N 天的 Qoder 上游用量统计（qoder_days 桶，与 Trae/WB/Custom 侧分账）
pub fn api_qoder_usage_stats(state: &AppState, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::Qoder,
    )
}

/// 查询最近 N 天的 CodeArts 上游用量统计（codearts_days 桶，与其余池分账；阶段2）
pub fn api_codearts_usage_stats(
    state: &AppState,
    days: Option<u32>,
) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::CodeArts,
    )
}

// ==================== 多 API Key 命令 ====================

/// 读取 API Key 列表与鉴权开关
pub fn api_keys_list(
    state: &AppState,
) -> crate::api_server::api_keys::ApiKeysFile {
    crate::api_server::api_keys::load(&state.data_dir)
}

/// 保存 API Key 列表（整表写盘；每次请求重读文件，改动立即生效）。
/// `auth_disabled` 不传时保留现值（避免整表保存覆盖鉴权开关）。
pub fn api_keys_save(
    state: &AppState,
    keys: Vec<crate::api_server::api_keys::ApiKeyEntry>,
    auth_disabled: Option<bool>,
) -> Result<(), String> {
    let prev = crate::api_server::api_keys::load(&state.data_dir);
    let file = crate::api_server::api_keys::ApiKeysFile {
        keys,
        auth_disabled: auth_disabled.unwrap_or(prev.auth_disabled),
    };
    // M3 修复（语义移植）：非环回监听 + （新状态显式关闭鉴权 或 无任何启用 Key）
    // → 拒绝保存。监听地址与运行时物理同源（对齐 auth.rs 双门禁）：单体版网关常驻
    // 运行，判定直接走 auth.rs 的运行期环回观测（AIWORK_LISTEN_ADDR，与
    // aiwork-server 绑定同源），不存在「配置值 vs 实际监听值」分离导致的 fail-open；
    // CLI 任务模式（网关未随本进程启动）按缺省环回放行，运行期仍有 bearer_auth
    // 双门禁兜底
    if !crate::api_server::auth::listen_is_loopback()
        && (file.auth_disabled || !file.has_enabled())
    {
        let addr = std::env::var("AIWORK_LISTEN_ADDR").unwrap_or_default();
        return Err(format!(
            "当前网关监听地址为 {addr}（非本机环回），局域网可访问；\
             出于安全要求必须启用至少一个 API Key 且不可关闭鉴权"
        ));
    }
    crate::api_server::api_keys::save(&state.data_dir, &file)?;
    Ok(())
}

/// Key 组/标签约束覆盖预览（D4/D5）：对传入条目按 org_index 实时展开计算
/// 各池覆盖账号数（前端「覆盖账号数 = 0」强提示用；只读不落盘）。
/// 返回 {key_id: {trae: n, buddy: n, qoder: n, total: n}}。
pub fn api_keys_org_preview(
    state: &AppState,
    keys: Vec<crate::api_server::api_keys::ApiKeyEntry>,
) -> std::collections::HashMap<String, std::collections::HashMap<String, usize>> {
    use crate::api_server::api_keys::{parse_bind_pool, split_pool_tagged};
    use std::collections::HashMap;
    let idx = crate::api_server::org_index::get(&state.data_dir);
    let mut out: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for k in keys {
        // effective_allowed = allowed_accounts（精确白名单）∪ 组∩标签展开（D5）
        let mut allowed: std::collections::HashSet<String> =
            k.allowed_accounts.iter().cloned().collect();
        if !k.allowed_groups.is_empty() || !k.allowed_tags.is_empty() {
            allowed.extend(crate::api_server::org_index::expand(
                &k.allowed_groups,
                &k.allowed_tags,
                &idx,
            ));
        }
        // 与运行时 pool_constraints 分池语义对齐（issue #30 + 2026-12 审查 H-1，
        // 移植 main 30f92669）：裸 uid 归属 = 绑定池（缺失归 buddy），混合/非混合
        // 统一口径——运行时 pool_constraints 的 mixed 分支裸条目同样归 bind_pool；
        // 非混合时白名单整体作用于 bind_pool 所指池（未绑定 = buddy，F-35 旧语义）
        let legacy_pool = parse_bind_pool(&k.bind_pool).unwrap_or("buddy");
        let mut counts: HashMap<String, usize> = HashMap::new();
        for u in &allowed {
            let pool = match split_pool_tagged(u) {
                (Some(p), _) => p,
                (None, _) => legacy_pool,
            };
            *counts.entry(pool.to_string()).or_default() += 1;
        }
        let total: usize = allowed.len();
        counts.insert("total".into(), total);
        out.insert(k.id, counts);
    }
    out
}

// ==================== 统一网关命令（Phase 1 §8.1） ====================

/// 统一模型目录聚合视图（实时派生，不落盘）。
/// `available_only=true`：过滤全部来源不可用的模型。
/// 网关常驻运行：用实时池健康派生 enabled 标记；共享状态未注册（CLI 任务模式）
/// 时返回 Err——目录展示依赖运行中的网关（§3.3 #5）
pub fn api_unified_models(
    state: &AppState,
    available_only: Option<bool>,
) -> Result<Vec<crate::api_server::unified_catalog::UnifiedModel>, String> {
    let Some(shared) = crate::api_server::runtime::gateway_shared() else {
        return Err("网关未启动".into());
    };
    let (wb_enabled, trae_enabled, qoder_enabled, trae_ok, buddy_ok, qoder_ok, qoder_flash_free, buddy_ai_enabled, buddy_ai_ok, codearts_enabled, codearts_ok) = (
        shared
            .wb_enabled
            .load(std::sync::atomic::Ordering::Relaxed),
        shared
            .trae_enabled
            .load(std::sync::atomic::Ordering::Relaxed),
        shared
            .qoder_enabled
            .load(std::sync::atomic::Ordering::Relaxed),
        shared.pool.has_selectable(),
        shared.wb_pool.has_selectable(),
        shared.qoder_pool.has_selectable(),
        // Qwen3.8-Flash 免费活动覆盖（issue #111），与取号/排序同口径
        shared
            .qoder_flash_free_rate
            .load(std::sync::atomic::Ordering::Relaxed),
        shared
            .buddy_ai_enabled
            .load(std::sync::atomic::Ordering::Relaxed),
        shared.buddy_ai_pool.has_selectable(),
        shared
            .codearts_enabled
            .load(std::sync::atomic::Ordering::Relaxed),
        shared.codearts_pool.has_selectable(),
    );
    let data_dir = state.data_dir.clone();
    let mut list = crate::api_server::unified_catalog::unified_models_ex(
        &data_dir,
        wb_enabled,
        trae_enabled && trae_ok,
        buddy_ok,
        Some((qoder_enabled, qoder_ok)),
        Some((buddy_ai_enabled, buddy_ai_ok)),
        qoder_flash_free,
        Some((codearts_enabled, codearts_ok)),
    );
    if available_only.unwrap_or(false) {
        // issue #145：可用口径须含 L1 静态禁用——disabled 源不承接请求，不能计为可用
        list.retain(|m| m.sources.iter().any(|s| s.enabled && !s.disabled));
    }
    Ok(list)
}

/// 读取全局模型白名单（canonical 归一列表；空 = 不限，issue #26）
pub fn model_whitelist_get(state: &AppState) -> Vec<String> {
    crate::api_server::unified_catalog::load_whitelist(&state.data_dir)
}

/// 保存全局模型白名单（canonical 归一 + 去空 + 去重；空列表 = 不限）；
/// 返回归一后的生效值（前端展示以返回值为准）
pub fn model_whitelist_set(state: &AppState, models: Vec<String>) -> Result<Vec<String>, String> {
    crate::api_server::unified_catalog::save_whitelist(&state.data_dir, &models)
}

/// 读取调度策略（规范化后视图：非法池名/空优先级已回退默认）
pub fn dispatch_policy_get(
    state: &AppState,
) -> crate::api_server::dispatch::DispatchPolicy {
    crate::api_server::dispatch::load_policy(&state.data_dir)
}

/// 保存调度策略；返回规范化后的生效值（前端展示以返回值为准）
pub fn dispatch_policy_set(
    state: &AppState,
    policy: crate::api_server::dispatch::DispatchPolicy,
) -> Result<crate::api_server::dispatch::DispatchPolicy, String> {
    crate::api_server::dispatch::save_policy(&state.data_dir, &policy)?;
    // 账号保留剩余积分（issue #91 per-pool 化）热应用：保存后仅对「未单独设置」
    // 的池即时生效全局默认值——已显式设置本池值的池不受全局保存影响（否则任何
    // 一次调度策略中心保存都会把各应用页的独立值覆盖回去）；None = 跟随全局。
    // 读侧走严格版（R1 fail-closed）：读失败跳过热应用保持池内存现值——若按
    // fail-open 折 Default（全 None），会把运行中各池显式值错误覆盖回全局值。
    //（配置锁外，与 pool_set 热应用同模式；负值由 set_reserve_credits 防御归零）。
    // 未注册（CLI 模式）时静默跳过；读失败跳过热应用必须留痕（审查 L-2）：
    // fail-safe 方向正确（保持池内存现值），但静默会让全局保存后各池 reserve 停在
    // 旧值且无痕迹（文案对齐 runtime.rs 启动装配告警口径）
    match crate::api_server::runtime::load_pool_file_checked(&state.data_dir) {
        Err(e) => {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "[api_pool] 调度策略热应用读取失败，保留积分全局默认值暂不下发（各池保持现值，保存/重启自愈）: {e}"
                ),
            );
        }
        Ok(pool_cfg) => {
            if let Some(shared) = crate::api_server::runtime::gateway_shared() {
                if pool_cfg.trae_reserve_credits.is_none() {
                    shared.pool.set_reserve_credits(policy.reserve_credits);
                }
                if pool_cfg.wb_reserve_credits.is_none() {
                    shared.wb_pool.set_reserve_credits(policy.reserve_credits);
                }
                if pool_cfg.qoder_reserve_credits.is_none() {
                    shared.qoder_pool.set_reserve_credits(policy.reserve_credits);
                }
                if pool_cfg.buddy_ai_reserve_credits.is_none() {
                    shared
                        .buddy_ai_pool
                        .set_reserve_credits(policy.reserve_credits);
                }
                if pool_cfg.codearts_reserve_credits.is_none() {
                    shared
                        .codearts_pool
                        .set_reserve_credits(policy.reserve_credits);
                }
            }
        }
    }
    Ok(crate::api_server::dispatch::load_policy(&state.data_dir))
}

/// 读取网关设置（port / default_model；缺失时从 app_settings 旧字段一次性迁移）
pub fn gateway_settings_get(
    state: &AppState,
) -> crate::api_server::gateway_settings::GatewaySettings {
    crate::api_server::gateway_settings::load(&state.data_dir)
}

/// 保存网关设置（端口改动在下次启动 API 服务后生效；返回规范化后的生效值）
pub fn gateway_settings_set(
    state: &AppState,
    settings: crate::api_server::gateway_settings::GatewaySettings,
) -> Result<crate::api_server::gateway_settings::GatewaySettings, String> {
    crate::api_server::gateway_settings::save(&state.data_dir, settings)?;
    Ok(crate::api_server::gateway_settings::load(&state.data_dir))
}

// ==================== 自定义模型资源池（custom_models.json） ====================

/// 自定义模型列表（OpenAI 兼容上游直通；命中即直达，§custom_models）
pub fn custom_models_list(
    state: &AppState,
) -> Vec<crate::api_server::custom_models::CustomModel> {
    crate::api_server::custom_models::load(&state.data_dir)
}

/// 保存自定义模型（upsert：id 为空新增并生成 cm- id，存在则整条覆盖；
/// 校验 name/base_url 必填 + 名称 canonical 唯一；返回保存后的完整列表）
pub fn custom_models_save(
    state: &AppState,
    model: crate::api_server::custom_models::CustomModel,
) -> Result<Vec<crate::api_server::custom_models::CustomModel>, String> {
    crate::api_server::custom_models::upsert(&state.data_dir, model)
}

/// 删除自定义模型（按 id）；返回是否确有删除
pub fn custom_models_remove(state: &AppState, id: String) -> Result<bool, String> {
    crate::api_server::custom_models::remove(&state.data_dir, &id)
}

/// 自定义模型连通性测试：向上游发一条最小 chat 请求（max_tokens=16），
/// 成功返回摘要、失败返回原因（保存/编辑前的前置校验入口）。
/// 阻塞 IO 放 spawn_blocking，外加 30s 总超时（覆盖连接 5s + 首字读 10s + 出字余量；
/// probe 走独立短超时 agent，不复用主路径 custom_agent 连接池——B3）。
pub async fn custom_model_test(
    model: crate::api_server::custom_models::CustomModel,
) -> Result<String, String> {
    // 与保存侧（custom_models::upsert）完全同口径的参数预检：给出明确错误而非
    // 透传上游 4xx。base_url 必须先过 norm_base 归一（scheme 小写 + 剥默认端口
    // 443/80 + 去尾斜杠），校验镜像 upsert——否则 HTTPS://x:443/ 能保存、此处
    // 探活却被大小写敏感 starts_with 拒绝，两侧口径分裂（port main 2fe9396）
    let mut cm = model;
    cm.name = cm.name.trim().to_string();
    cm.base_url = crate::api_server::custom_models::norm_base(&cm.base_url);
    if cm.name.is_empty() {
        return Err("请先填写模型名称".into());
    }
    if cm.base_url.is_empty()
        || (!cm.base_url.starts_with("http://") && !cm.base_url.starts_with("https://"))
    {
        return Err("API 地址必须以 http:// 或 https:// 开头".into());
    }
    let handle = tokio::task::spawn_blocking(move || crate::api_server::custom_route::probe(&cm));
    match tokio::time::timeout(std::time::Duration::from_secs(30), handle).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(format!("测试任务失败: {e}")),
        Err(_) => Err("测试超时（30 秒）".into()),
    }
}

/// 自定义上游熔断状态快照（P3 可观测）：每条仍在冷却中的上游
/// (cm.id, 连续失败片段数, 剩余冷却秒)。UI 徽标消费，与 custom_models_list
/// 按 id 关联展示「熔断中」态；重启清零（内存态）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CustomUpstreamCircuitStatus {
    pub id: String,
    pub fails: u32,
    pub cooling_secs: u64,
}

pub fn custom_lb_status() -> Vec<CustomUpstreamCircuitStatus> {
    crate::api_server::custom_lb::circuit_snapshot()
        .into_iter()
        .map(|(id, fails, cooling_secs)| CustomUpstreamCircuitStatus { id, fails, cooling_secs })
        .collect()
}

/// Trae 模型元数据人工覆盖（L1 覆盖层，键 canonical_id；编辑后聚合视图即时生效）
pub fn trae_model_meta_set(
    state: &AppState,
    model: String,
    meta: crate::api_server::unified_catalog::TraeModelMeta,
) -> Result<(), String> {
    crate::api_server::unified_catalog::meta_set(&state.data_dir, &model, meta)
}

/// 读取 Trae 模型元数据人工覆盖（编辑弹框回显用；None = 无人工值，交由自动来源链）
pub fn trae_model_meta_get(
    state: &AppState,
    model: String,
) -> Option<crate::api_server::unified_catalog::TraeModelMeta> {
    crate::api_server::unified_catalog::load_meta(&state.data_dir)
        .remove(&crate::api_server::unified_catalog::canonical_id(&model))
}

/// 清除 Trae 模型元数据人工覆盖；返回是否存在过
pub fn trae_model_meta_clear(state: &AppState, model: String) -> Result<bool, String> {
    crate::api_server::unified_catalog::meta_clear(&state.data_dir, &model)
}

// ==================== 按模型长上下文（按池隔离：Trae 开关 / Qoder 数值） ====================

/// Trae 长上下文开关视图：已开启的模型（canonical_id）；未列出 = 跟随上游
#[derive(Debug, Clone, serde::Serialize)]
pub struct TraeLongContextView {
    pub enabled: Vec<String>,
}

pub fn trae_long_context_list(state: &AppState) -> TraeLongContextView {
    TraeLongContextView {
        enabled: crate::api_server::context_window::trae_list(&state.data_dir)
            .into_iter()
            .collect(),
    }
}

/// 开启/关闭单模型长上下文（仅 Trae 池）；支持表外模型拒绝开启。返回生效状态
pub fn trae_long_context_set(state: &AppState, model: String, enabled: bool) -> Result<bool, String> {
    crate::api_server::context_window::trae_set(&state.data_dir, &model, enabled)
}

/// Qoder 上下文长度单条（管理面列表行）
#[derive(Debug, Clone, serde::Serialize)]
pub struct QoderContextLengthItem {
    pub model: String,
    pub tokens: u64,
}

/// Qoder 上下文长度视图：已设置条目 + 合法区间（未列出的模型 = 跟随上游）
#[derive(Debug, Clone, serde::Serialize)]
pub struct QoderContextLengthView {
    pub items: Vec<QoderContextLengthItem>,
    pub min: u64,
    pub max: u64,
}

pub fn qoder_context_length_list(state: &AppState) -> QoderContextLengthView {
    use crate::api_server::context_window as cw;
    QoderContextLengthView {
        items: cw::qoder_list(&state.data_dir)
            .into_iter()
            .map(|(model, tokens)| QoderContextLengthItem { model, tokens })
            .collect(),
        min: cw::QODER_MIN_TOKENS,
        max: cw::QODER_MAX_TOKENS,
    }
}

/// 设置单模型 Qoder 上下文长度（仅 Qoder 池）；`tokens` 为 null/0 = 清除（跟随上游）。
/// 保存即对下一请求生效（config_cache 显式失效），返回生效值
pub fn qoder_context_length_set(
    state: &AppState,
    model: String,
    tokens: Option<u64>,
) -> Result<Option<u64>, String> {
    crate::api_server::context_window::qoder_set(&state.data_dir, &model, tokens)
}

// ==================== 单元测试：pool_set 合并语义（调度策略收口） ====================

#[cfg(test)]
mod pool_merge_tests {
    use super::merge_pool_set;
    // effective_wb_uids 已下沉 api_server::runtime（原本文件内定义，平移期不重复定义）
    use crate::api_server::runtime::effective_wb_uids;
    use crate::models::ApiPoolFile;

    /// 模拟已存在的 api_pool.json（各字段均非默认值，验证"保留"是否生效）
    fn existing() -> ApiPoolFile {
        ApiPoolFile {
            trae_enabled: true,
            enabled_uids: vec!["u1".into()],
            strategy: "weighted".into(),
            wb_strategy: "p2c".into(),
            qoder_strategy: "random".into(),
            group_ids: vec!["g1".into()],
            wb_enabled: true,
            wb_default_thinking: true,
            wb_tool_exec: false,
            wb_bg_downgrade: false,
            wb_longctx_downgrade: true,
            wb_hedge_threshold_ms: 8000,
            trae_account_concurrency_limit: 2,
            trae_pool_sticky_ttl_secs: 600,
            trae_sticky_ttl_secs: 2400,
            trae_hedge_threshold_ms: 5000,
            wb_sticky_ttl_secs: 3600,
            wb_account_concurrency_limit: 2,
            wb_pool_sticky_ttl_secs: 620,
            wb_enabled_uids: Vec::new(),
            wb_group_ids: vec!["wg1".into()],
            qoder_enabled: true,
            qoder_enabled_uids: vec!["qd-1".into()],
            qoder_hedge_threshold_ms: 6000,
            qoder_sticky_enabled: true,
            qoder_flash_free_rate: true,
            qoder_account_concurrency_limit: 3,
            qoder_pool_sticky_ttl_secs: 900,
            qoder_sticky_ttl_secs: 3600,
            qoder_group_ids: Vec::new(),
            trae_tag_ids: Vec::new(),
            wb_tag_ids: Vec::new(),
            qoder_tag_ids: Vec::new(),
            // buddy-ai 独立池字段：merge_pool_set 测试关注 WB/Qoder 保留语义，
            // 新增池字段取 Default（false/0/空，与 Batch 4 pool_set 接线前口径一致）
            // issue #213：伪流式/预算/keep-alive 给非默认值，验证 merge 原样保留
            wb_pseudo_stream: true,
            buddy_ai_pseudo_stream: true,
            trae_pseudo_stream: true,
            pseudo_keepalive_secs: 7,
            wb_retry_budget: 3,
            buddy_ai_retry_budget: 4,
            pseudo_ttft_fallback_secs: 12,
            ..Default::default()
        }
    }

    /// 测试便捷封装：显式命中的字段生效，其余 None（保留原值）。
    /// 避免位置参数裸传 None 的脆弱写法（每加一个池字段就要全量改一遍）。
    #[derive(Default)]
    struct PoolSet {
        strategy: Option<String>,
        wb_strategy: Option<String>,
        group_ids: Option<Vec<String>>,
        wb_group_ids: Option<Vec<String>>,
        wb_enabled: Option<bool>,
        wb_default_thinking: Option<bool>,
        wb_tool_exec: Option<bool>,
        wb_bg_downgrade: Option<bool>,
        wb_longctx_downgrade: Option<bool>,
        wb_hedge_threshold_ms: Option<u64>,
        trae_account_concurrency_limit: Option<u32>,
        trae_pool_sticky_ttl_secs: Option<u64>,
        trae_sticky_ttl_secs: Option<u64>,
        trae_hedge_threshold_ms: Option<u64>,
        wb_sticky_ttl_secs: Option<u64>,
        wb_account_concurrency_limit: Option<u32>,
        wb_pool_sticky_ttl_secs: Option<u64>,
        qoder_account_concurrency_limit: Option<u32>,
        qoder_pool_sticky_ttl_secs: Option<u64>,
        qoder_sticky_ttl_secs: Option<u64>,
        wb_uids: Option<Vec<String>>,
        qoder_enabled: Option<bool>,
        qoder_hedge_threshold_ms: Option<u64>,
        qoder_sticky_enabled: Option<bool>,
        qoder_flash_free_rate: Option<bool>,
        qoder_uids: Option<Vec<String>>,
        qoder_group_ids: Option<Vec<String>>,
        qoder_strategy: Option<String>,
        trae_enabled: Option<bool>,
        buddy_ai_sticky_enabled: Option<bool>,
        buddy_ai_pool_sticky_ttl_secs: Option<u64>,
        // 各池保留积分阈值（issue #91 per-pool 化）：Some 显式覆盖，None = 保留原值
        trae_reserve_credits: Option<f64>,
        wb_reserve_credits: Option<f64>,
        qoder_reserve_credits: Option<f64>,
        buddy_ai_reserve_credits: Option<f64>,
        codearts_reserve_credits: Option<f64>,
    }

    #[allow(clippy::too_many_arguments)]
    fn pool_set(
        existing: &ApiPoolFile,
        uids: Vec<String>,
        p: PoolSet,
    ) -> ApiPoolFile {
        merge_pool_set(
            existing,
            uids,
            p.strategy,
            p.wb_strategy,
            p.group_ids,
            p.wb_group_ids,
            p.wb_enabled,
            p.wb_default_thinking,
            p.wb_tool_exec,
            p.wb_bg_downgrade,
            p.wb_longctx_downgrade,
            p.wb_hedge_threshold_ms,
            p.trae_account_concurrency_limit,
            p.trae_pool_sticky_ttl_secs,
            p.wb_sticky_ttl_secs,
            p.trae_sticky_ttl_secs,
            p.trae_hedge_threshold_ms,
            p.wb_account_concurrency_limit,
            p.wb_pool_sticky_ttl_secs,
            p.qoder_account_concurrency_limit,
            p.qoder_pool_sticky_ttl_secs,
            p.qoder_sticky_ttl_secs,
            p.wb_uids,
            p.qoder_enabled,
            p.qoder_hedge_threshold_ms,
            p.qoder_sticky_enabled,
            p.qoder_flash_free_rate,
            p.qoder_uids,
            p.qoder_group_ids,
            p.qoder_strategy,
            p.trae_enabled,
            p.buddy_ai_sticky_enabled,
            p.buddy_ai_pool_sticky_ttl_secs,
            p.trae_reserve_credits,
            p.wb_reserve_credits,
            p.qoder_reserve_credits,
            p.buddy_ai_reserve_credits,
            p.codearts_reserve_credits,
        )
    }

    #[test]
    fn none_fields_preserve_existing() {
        // 只改成员（uids 必传覆盖），其余未传 → 全部保留原值（含 F-76/F-77 新参数）
        let m = pool_set(&existing(), vec!["u2".into()], PoolSet::default());
        assert_eq!(m.enabled_uids, vec!["u2".to_string()]);
        assert_eq!(m.strategy, "weighted");
        assert_eq!(m.wb_strategy, "p2c");
        assert_eq!(m.group_ids, vec!["g1".to_string()]);
        // wb_group_ids 未传 → 保留原值
        assert_eq!(m.wb_group_ids, vec!["wg1".to_string()]);
        assert!(m.wb_enabled);
        assert!(m.wb_default_thinking);
        assert!(!m.wb_tool_exec);
        assert!(!m.wb_bg_downgrade);
        // F-76/F-77 新参数未传 → 保留原值
        assert!(m.wb_longctx_downgrade);
        assert_eq!(m.wb_hedge_threshold_ms, 8000);
        // per-pool 三参数 + Trae 对冲未传 → 保留原值
        assert_eq!(m.trae_account_concurrency_limit, 2);
        assert_eq!(m.trae_pool_sticky_ttl_secs, 600);
        assert_eq!(m.trae_sticky_ttl_secs, 2400);
        assert_eq!(m.trae_hedge_threshold_ms, 5000);
        assert_eq!(m.wb_account_concurrency_limit, 2);
        assert_eq!(m.wb_pool_sticky_ttl_secs, 620);
        assert_eq!(m.wb_sticky_ttl_secs, 3600);
        assert_eq!(m.qoder_account_concurrency_limit, 3);
        assert_eq!(m.qoder_pool_sticky_ttl_secs, 900);
        assert_eq!(m.qoder_sticky_ttl_secs, 3600);
        // qoder 参数未传 → 保留原值
        assert!(m.qoder_enabled);
        assert_eq!(m.qoder_enabled_uids, vec!["qd-1".to_string()]);
        assert_eq!(m.qoder_hedge_threshold_ms, 6000);
        assert!(m.qoder_sticky_enabled);
        assert_eq!(m.qoder_strategy, "random");
        assert!(m.trae_enabled);
        // issue #213：伪流式/重试预算/keep-alive 未传 → 原样保留（merge 不消费）
        assert!(m.wb_pseudo_stream);
        assert!(m.buddy_ai_pseudo_stream);
        assert!(m.trae_pseudo_stream);
        assert_eq!(m.pseudo_keepalive_secs, 7);
        assert_eq!(m.wb_retry_budget, 3);
        assert_eq!(m.buddy_ai_retry_budget, 4);
        // issue #213 P3-3：首字降级阈值未传 → 原样保留（merge 不消费）
        assert_eq!(m.pseudo_ttft_fallback_secs, 12);
        // issue #91 per-pool 化：保留积分未传 → 原样保留（显式值/None 各自保真）
        assert_eq!(m.trae_reserve_credits, None);
        assert_eq!(m.wb_reserve_credits, None);
    }

    #[test]
    fn reserve_credits_explicit_overrides_and_none_preserves() {
        // issue #91 per-pool 化：Some 显式覆盖本池值；None 保留 existing（含 None 跟随全局）
        let mut base = existing();
        base.trae_reserve_credits = Some(30.0);
        base.wb_reserve_credits = Some(40.0);
        base.buddy_ai_reserve_credits = Some(60.0);
        let p = PoolSet {
            // trae 显式覆盖为 0（关闭过滤）；qoder None→显式 80；codearts None→显式 15
            trae_reserve_credits: Some(0.0),
            qoder_reserve_credits: Some(80.0),
            codearts_reserve_credits: Some(15.0),
            ..Default::default()
        };
        let m = pool_set(&base, vec!["u1".into()], p);
        assert_eq!(m.trae_reserve_credits, Some(0.0));
        assert_eq!(m.wb_reserve_credits, Some(40.0), "未传应保留原显式值");
        assert_eq!(m.qoder_reserve_credits, Some(80.0));
        assert_eq!(m.buddy_ai_reserve_credits, Some(60.0));
        assert_eq!(m.codearts_reserve_credits, Some(15.0));
    }

    #[test]
    fn effective_reserve_pool_first_global_fallback_clamp() {
        // 生效值口径：显式值优先 → None 跟随全局 → 负值防御归零
        use super::effective_reserve;
        assert_eq!(effective_reserve(Some(30.0), 50.0), 30.0);
        assert_eq!(effective_reserve(Some(0.0), 50.0), 0.0, "显式 0 = 关闭本池过滤");
        assert_eq!(effective_reserve(None, 50.0), 50.0, "未设置跟随全局");
        assert_eq!(effective_reserve(Some(-5.0), 50.0), 0.0, "负值归零防御");
        assert_eq!(effective_reserve(None, -3.0), 0.0, "全局负值同样归零");
    }

    #[test]
    fn pseudo_ttft_fallback_defaults_to_10_when_missing() {
        // issue #213 P3-3：旧池文件缺 pseudo_ttft_fallback_secs 字段 → serde 默认 10s
        //（与 F-34 首字超时对齐），热升级后伪流式降级阈值不漂移
        let mut v = serde_json::to_value(ApiPoolFile::default()).expect("默认池配置可序列化");
        v.as_object_mut()
            .expect("池配置序列化为对象")
            .remove("pseudo_ttft_fallback_secs");
        let pf: ApiPoolFile = serde_json::from_value(v).expect("缺字段反序列化走 serde 默认值");
        assert_eq!(pf.pseudo_ttft_fallback_secs, 10);
    }

    #[test]
    fn trae_save_migrates_legacy_wb_uids() {
        // 旧版共享白名单混存 wb- 条目：Trae 页保存（未传 wb_uids）时 wb- 条目
        // 从 enabled_uids 剥离并迁移进 wb_enabled_uids，Buddy 池成员不丢失
        let mut legacy = existing();
        legacy.enabled_uids = vec!["1001".into(), "wb-abc".into(), "1002".into()];
        legacy.wb_enabled_uids = Vec::new();
        let m = pool_set(
            &legacy,
            vec!["1001".into(), "wb-abc".into(), "1002".into(), "wb-def".into()],
            PoolSet::default(),
        );
        // Trae 白名单剥离 wb- 条目
        assert_eq!(m.enabled_uids, vec!["1001".to_string(), "1002".to_string()]);
        // 仅 existing 混存的 wb- 条目迁移进 WB 白名单；传入名单中的未知 wb- 条目
        // （wb-def，非本次迁移来源）不并入，随剥离丢弃（白名单隔离语义）
        assert_eq!(m.wb_enabled_uids, vec!["wb-abc".to_string()]);
    }

    #[test]
    fn explicit_wb_uids_override() {
        // Buddy 页勾选保存：显式传 wb_uids → 覆盖（不再走旧数据迁移）
        let mut legacy = existing();
        legacy.enabled_uids = vec!["u1".into(), "wb-old".into()];
        let m = pool_set(
            &legacy,
            vec!["u1".into()],
            PoolSet { wb_uids: Some(vec!["wb-new".to_string()]), ..Default::default() },
        );
        assert_eq!(m.wb_enabled_uids, vec!["wb-new".to_string()]);
        assert_eq!(m.enabled_uids, vec!["u1".to_string()]);
    }

    #[test]
    fn effective_wb_uids_priority() {
        use crate::api_server::pool::WbSyncAccount;
        let acc = |uid: &str| WbSyncAccount {
            uid: uid.into(),
            name: String::new(),
            token: "t".into(),
            domain: String::new(),
            enterprise_id: String::new(),
            global_region: false,
            credits: None,
            credits_expire_at: None,
            credits_fetched_at: None,
            needs_relogin: false,
            group_id: String::new(),
        };
        let accounts = vec![acc("wb-a"), acc("wb-b")];
        // ① 显式白名单优先
        let mut pf = existing();
        pf.wb_enabled_uids = vec!["wb-a".into()];
        assert_eq!(effective_wb_uids(&pf, &accounts), vec!["wb-a".to_string()]);
        // ② 旧混存 wb- 条目沿用
        pf.wb_enabled_uids = Vec::new();
        pf.enabled_uids = vec!["1001".into(), "wb-b".into()];
        assert_eq!(effective_wb_uids(&pf, &accounts), vec!["wb-b".to_string()]);
        // ③ 两者皆空 = 全部含凭证账号自动入池（fail-open）
        pf.enabled_uids = vec!["1001".into()];
        assert_eq!(
            effective_wb_uids(&pf, &accounts),
            vec!["wb-a".to_string(), "wb-b".to_string()]
        );
    }

    #[test]
    fn some_fields_override_and_empty_string_is_legal_value() {
        // 显式空串 = "跟随默认"合法值（区别于 None 未传）；显式空数组 = 清空分组
        let m = pool_set(
            &existing(),
            vec![],
            PoolSet {
                strategy: Some("p2c".into()),
                wb_strategy: Some(String::new()),
                group_ids: Some(vec![]),
                // wb_group_ids 显式覆盖
                wb_group_ids: Some(vec!["wg2".into()]),
                wb_enabled: Some(false),
                wb_default_thinking: Some(false),
                wb_tool_exec: Some(true),
                wb_bg_downgrade: Some(true),
                wb_longctx_downgrade: Some(false),
                wb_hedge_threshold_ms: Some(3000),
                trae_account_concurrency_limit: Some(0),
                trae_pool_sticky_ttl_secs: Some(60),
                wb_sticky_ttl_secs: Some(120),
                // per-pool 三参数显式传入 → 覆盖；Trae 对冲阈值未传 → 保留
                trae_sticky_ttl_secs: Some(90),
                wb_account_concurrency_limit: Some(4),
                wb_pool_sticky_ttl_secs: Some(45),
                qoder_account_concurrency_limit: Some(5),
                qoder_pool_sticky_ttl_secs: Some(70),
                qoder_sticky_ttl_secs: Some(100),
                ..Default::default()
            },
        );
        assert_eq!(m.strategy, "p2c");
        assert_eq!(m.wb_strategy, "");
        assert!(m.group_ids.is_empty());
        assert_eq!(m.wb_group_ids, vec!["wg2".to_string()]);
        assert!(!m.wb_enabled);
        assert!(!m.wb_default_thinking);
        assert!(m.wb_tool_exec);
        assert!(m.wb_bg_downgrade);
        // F-76/F-77 新参数显式传入 → 覆盖
        assert!(!m.wb_longctx_downgrade);
        assert_eq!(m.wb_hedge_threshold_ms, 3000);
        assert_eq!(m.trae_account_concurrency_limit, 0);
        assert_eq!(m.trae_pool_sticky_ttl_secs, 60);
        assert_eq!(m.wb_sticky_ttl_secs, 120);
        // per-pool 三参数显式传入 → 覆盖
        assert_eq!(m.trae_sticky_ttl_secs, 90);
        assert_eq!(m.trae_hedge_threshold_ms, 5000);
        assert_eq!(m.wb_account_concurrency_limit, 4);
        assert_eq!(m.wb_pool_sticky_ttl_secs, 45);
        assert_eq!(m.qoder_account_concurrency_limit, 5);
        assert_eq!(m.qoder_pool_sticky_ttl_secs, 70);
        assert_eq!(m.qoder_sticky_ttl_secs, 100);
    }

    #[test]
    fn strategy_only_caller_does_not_touch_wb_and_flags() {
        // Trae 资源调度页收口后只保存成员/分组：不传 strategy/wb_strategy/开关组 → 均保留
        let m = pool_set(
            &existing(),
            vec!["u1".into(), "u3".into()],
            PoolSet { group_ids: Some(vec!["g2".into()]), ..Default::default() },
        );
        assert_eq!(m.enabled_uids.len(), 2);
        assert_eq!(m.group_ids, vec!["g2".to_string()]);
        assert_eq!(m.strategy, "weighted");
        assert_eq!(m.wb_strategy, "p2c");
        assert!(m.wb_enabled);
    }

    #[test]
    fn empty_existing_preserves_nothing_but_fills_defaults() {
        // 旧版 api_pool.json（无策略字段）+ 只传成员：策略落为空串（运行时 parse 回退 expire_first）；
        // F-76/F-77 新参数未传 → serde default 生效（对冲 8s、并发=1、池粘性 300s）
        let m = pool_set(&ApiPoolFile::default(), vec!["u1".into()], PoolSet::default());
        assert_eq!(m.strategy, "");
        assert_eq!(m.wb_strategy, "");
        assert!(m.group_ids.is_empty());
        assert!(!m.wb_enabled);
        assert!(!m.wb_longctx_downgrade);
        assert_eq!(m.wb_hedge_threshold_ms, 8000);
        assert_eq!(m.trae_account_concurrency_limit, 1);
        assert_eq!(m.trae_pool_sticky_ttl_secs, 300);
        assert_eq!(m.trae_sticky_ttl_secs, 1800);
        assert_eq!(m.trae_hedge_threshold_ms, 8000);
        assert_eq!(m.wb_account_concurrency_limit, 1);
        assert_eq!(m.wb_pool_sticky_ttl_secs, 300);
        assert_eq!(m.wb_sticky_ttl_secs, 1800);
        assert_eq!(m.qoder_account_concurrency_limit, 1);
        assert_eq!(m.qoder_pool_sticky_ttl_secs, 300);
        assert_eq!(m.qoder_sticky_ttl_secs, 1800);
        assert!(m.trae_enabled);
    }
}

/// WB 池装配指纹成对锁定（审查 2026-11-06）：巡检线程 DB 侧 `wb_pool_fingerprint`
/// 手工复刻运行侧 `ApiPool::config_fingerprint` 口径，两侧无共享实现——任一侧
/// 漂移（加字段/改排序/改门槛）即永久失配，巡检会误判不一致并按退避节奏无限
/// 重建四池。本测试经 sync_from_wb 真实建池后断言两侧指纹逐策略相等
#[cfg(test)]
mod wb_fingerprint_pairing_tests {
    use super::wb_pool_fingerprint;
    use crate::api_server::pool::{ApiPool, PoolStrategy, WbSyncAccount};

    fn acc(uid: &str, token: &str, needs_relogin: bool) -> WbSyncAccount {
        WbSyncAccount {
            uid: uid.to_string(),
            name: format!("账号{uid}"),
            token: token.to_string(),
            domain: String::new(),
            enterprise_id: String::new(),
            global_region: false,
            credits: Some(100.0),
            credits_expire_at: None,
            credits_fetched_at: None,
            needs_relogin,
            group_id: String::new(),
        }
    }

    #[test]
    fn db_side_fingerprint_matches_runtime_pool_fingerprint() {
        let accounts = vec![
            acc("u1", "tok-1", false),
            acc("u2", "tok-2", true),  // needs_relogin → 池内 disabled 条目（enabled 位 0）
            acc("u3", "", false),      // 空 token：sync_from_wb 剔除（两侧同门槛）
            acc("u4", "tok-4", false), // 不在白名单：两侧同剔除
        ];
        // u5 在白名单但无账号记录：两侧同剔除
        let enabled: Vec<String> =
            ["u1", "u2", "u3", "u5"].iter().map(|s| s.to_string()).collect();
        let enabled_set: std::collections::HashSet<String> =
            enabled.iter().cloned().collect();
        // 空串 = WB 专属默认 fair_rotation（resolve_wb），并覆盖全部策略别名
        for strat in [
            "", "expire_first", "credit_first", "random", "weighted", "p2c", "fair_rotation",
        ] {
            let pool = ApiPool::new();
            pool.sync_from_wb(&accounts, &enabled);
            let effective = PoolStrategy::resolve_wb("expire_first", strat);
            pool.set_strategy(effective);
            assert_eq!(
                pool.config_fingerprint(),
                wb_pool_fingerprint(&accounts, &enabled_set, effective.as_str()),
                "wb_strategy 输入 = {strat:?} 两侧装配指纹不一致"
            );
        }

        // T3 回归（CN 账号删除/替换后巡检指纹收敛）：全量重建须移除已删 CN 账号
        //（domain 空、global_region=false），重建后运行池指纹与 DB 侧指纹立即一致
        let pool = ApiPool::new();
        let effective = PoolStrategy::resolve_wb("expire_first", "");
        pool.set_strategy(effective);
        let init_accounts = vec![acc("cn1", "tok-1", false), acc("cn2", "tok-2", false)];
        let init_enabled: Vec<String> = vec!["cn1".into(), "cn2".into()];
        pool.sync_from_wb(&init_accounts, &init_enabled);
        let next_accounts = vec![acc("cn1", "tok-1", false), acc("cn3", "tok-3", false)];
        let next_enabled: Vec<String> = vec!["cn1".into(), "cn3".into()];
        let next_enabled_set: std::collections::HashSet<String> =
            next_enabled.iter().cloned().collect();
        pool.sync_from_wb(&next_accounts, &next_enabled);
        assert_eq!(pool.count(), 2);
        assert_eq!(
            pool.config_fingerprint(),
            wb_pool_fingerprint(&next_accounts, &next_enabled_set, effective.as_str()),
            "删除/替换 CN 账号后运行池指纹须与 DB 侧口径一致收敛"
        );
    }
}
