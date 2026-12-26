use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use tauri::{Manager, State};

use crate::fs_utils;
use crate::models::{
    AccountCooldownsFile, ApiPoolFile, ApiServiceStatus, DeviceMap, PoolStatus,
    RemainingCreditsFile,
};
use crate::state::AppState;

use crate::api_server::models_sync;
use crate::api_server::pool::{ApiPool, PoolStrategy};
use crate::api_server::server::{start_api_server, ApiServerHandle};
use crate::api_server::{ApiLogRecentResult, ApiLogger, ApiSharedState};

/// 运行时状态：服务器句柄 + 共享状态
pub struct ApiServerRuntime {
    pub handle: ApiServerHandle,
    pub shared: Arc<ApiSharedState>,
    pub started_at: u64,
}

/// 安全获取 Mutex 锁：若锁被毒化（panic 导致），仍恢复内部数据继续运行
fn safe_lock<'a, T>(m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// api_pool 整文档覆盖写互斥（审查修复清单 v1.4.9 B1，进程级叶子锁）：
/// api_pool 为 kv 整文档「load→merge→kv_set」模型，3 个写点
/// （pool_set / shared_groups delete ③段 / tags delete ③段）无互斥时并发互相
/// 覆盖丢配置。纪律：写点读改写+落盘持锁、热重载放锁外；写点均在池/org 锁
/// 释放后获取本锁，持锁期间严禁再取任何其他锁；启动迁移在 server bind 前执行
/// 无并发窗口，不取锁
pub(crate) static POOL_CFG_LOCK: Mutex<()> = Mutex::new(());

// ==================== 启停命令 ====================

/// 启动 API 服务核心逻辑（页面命令 / 托盘菜单共用）。
/// 成功后同步托盘菜单文本并发送系统通知。
pub async fn do_start(
    app: &tauri::AppHandle,
    state: &AppState,
    runtime: &Mutex<Option<ApiServerRuntime>>,
) -> Result<ApiServiceStatus, String> {
    // 检查是否已运行
    {
        let guard = safe_lock(runtime);
        if guard.is_some() {
            return Err("API 服务已在运行".into());
        }
    }

    // 网关设置（§8.1/§9.2）：port / default_model 改读 data/api_gateway_settings.json；
    // 新文件缺失时从 app_settings.json 旧字段一次性迁移（旧字段保留不删，防回滚）。
    // load 已将空 default_model 兜底为内置默认，无需再 trim 判空
    let gw = crate::api_server::gateway_settings::load(&state.data_dir);
    let port = gw.port;

    // 代理循环说明：ureq 2.12 未启用 proxy-from-env feature，构建 Agent 时
    // 既不读 HTTP(S)_PROXY/NO_PROXY 环境变量、也不读系统代理，Agent 未显式
    // 配置 proxy 即直连，不会形成 127.0.0.1:8899 回环。
    // 旧实现曾进程级 set_var("NO_PROXY","*")：多线程下 setenv 有竞态
    // （Rust 2024 已标 unsafe），且污染 python 签到等子进程的代理行为，已移除
    let default_model = gw.default_model;

    // 读取账号数据、冷却状态、剩余积分（账号经 vault 解密还原明文 jwt）
    let accounts = crate::vault::load_accounts(state);
    // SQLite 化（P2）：api_pool.json → kv `api_pool`（含 Buddy 旧共享值迁移）
    let pool_file = load_pool_file(&state.data_dir);
    // SQLite 化（P3）：groups/cooldowns/remaining_credits/device_map 经 store 读取
    let groups_file: crate::models::GroupsFile =
        crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
    let cooldowns_file: AccountCooldownsFile =
        crate::store::docs::account_cooldowns_load(&crate::store::db(&state.data_dir));
    let credits_file: RemainingCreditsFile =
        crate::store::docs::remaining_credits_load(&crate::store::db(&state.data_dir));

    // 调度策略（T10）：api_pool.json.strategy，空/未知值回退 expire_first
    let strategy = crate::api_server::pool::PoolStrategy::parse(&pool_file.strategy);

    // ===== 启动诊断日志：详细记录账号池资源情况 =====
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务启动-账号池诊断: total_accounts={} enabled_in_pool={} strategy={} group_filter={} cooldowns={} credits_entries={}",
            accounts.accounts.len(),
            pool_file.enabled_uids.len(),
            strategy.as_str(),
            if pool_file.group_ids.is_empty() { "all".to_string() } else { pool_file.group_ids.join(",") },
            cooldowns_file.cooldowns.len(),
            credits_file.credits.len(),
        ),
    );

    // 逐账号诊断：哪些会被加入池，哪些会被跳过及原因
    let enabled_set: std::collections::HashSet<&str> =
        pool_file.enabled_uids.iter().map(|s| s.as_str()).collect();
    let group_filter: Option<std::collections::HashSet<&str>> = if pool_file.group_ids.is_empty() {
        None
    } else {
        Some(pool_file.group_ids.iter().map(|s| s.as_str()).collect())
    };
    // 诊断口径与池装配一致：通用积分余额/到期（老缓存账号回退混合口径）
    let merged_expires = merge_pool_expire_times(&credits_file);
    // 同 uid 重复条目告警：服务端同 uid 即同一账号，池装配与凭证更新仅按 uid 单条生效，
    // 多条目会加剧「多账号」错觉（issue #80）；建议保留一条、删除多余
    let mut seen_uids: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for a in &accounts.accounts {
        if let Some(uid) = a.user_id.as_deref() {
            match seen_uids.get(uid) {
                Some(first_name) => fs_utils::app_log(
                    &state.data_dir,
                    &format!(
                        "  账号池告警: 发现重复 uid={}（已有账号 [{}]，当前账号 [{}]）；池装配与凭证更新仅按 uid 单条生效，建议保留一条、删除多余条目",
                        uid, first_name, a.name
                    ),
                ),
                None => {
                    seen_uids.insert(uid, a.name.as_str());
                }
            }
        }
    }
    for a in &accounts.accounts {
        let uid = a.user_id.as_deref().unwrap_or("(none)");
        let name = &a.name;
        if !enabled_set.contains(uid) {
            fs_utils::app_log(
                &state.data_dir,
                &format!("  账号池跳过: name={} uid={} reason=not_in_enabled_list", name, uid),
            );
        } else if !group_filter.as_ref().map_or(true, |f| {
            groups_file.membership.get(uid).map_or(false, |g| f.contains(g.as_str()))
        }) {
            fs_utils::app_log(
                &state.data_dir,
                &format!("  账号池跳过: name={} uid={} reason=not_in_selected_group", name, uid),
            );
        } else {
            // 检查冷却和积分状态
            let cd = cooldowns_file.cooldowns.get(uid);
            let credits = credits_file
                .general
                .get(uid)
                .copied()
                .or_else(|| credits_file.credits.get(uid).copied());
            let expire = merged_expires.get(uid).copied();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let status = if cd.map_or(false, |c| c.error_type == "SessionDead") {
                "SessionDead(disabled)".to_string()
            } else if cd.map_or(false, |c| c.until > 0 && now < c.until) {
                format!("cooldown(remaining={}s)", cd.unwrap().until - now)
            } else if let Some(exp) = expire {
                if exp > 0 && exp < now {
                    "credits_expired".to_string()
                } else if let Some(c) = credits {
                    if c <= 0.0 {
                        "zero_credits".to_string()
                    } else {
                        "healthy".to_string()
                    }
                } else {
                    "healthy(no_credits_info)".to_string()
                }
            } else {
                "healthy(no_expiry)".to_string()
            };
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "  账号池纳入: name={} uid={} credits={} expire={} status={}",
                    name, uid,
                    credits.map(|c| format!("{:.0}", c)).unwrap_or_else(|| "None".into()),
                    expire.map(|e| e.to_string()).unwrap_or_else(|| "None".into()),
                    status,
                ),
            );
        }
    }

    // 创建池并同步（装配逻辑抽公共函数：do_start 与凭据变更热重载共用，见 apply_pool_snapshot）
    let pool = ApiPool::new();
    pool.set_strategy(strategy);
    let wb_pool = ApiPool::new();
    let qoder_pool = ApiPool::new();
    let buddy_ai_pool = ApiPool::new();
    let codearts_pool = ApiPool::new();
    // 冷却/禁用标记落 app.log（F-80）：四池注入 (data_dir, 池标签)，
    // note_error 打冷却/禁用时同步写 `account cooldown: pool=…` 便于排查跨池回退链路
    pool.set_log_ctx(&state.data_dir, "trae");
    wb_pool.set_log_ctx(&state.data_dir, "buddy");
    qoder_pool.set_log_ctx(&state.data_dir, "qoder");
    buddy_ai_pool.set_log_ctx(&state.data_dir, "buddy-ai");
    codearts_pool.set_log_ctx(&state.data_dir, "codearts");
    // 账号保留剩余积分（issue #91 per-pool 化）：各池显式值优先（0 = 关闭本池
    // 过滤），未单独设置（None）的池跟随全局 dispatch_policy.reserve_credits——
    // 存量 api_pool.json 缺键自动 None，升级后行为不变（默认取原全局配置迁移）。
    //（credits=0 时无过滤；Qoder 池 credits 恒 None 不受影响，保持口径一致仍设置）
    let reserve_global = crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits;
    // 严格版读池文件（审查 M1）：本函数是运行池 reserve_credits 的**初始装配写点**，
    // 宽松版读失败折 Default（五池显式值全 None）会把各池显式值静默丢成「跟随全局」
    // ——且巡检热重载（reload_pools_if_running→apply_pool_snapshot）只重建成员、
    // 不重设 reserve_credits，丢失会持续到重启或下次保存。读失败跳过显式值装配、
    // 保留全局默认（行为=全部跟随全局），落日志留痕供排查
    let pool_cfg = load_pool_file_checked(&state.data_dir);
    if let Err(e) = &pool_cfg {
        fs_utils::app_log(
            &state.data_dir,
            &format!("[api_pool] 启动装配读取失败，保留积分显式值跳过装配（各池暂跟随全局默认，保存/重启自愈）: {e}"),
        );
    }
    let pool_cfg = pool_cfg.unwrap_or_default();
    pool.set_reserve_credits(effective_reserve(pool_cfg.trae_reserve_credits, reserve_global));
    wb_pool.set_reserve_credits(effective_reserve(pool_cfg.wb_reserve_credits, reserve_global));
    qoder_pool.set_reserve_credits(effective_reserve(pool_cfg.qoder_reserve_credits, reserve_global));
    buddy_ai_pool.set_reserve_credits(effective_reserve(
        pool_cfg.buddy_ai_reserve_credits,
        reserve_global,
    ));
    codearts_pool.set_reserve_credits(effective_reserve(
        pool_cfg.codearts_reserve_credits,
        reserve_global,
    ));
    let (pool_count, wb_uids_len, wb_accounts_total, qoder_count, codearts_count) =
        match apply_pool_snapshot(state, &pool, &wb_pool, &qoder_pool, &buddy_ai_pool, &codearts_pool) {
            Ok(t) => t,
            Err(e) => {
                // 启动期唯一存留降级口径：以空池启动（巡检热重载/凭据变更重载自愈）
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("[api_pool] 启动装配读失败，以空池启动（重载自愈）: {e}"),
                );
                (0, 0, 0, 0, 0)
            }
        };

    let healthy_count = pool.diagnose().iter().filter(|d| d.reason.starts_with("healthy")).count();
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务启动-池状态: pool_size={} healthy={} port={}",
            pool_count, healthy_count, port,
        ),
    );

    // Buddy 池策略：wb_strategy 独立配置优先；空 = 加权公平轮转 fair_rotation（WB
    // 专属默认，PR #187；与 pool_set 热应用逻辑一致）
    let wb_strategy = crate::api_server::pool::PoolStrategy::resolve_wb(&pool_file.strategy, &pool_file.wb_strategy);
    let wb_healthy = wb_pool.diagnose().iter().filter(|d| d.reason.starts_with("healthy")).count();
    // issue #213 P3-1b：启动行附伪流式状态（pseudo_stream/budget 为 wb/buddy_ai 两档
    // 各自值，斜杠分隔；keepalive/ttft_fallback 为全局秒数）——日志侧即可确认配置生效，
    // 不必翻设置页
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务启动-WB上游池: enabled={} accounts={} healthy={} strategy={} whitelist={} (total_accounts={}) pseudo_stream={}/{}/{} budget={}/{} keepalive={}s ttft_fallback={}s",
            pool_file.wb_enabled,
            wb_pool.count(),
            wb_healthy,
            wb_strategy.as_str(),
            wb_uids_len,
            wb_accounts_total,
            pool_file.wb_pseudo_stream,
            pool_file.buddy_ai_pseudo_stream,
            pool_file.trae_pseudo_stream,
            pool_file.wb_retry_budget,
            pool_file.buddy_ai_retry_budget,
            pool_file.pseudo_keepalive_secs,
            pool_file.pseudo_ttft_fallback_secs,
        ),
    );
    wb_pool.set_strategy(wb_strategy);

    // Qoder 池启动概况（p3-3 + 池内策略）：开关默认 false，未启用时不产生告警噪音；
    // qoder_strategy 空 = 跟随 Trae 池策略（wb_strategy 已改公平轮转专属默认，不在此列）
    let qoder_strategy =
        crate::api_server::pool::PoolStrategy::resolve_qoder(&pool_file.strategy, &pool_file.qoder_strategy);
    qoder_pool.set_strategy(qoder_strategy);
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务启动-Qoder上游池: enabled={} accounts={} strategy={}",
            pool_file.qoder_enabled,
            qoder_count,
            qoder_strategy.as_str(),
        ),
    );

    // CodeArts 池启动概况（阶段2）：开关默认 false，未启用时不产生告警噪音；
    // codearts_strategy 空 = 跟随 Trae 池
    let codearts_strategy = crate::api_server::pool::PoolStrategy::resolve_codearts(
        &pool_file.strategy,
        &pool_file.codearts_strategy,
    );
    codearts_pool.set_strategy(codearts_strategy);
    // 目录同步：注册 data_dir（供 resolve/list 读取），并注入进程级目录缓存。
    // 同步任务由调度器/命令触发，此处仅注册路径，零网络 IO
    crate::tasks::codearts_catalog::set_data_dir(&state.data_dir);
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务启动-CodeArts上游池: enabled={} accounts={} strategy={}",
            pool_file.codearts_enabled,
            codearts_count,
            codearts_strategy.as_str(),
        ),
    );

    // buddy-ai 国际池启动概况（池内策略：buddy_ai_strategy 空 = 跟随 Trae 池，与 Qoder
    // 池同语义——wb_strategy 已改公平轮转专属默认，不在此列；开关默认 false，未启用时不产生告警噪音）
    let buddy_ai_strategy = crate::api_server::pool::PoolStrategy::resolve_buddy_ai(
        &pool_file.strategy,
        &pool_file.buddy_ai_strategy,
    );
    buddy_ai_pool.set_strategy(buddy_ai_strategy);
    // G7 审查修复：补 accounts 计数——WB/Qoder 池启动日志均带账号数，buddy-ai 池
    // 原先只记开关与策略，导入/同步是否落号无法从启动日志确认（排查盲区）
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务启动-BuddyAI国际池: enabled={} accounts={} strategy={}",
            pool_file.buddy_ai_enabled,
            buddy_ai_pool.count(),
            buddy_ai_strategy.as_str(),
        ),
    );

    // 池为空时给出明确警告：分别指明是哪个池——Trae 池空 ≠ 全部资源不可用，
    // Buddy(WB) 池可能正常服务（2026-09-20 实测反馈：警告误导排查方向）
    let wb_pool_count = wb_pool.count(); // ApiPool 非 Copy：移入 shared 前取值
    let wb_summary = format!(
        "Buddy(WB)池 enabled={} accounts={} healthy={}",
        pool_file.wb_enabled,
        wb_pool_count,
        wb_healthy
    );
    if pool_count == 0 {
        if pool_file.wb_enabled && wb_pool.count() > 0 {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "警告: Trae 模型池为空（Trae 池请求不可用），{wb_summary} 可正常服务。\
如需 Trae 池，请在API服务页面勾选 Trae 账号并保存。",
                ),
            );
        } else {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "警告: 全部账号池为空或未启用！Trae 池: 0 个账号；{wb_summary}。\
请在API服务页面勾选账号并保存后再启动。",
                ),
            );
        }
    } else if healthy_count == 0 {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "警告: Trae 模型池中无健康账号（冷却/积分过期/SessionDead），{wb_summary}。\
请检查 Trae 账号状态或清除冷却。",
            ),
        );
    }

    // 指纹解析 data_dir 注册（issue #123）：settings 自定义路径读取需要，
    // 必须在首个 wb_client_fingerprint 调用（api 启动预检）前完成
    crate::api_server::wb_upstream::set_fingerprint_data_dir(&state.data_dir);

    let shared = Arc::new(ApiSharedState {
        pool,
        wb_pool,
        fallback_log_last_ms: std::sync::Mutex::new(std::collections::HashMap::new()),
        wb_enabled: std::sync::atomic::AtomicBool::new(pool_file.wb_enabled),
        wb_sanitize: std::sync::atomic::AtomicBool::new(true),
        // T5.3/T5.5/T5.6③ 开关（api_pool.json，serde default 兼容旧文件）
        wb_default_thinking: std::sync::atomic::AtomicBool::new(pool_file.wb_default_thinking),
        wb_tool_exec: std::sync::atomic::AtomicBool::new(pool_file.wb_tool_exec),
        wb_bg_downgrade: std::sync::atomic::AtomicBool::new(pool_file.wb_bg_downgrade),
        // F-76/F-77 新开关（api_pool.json，serde default 兼容旧文件）
        wb_longctx_downgrade: std::sync::atomic::AtomicBool::new(pool_file.wb_longctx_downgrade),
        wb_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(pool_file.wb_hedge_threshold_ms),
        // Trae 池竞速对冲阈值（F-76③ 同构，per-pool 独立配置）
        trae_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(pool_file.trae_hedge_threshold_ms),
        // per-pool 三参数：池粘性 TTL 三池各自配置（record_sticky 按胜出池取值）
        trae_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(
            pool_file.trae_pool_sticky_ttl_secs,
        ),
        wb_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(
            pool_file.wb_pool_sticky_ttl_secs,
        ),
        qoder_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(
            pool_file.qoder_pool_sticky_ttl_secs,
        ),
        buddy_ai_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(
            pool_file.buddy_ai_pool_sticky_ttl_secs,
        ),
        buddy_ai_sticky_enabled: std::sync::atomic::AtomicBool::new(
            pool_file.buddy_ai_sticky_enabled,
        ),
        buddy_ai_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(
            pool_file.buddy_ai_hedge_threshold_ms,
        ),
        // issue #213：伪流式开关/换号重试预算/keep-alive 间隔（api_pool.json，serde default 兼容旧文件）
        wb_pseudo_stream: std::sync::atomic::AtomicBool::new(pool_file.wb_pseudo_stream),
        buddy_ai_pseudo_stream: std::sync::atomic::AtomicBool::new(pool_file.buddy_ai_pseudo_stream),
        trae_pseudo_stream: std::sync::atomic::AtomicBool::new(pool_file.trae_pseudo_stream),
        wb_retry_budget: std::sync::atomic::AtomicU32::new(pool_file.wb_retry_budget),
        buddy_ai_retry_budget: std::sync::atomic::AtomicU32::new(pool_file.buddy_ai_retry_budget),
        pseudo_keepalive_secs: std::sync::atomic::AtomicU64::new(pool_file.pseudo_keepalive_secs),
        pseudo_ttft_fallback_secs: std::sync::atomic::AtomicU64::new(pool_file.pseudo_ttft_fallback_secs),
        // Qwen3.8-Flash 免费活动倍率覆盖（issue #111，api_pool.json，serde default 兼容旧文件）
        qoder_flash_free_rate: std::sync::atomic::AtomicBool::new(pool_file.qoder_flash_free_rate),
        wb_sticky: crate::api_server::wb_sticky::StickyStore::load(&state.data_dir),
        // Trae 池会话粘性存储（per-pool 批次新增）："t:" 命名空间与 wb/qoder 互不串绑
        trae_sticky: crate::api_server::wb_sticky::StickyStore::load_ns(&state.data_dir, "t:"),
        // buddy-ai 显式会话粘性存储（§4.2）："g:" 命名空间与 wb（无前缀）/q:"/t:" 互不串绑
        buddy_ai_sticky: crate::api_server::wb_sticky::StickyStore::load_ns(&state.data_dir, "g:"),
        // buddy-ai 独立池（§3.4 隔离清单）：开关默认关（dispatch 显式开启制）
        buddy_ai_pool,
        buddy_ai_enabled: std::sync::atomic::AtomicBool::new(pool_file.buddy_ai_enabled),
        listen_host: std::sync::Mutex::new("127.0.0.1".to_string()),
        pool_sticky: Mutex::new(std::collections::HashMap::new()),
        custom_upstream_sticky: Mutex::new(std::collections::HashMap::new()),
        custom_lb_counters: Mutex::new(std::collections::HashMap::new()),
        model_cooldowns: Mutex::new(std::collections::HashMap::new()),
        buddy_ai_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
        default_model,
        data_dir: state.data_dir.clone(),
        total_requests: std::sync::atomic::AtomicU64::new(0),
        inflight: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        active_uid: Mutex::new(None),
        last_error: Mutex::new(None),
        logger: ApiLogger::new(state.logs_dir()),
        debug_enabled: std::sync::atomic::AtomicBool::new(false),
        usage: Mutex::new(crate::api_server::usage::load(&state.data_dir)),
        usage_dirty: Mutex::new(Vec::new()),
        wb_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
        wb_probe_ok: std::sync::atomic::AtomicI64::new(-1),
        buddy_ai_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
        buddy_ai_probe_ok: std::sync::atomic::AtomicI64::new(-1),
        // Trae 401 自愈回调（issue #27 方案 B）：网关层无 AppState，闭包借 AppHandle
        // 每次取 State 调 refresh_jwt_impl(force=true)（全防护：锁/冷却/轮换/失效标记）
        trae_jwt_refresh: Some({
            let app = app.clone();
            std::sync::Arc::new(move |uid: &str| {
                let st = app.state::<AppState>();
                crate::commands::accounts::refresh_jwt_impl(&st, uid, true)
            })
        }),
        // issue #298 P2：WB 网关 401 升级置位回调——同账号连续 401 且同池交叉判定
        // 命中时借 AppHandle 取 AppState 落库 needs_relogin（此前网关侧 SessionDead
        // 仅内存态，HTML 401 更是恒 SoftRate，看板徽标与取号剔除无感知）
        wb_mark_needs_relogin: Some({
            let app = app.clone();
            std::sync::Arc::new(move |acct_id: &str, reason: &str| {
                let st = app.state::<AppState>();
                crate::tasks::wb_common::mark_needs_relogin(&st, acct_id, reason);
            })
        }),
        // Qoder 上游（p3-3）：专用池 + identity 回调注入。回调借 AppHandle 每次
        // 取 State 走 ensure_fresh 全防护链路（H-1 串行化锁 + PAT/客户端双通道
        // 惰性刷新 + 设备指纹合并注入）；凭证缺失返回 Err → 网关侧 SessionDead
        // 语义（禁用换号），未启用 Qoder 时回调不触发
        trae_enabled: std::sync::atomic::AtomicBool::new(pool_file.trae_enabled),
        qoder_pool,
        qoder_enabled: std::sync::atomic::AtomicBool::new(pool_file.qoder_enabled),
        qoder_identity: Some({
            let app = app.clone();
            std::sync::Arc::new(move |acct_id: &str| {
                let st = app.state::<AppState>();
                // 请求路径临期窗口 1h：1 小时内到期的令牌先刷再用，避免带着
                // 临期令牌发请求吃 401（对齐 qoder_refresh LAZY_HOURS>6 的调度
                // 语义，网关请求路径取更激进的短窗口）
                // 带超时 agent（整体 20s，审查修复）：ensure_fresh 临期时真发刷新
                // 请求，裸 Agent::new() 无超时会在 H-1 串行锁内挂起并阻塞同账号
                // 后续刷新
                let agent = crate::tasks::http_agent(20);
                let (creds, _, status) =
                    crate::tasks::qoder_common::ensure_fresh(&st, &agent, acct_id, 1);
                if creds.access_token.is_empty() {
                    // 审查修复：暂态失败（网络/5xx → refresh_failed）带标记前缀，
                    // 网关侧走 Server 熔断可自愈；仅永久失效（凭证缺失/过期需重登/
                    // PAT 被拒/refresh_token 被拒）走 SessionDead 永久禁用
                    return Err(match status {
                        // refresh_busy（H3）：跨进程刷新锁被他进程持有——暂态，
                        // 必须与 refresh_failed 同走熔断可自愈，否则会被误标
                        // SessionDead 永久禁用（误标恰是 H3 要消除的后果）；
                        // vault_down（issue #153 修复 2）：vault 系统性故障导致凭证
                        // 读空——暂态，同样走熔断，故障恢复后自动自愈
                        "refresh_failed" | "refresh_busy" | "vault_down" => format!(
                            "{}qoder 凭证暂不可用(id={acct_id}, status={status}；网络/服务端暂态或他进程正在刷新，稍后自动恢复)",
                            crate::tasks::qoder_common::TRANSIENT_ERR_TAG
                        ),
                        _ => format!("qoder 凭证缺失(id={acct_id}, status={status})"),
                    });
                }
                Ok(creds)
            })
        }),
        // F-80-余 v2：Qoder 竞速对冲阈值 + 会话粘性（开关默认关，粘性绑定
        // 落 sticky_bindings 表 "q:" 命名空间，与 WB 互不串绑）
        qoder_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(
            pool_file.qoder_hedge_threshold_ms,
        ),
        qoder_sticky_enabled: std::sync::atomic::AtomicBool::new(pool_file.qoder_sticky_enabled),
        qoder_sanitize: std::sync::atomic::AtomicBool::new(true),
        qoder_sticky: crate::api_server::wb_sticky::StickyStore::load_ns(&state.data_dir, "q:"),
        // CodeArts 上游（阶段2）：专用池 + identity 回调（借 AppHandle 每次取 State
        // 走 vault 解密 AK/SK，内存签名零明文日志）；开关默认关
        codearts_pool,
        codearts_enabled: std::sync::atomic::AtomicBool::new(pool_file.codearts_enabled),
        codearts_identity: Some({
            let app = app.clone();
            std::sync::Arc::new(move |acct_id: &str| {
                let st = app.state::<AppState>();
                match crate::tasks::codearts_common::ensure_fresh_creds(&st.data_dir, acct_id) {
                    Ok(c) => Ok(c),
                    Err(e) => {
                        // api_server 侧无 AppState 直引，凭证永久失效在此回写池徽标：
                        // 此前仅网关内部记 SessionDead，看板 needs_relogin 徽标与调度
                        // 跳过要等 6h 兜底刷新链路才落库（GUI/CLI 双链路语义不一致）
                        if crate::tasks::codearts_common::is_needs_relogin_err(&e) {
                            crate::tasks::codearts_common::mark_needs_relogin(
                                &st,
                                acct_id,
                                e.trim_start_matches(crate::tasks::codearts_common::NEEDS_RELOGIN_TAG),
                            );
                        }
                        Err(e)
                    }
                }
            })
        }),
        codearts_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(
            pool_file.codearts_hedge_threshold_ms,
        ),
        codearts_sticky_enabled: std::sync::atomic::AtomicBool::new(
            pool_file.codearts_sticky_enabled,
        ),
        codearts_sticky: crate::api_server::wb_sticky::StickyStore::load_ns(&state.data_dir, "c:"),
        codearts_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(
            pool_file.codearts_pool_sticky_ttl_secs,
        ),
        codearts_sanitize: std::sync::atomic::AtomicBool::new(true),
    });

    // per-pool 三参数热应用（F-76②/F-77 拆分版）：账号并发上限 / 池粘性 TTL /
    // 显式会话粘性 TTL 三池各自配置，启动时从 api_pool.json 读入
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
        .codearts_pool
        .set_concurrency_limit(pool_file.codearts_account_concurrency_limit);
    shared
        .buddy_ai_pool
        .set_concurrency_limit(pool_file.buddy_ai_account_concurrency_limit);
    shared
        .buddy_ai_sticky
        .set_explicit_ttl(pool_file.buddy_ai_sticky_ttl_secs as i64);
    shared
        .trae_sticky
        .set_explicit_ttl(pool_file.trae_sticky_ttl_secs as i64);
    shared
        .wb_sticky
        .set_explicit_ttl(pool_file.wb_sticky_ttl_secs as i64);
    shared
        .qoder_sticky
        .set_explicit_ttl(pool_file.qoder_sticky_ttl_secs as i64);

    // 预估逼近保留阈值 → 主动余额刷新钩子（2026-11-22 快照盲窗修复）：
    // 取号路径 select 逼近 reserve 时节流（120s 池级）触发，钩子线程异步调
    // 各池刷新 impl（持 runtime 拨新运行池），真实余额回填后预估自动校准。
    // 五池模板同启动保鲜块（各 impl 内部处理 disabled/空 token；codearts
    // 快照任务不持 runtime，签名仅 &AppState）；
    // 线程化对齐 trae_jwt_refresh 回调惯例——钩子在取号路径同步调用，
    // 不得阻塞请求
    {
        let app_h = app.clone();
        shared.pool.set_credit_refresh_hook(std::sync::Arc::new(
            move || {
                let app = app_h.clone();
                std::thread::spawn(move || {
                    let st = app.state::<AppState>();
                    let rt = app.state::<Mutex<Option<ApiServerRuntime>>>();
                    if let Err(e) = crate::commands::accounts::refresh_remaining_credits_impl(
                        &st,
                        Some(rt.inner()),
                    ) {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("积分预估-主动刷新: Trae池失败(不影响使用) {e}"),
                        );
                    }
                });
            },
        ));
    }
    {
        let app_h = app.clone();
        shared.wb_pool.set_credit_refresh_hook(std::sync::Arc::new(
            move || {
                let app = app_h.clone();
                std::thread::spawn(move || {
                    let st = app.state::<AppState>();
                    let rt = app.state::<Mutex<Option<ApiServerRuntime>>>();
                    if let Err(e) = crate::commands::workbuddy::wb_credits_snapshot_task(
                        &st,
                        Some(rt.inner()),
                    ) {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("积分预估-主动刷新: WB池失败(不影响使用) {e}"),
                        );
                    }
                });
            },
        ));
    }
    {
        let app_h = app.clone();
        shared
            .qoder_pool
            .set_credit_refresh_hook(std::sync::Arc::new(move || {
                let app = app_h.clone();
                std::thread::spawn(move || {
                    let st = app.state::<AppState>();
                    let rt = app.state::<Mutex<Option<ApiServerRuntime>>>();
                    if let Err(e) = crate::tasks::qoder_credits::run_snapshot_task(
                        &st,
                        Some(rt.inner()),
                    ) {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("积分预估-主动刷新: Qoder池失败(不影响使用) {e}"),
                        );
                    }
                });
            }));
    }
    {
        let app_h = app.clone();
        shared
            .buddy_ai_pool
            .set_credit_refresh_hook(std::sync::Arc::new(move || {
                let app = app_h.clone();
                std::thread::spawn(move || {
                    let st = app.state::<AppState>();
                    let rt = app.state::<Mutex<Option<ApiServerRuntime>>>();
                    if let Err(e) = crate::commands::workbuddy::buddy_ai_credits_sync_impl(
                        &st,
                        Some(rt.inner()),
                    ) {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("积分预估-主动刷新: buddy-ai池失败(不影响使用) {e}"),
                        );
                    }
                });
            }));
    }
    {
        // CodeArts 预估逼近保留线 → 主动积分快照（此前缺挂，只能等 6h 兜底续期）；
        // run_snapshot_task 签名仅 &AppState（内部自读池与凭据），无需 runtime
        let app_h = app.clone();
        shared
            .codearts_pool
            .set_credit_refresh_hook(std::sync::Arc::new(move || {
                let app = app_h.clone();
                std::thread::spawn(move || {
                    let st = app.state::<AppState>();
                    let rt = app.state::<Mutex<Option<ApiServerRuntime>>>();
                    if let Err(e) = crate::tasks::codearts_credits::run_snapshot_task(
                        &st,
                        Some(rt.inner()),
                    ) {
                        fs_utils::app_log(
                            &st.data_dir,
                            &format!("积分预估-主动刷新: codearts池失败(不影响使用) {e}"),
                        );
                    }
                });
            }));
    }

    // 审查修复（L10）：启动闸门内二次检查——首次检查（函数开头）后即释放锁，
    // 至此处的池装配/配置装载均为耗时操作，期间并发 do_start（页面命令/托盘菜单/
    // 自启动路径）可能都通过首检导致重复启动尝试；bind 前持锁复查，已被并发
    // 实例抢先则直接报「已在运行」退出
    {
        let guard = safe_lock(runtime);
        if guard.is_some() {
            return Err("API 服务已在运行".into());
        }
    }

    let handle = start_api_server(port, shared.clone()).await?;

    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API 服务已启动: port={} 资源概况: Trae池 accounts={} healthy={} | {}",
            port, pool_count, healthy_count, wb_summary
        ),
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let status = ApiServiceStatus {
        running: true,
        port,
        total_requests: 0,
        active_uid: None,
        last_error: None,
        started_at: Some(now),
    };

    *safe_lock(runtime) = Some(ApiServerRuntime {
        handle,
        shared: shared.clone(),
        started_at: now,
    });

    // 启动积分保鲜（issue #91 缓存问题；审查 C3）：池内存在陈旧/缺时间戳的
    // 积分快照时后台刷新一次——reserve 过滤对陈旧快照 fail-open，刷新拨新后
    // 自动恢复生效。三池口径：
    //   Trae 池：refresh_remaining_credits_impl 逐账号刷新，经 push_credits 回写拨新；
    //   WB 池：wb_credits_snapshot_task 快照后经 write_back_pool_balances 内部
    //     runtime 句柄 update_credits_snapshot 三键拨新（issue #109 同类：
    //     credits/expire/fetched_at，ok=true 账号，失败账号保留旧值）；
    //   Qoder 池（issue #102）：run_snapshot_task 快照后按 ok 行经
    //     update_credits_snapshot 三键拨新（credits/expire_at/fetched_at）——
    //     selectable 零积分与到期过滤均无新鲜度自愈，装配时 Some(0.0)/已过期的
    //     账号在充值或续期后需拨新才恢复可选（此前注释「恒 credits=None 无保鲜
    //     需求」随三键透传已过时）；
    //   buddy-ai 国际池（reserve 失效修复 2026-11-22）：此前遗漏（仅三池检查），
    //     快照陈旧/缺余额时 reserve fail-open 直至 23:45 定时同步（mode=off 则
    //     永不）——buddy_ai_credits_sync_impl 持 runtime 句柄时经
    //     update_credits_snapshot 三键拨新，与调度器 credits 类任务同款调用。
    //     到期判定补 has_zero_or_expired_credits（与 Qoder 池同款）：已到期快照
    //     会被 selectable 无条件排除（无新鲜度豁免），仅查 reserve 新鲜度覆盖不到
    //     ——陈旧判定对「新鲜但已过期」恒 false，旧脏到期值会永久卡死整池
    //   CodeArts 池（运行期保鲜补全）：此前遗漏（仅四池检查），快照陈旧时
    //     reserve fail-open——run_snapshot_task 持 runtime 句柄时按 ok 行经
    //     update_credits_snapshot 三键拨新（与 Qoder 池口径一致）
    // 静默失败不影响启动流程
    {
        let app2 = app.clone();
        let st2 = state.clone();
        std::thread::spawn(move || {
            let rt_state = app2.state::<Mutex<Option<ApiServerRuntime>>>();
            let Some(shared) = safe_lock(&rt_state).as_ref().map(|rt| rt.shared.clone()) else {
                return; // runtime 未就绪（启动中途失败）
            };
            let trae_stale = shared.pool.has_stale_credits();
            let wb_stale = shared.wb_pool.has_stale_credits();
            let qoder_stale = shared.qoder_pool.has_zero_or_expired_credits();
            let buddy_stale = shared.buddy_ai_pool.has_stale_credits()
                || shared.buddy_ai_pool.has_zero_or_expired_credits();
            let codearts_stale = shared.codearts_pool.has_stale_credits();
            if !trae_stale && !wb_stale && !qoder_stale && !buddy_stale && !codearts_stale {
                return;
            }
            fs_utils::app_log(&st2.data_dir, "API服务启动-积分保鲜: 检测到陈旧积分快照, 后台刷新中");
            if trae_stale {
                match crate::commands::accounts::refresh_remaining_credits_impl(
                    &st2,
                    Some(rt_state.inner()),
                ) {
                    Ok(n) => fs_utils::app_log(
                        &st2.data_dir,
                        &format!("API服务启动-积分保鲜: Trae池刷新完成 accounts={}", n),
                    ),
                    Err(e) => fs_utils::app_log(
                        &st2.data_dir,
                        &format!("API服务启动-积分保鲜: Trae池刷新失败(不影响使用) {}", e),
                    ),
                }
            }
            if wb_stale {
                // 拨新在 wb_credits_snapshot_task 内部经 runtime 完成（ok 行三键拨新，
                // 对齐下方 Qoder 池口径）
                match crate::commands::workbuddy::wb_credits_snapshot_task(&st2, Some(rt_state.inner()))
                {
                    Ok(parsed) => {
                        // 计 ok=true 且 balance 可解析（实际拨新）账号，对齐
                        // write_back_pool_balances 的 snapshot 收集口径（Trae(ok_count)/Qoder(ok 行)）
                        let n = parsed
                            .get("accounts")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter(|x| {
                                        x.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
                                            && x.get("balance").and_then(|v| v.as_f64()).is_some()
                                    })
                                    .count()
                            })
                            .unwrap_or(0);
                        fs_utils::app_log(
                            &st2.data_dir,
                            &format!("API服务启动-积分保鲜: WB池拨新完成 accounts={}", n),
                        );
                    }
                    Err(e) => fs_utils::app_log(
                        &st2.data_dir,
                        &format!("API服务启动-积分保鲜: WB池刷新失败(不影响使用) {}", e),
                    ),
                }
            }
            if qoder_stale {
                // 拨新在 run_snapshot_task 内部经 runtime 完成（ok 行三键拨新）；
                // 永久失效账号（needs_relogin）其内部已落日志，这里只汇总
                match crate::tasks::qoder_credits::run_snapshot_task(
                    &st2,
                    Some(rt_state.inner()),
                ) {
                    Ok(v) => {
                        let n = v.get("accounts").and_then(serde_json::Value::as_i64).unwrap_or(0);
                        let ok = v.get("ok").and_then(serde_json::Value::as_bool).unwrap_or(true);
                        fs_utils::app_log(
                            &st2.data_dir,
                            &format!("API服务启动-积分保鲜: Qoder池拨新完成 ok={ok} accounts={n}"),
                        );
                    }
                    Err(e) => fs_utils::app_log(
                        &st2.data_dir,
                        &format!("API服务启动-积分保鲜: Qoder池刷新失败(不影响使用) {}", e),
                    ),
                }
            }
            if buddy_stale {
                // 拨新在 buddy_ai_credits_sync_impl 内部经 runtime 完成（三键拨新，
                // 持久池回写 + 运行池拨新）；disabled/空 token 账号其内部已跳过
                match crate::commands::workbuddy::buddy_ai_credits_sync_impl(
                    &st2,
                    Some(rt_state.inner()),
                ) {
                    Ok(list) => {
                        let n = list.len();
                        fs_utils::app_log(
                            &st2.data_dir,
                            &format!("API服务启动-积分保鲜: buddy-ai池拨新完成 accounts={n}"),
                        );
                    }
                    Err(e) => fs_utils::app_log(
                        &st2.data_dir,
                        &format!("API服务启动-积分保鲜: buddy-ai池刷新失败(不影响使用) {}", e),
                    ),
                }
            }
            if codearts_stale {
                // 拨新在 run_snapshot_task 内部经 runtime 完成（ok 行三键拨新）；
                // 永久失效账号（needs_relogin）其内部已落日志，这里只汇总
                match crate::tasks::codearts_credits::run_snapshot_task(
                    &st2,
                    Some(rt_state.inner()),
                ) {
                    Ok(v) => {
                        let n = v.get("accounts").and_then(serde_json::Value::as_i64).unwrap_or(0);
                        let ok = v.get("ok").and_then(serde_json::Value::as_bool).unwrap_or(true);
                        fs_utils::app_log(
                            &st2.data_dir,
                            &format!("API服务启动-积分保鲜: CodeArts池拨新完成 ok={ok} accounts={n}"),
                        );
                    }
                    Err(e) => fs_utils::app_log(
                        &st2.data_dir,
                        &format!("API服务启动-积分保鲜: CodeArts池刷新失败(不影响使用) {}", e),
                    ),
                }
            }
        });
    }

    // 同步托盘菜单文本 + 系统通知（账号数分池展示：Trae 池空 ≠ 无资源，Buddy 池可能正常服务）
    sync_tray_api_text(app, true);
    let notify_body = if pool_file.wb_enabled {
        format!("端口 {port}，Trae 池 {pool_count} 个账号，Buddy 池 {wb_pool_count} 个账号")
    } else {
        format!("端口 {port}，池内 {pool_count} 个账号")
    };
    crate::notify::notify(app, "API 网关已启动", &notify_body);

    // 启动一致性巡检线程（PR #187 移植）：兜底捕获「直接改库绕过热重载」的场景
    spawn_pool_reconciler(app.clone(), state.data_dir.clone());

    Ok(status)
}

// ==================== 池配置一致性巡检（PR #187 移植） ====================

/// WB 池配置指纹（api_server.rs 侧，PR #187）：与运行池 entries 同构——
/// 仅统计「白名单命中 && token 非空」的账号（sync_from_wb 同门槛），
/// 条目态 = needs_relogin 取反；指纹含有效策略，**不含积分/时间戳**
///（余额波动不应触发整池重载）。运行侧 ApiPool::config_fingerprint 同口径
fn wb_pool_fingerprint(
    wb_accounts: &[crate::api_server::pool::WbSyncAccount],
    enabled_uids: &HashSet<String>,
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

/// 成对指纹一致性测试（审查修复）：DB 侧 wb_pool_fingerprint 与运行侧
/// ApiPool::config_fingerprint 是两份独立实现，任一侧编码口径漂移 → 巡检
/// 判定永久失配 → 每 60s 无限整池重建。经 sync_from_wb 真实建池后对全部
/// 策略输入逐一断言两侧指纹相等，锁定两侧口径同步
#[cfg(test)]
mod wb_fingerprint_pair_tests {
    use super::wb_pool_fingerprint;
    use crate::api_server::pool::{ApiPool, PoolStrategy, WbSyncAccount};

    fn wb_account(uid: &str, token: &str, needs_relogin: bool) -> WbSyncAccount {
        WbSyncAccount {
            uid: uid.into(),
            name: format!("acct-{uid}"),
            token: token.into(),
            domain: String::new(),
            enterprise_id: String::new(),
            global_region: false,
            proxy_url: None,
            credits: None,
            credits_expire_at: None,
            credits_fetched_at: None,
            needs_relogin,
            group_id: String::new(),
        }
    }

    #[test]
    fn db_and_runtime_fingerprints_match_for_all_strategies() {
        // 四类账号覆盖两侧共同过滤门槛（白名单 ∩ token 非空）与条目态编码
        //（needs_relogin ↔ disabled 取反）：正常入池 / token 空（两侧均剔除）/
        // 未入白名单（两侧均剔除）/ 需重登（条目保留且 en=0）
        let accounts = vec![
            wb_account("u1", "tok-1", false),
            wb_account("u2", "", false), // token 空：两侧均不入指纹
            wb_account("u3", "tok-3", true), // 需重登：入池且 disabled=true → en=0
            wb_account("u4", "tok-4", false), // 不在白名单：两侧均不入指纹
        ];
        let enabled = vec!["u1".to_string(), "u2".to_string(), "u3".to_string()];
        let enabled_set: std::collections::HashSet<String> = enabled.iter().cloned().collect();

        // 7 种策略输入（parse 全分支 + 空串默认）逐一成对断言
        for input in [
            "",
            "expire_first",
            "credit_first",
            "random",
            "weighted",
            "p2c",
            "fair_rotation",
        ] {
            let strategy = PoolStrategy::parse(input);
            let pool = ApiPool::new();
            pool.sync_from_wb(&accounts, &enabled);
            pool.set_strategy(strategy);
            assert_eq!(
                wb_pool_fingerprint(&accounts, &enabled_set, strategy.as_str()),
                pool.config_fingerprint(),
                "指纹失配：策略输入 {input:?}（生效策略 {}）",
                strategy.as_str()
            );
        }

        // 巡检真实口径走 resolve_wb（wb_strategy 空 = WB 专属默认公平轮转），
        // 补一条成对断言防默认值路径单独漂移
        let strategy = PoolStrategy::resolve_wb("", "");
        let pool = ApiPool::new();
        pool.sync_from_wb(&accounts, &enabled);
        pool.set_strategy(strategy);
        assert_eq!(
            wb_pool_fingerprint(&accounts, &enabled_set, strategy.as_str()),
            pool.config_fingerprint()
        );
    }
}

/// WB 池一致性巡检线程（PR #187）：每 60s 对比「DB 侧装配指纹 ↔ 运行池指纹」，
/// 不一致则整池热重载（apply_pool_snapshot 全量重建，与 reload_pools_if_running
/// 同路径）。
///
/// 兜底场景：扫码入池 / 导入 / token 失效标记等未触发 reload_pools_if_running
/// 的写库路径——网关内存快照滞后于 DB（新账号零请求、失效账号仍被派单）。
///
/// 服务停止检测：runtime state 由 AppHandle.try_state 每 tick 重新获取
///（线程持 AppHandle 即可随取，规避 &Mutex 的 'static 生命周期问题）；
/// state 不存在（服务停止/退出）→ 线程自退并释放闸门，下次 do_start 重新拉起。
/// 并发 do_start 场景靠原子闸门只保留一份巡检线程
fn spawn_pool_reconciler(app: tauri::AppHandle, data_dir: std::path::PathBuf) {
    const RECONCILE_INTERVAL_SECS: u64 = 60;
    // 热重载未收敛退避 tick 数（审查修复）：重载后指纹仍未复现一致时跳过
    // 若干轮再重试，防口径漂移场景下每 60s 无限全量重建
    const RELOAD_BACKOFF_TICKS: u32 = 2;
    // 未收敛熔断阈值（卡死修复）：退避只是降频，不终止循环——口径漂移稳定存在时
    // 「重载→未收敛→退避 2 tick→再重载」会永久空转（实测 20:06–23:48 连续 3h42m、
    // 75 次全量重建，夜间重任务窗口叠加后把进程拖死）。连续未收敛达本阈值即
    // 停止重载（只留首次与熔断时的日志），直至迭代一次收敛成功才复位计数。
    const RELOAD_MAX_UNCONVERGED: u32 = 3;
    // 退避计数器：Cell 随 move 闭包进入巡检线程，tick 间持久
    let reload_backoff = std::cell::Cell::new(0u32);
    // 连续未收敛计数（熔断用，同 Cell 跨 tick 持久）：达 RELOAD_MAX_UNCONVERGED
    // 后停止重载，避免口径漂移下无限全量重建
    let unconverged = std::cell::Cell::new(0u32);
    // 熔断日志只记一次的标志（复位收敛时清零，使下一轮熔断仍能留痕）
    let unconverged_logged = std::cell::Cell::new(false);
    // runtime 连续为 None 的 tick 计数（审查 F-1）：达到阈值视为服务停止自退
    let absent_ticks = std::cell::Cell::new(0u32);
    const RECONCILER_EXIT_TICKS: u32 = 2;
    // 原子闸门：并发 do_start 场景只保留一份巡检线程
    static RECONCILER_RUNNING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if RECONCILER_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let spawn_result = std::thread::Builder::new()
        .name("wb-pool-reconciler".to_string())
        .spawn(move || {
            // panic 自愈（审查修复）：巡检循环内任何 panic（如 DB 读盘异常）会
            // 杀死线程——仅靠 catch_unwind 释放闸门不够：常驻进程（docker）里
            // do_start 只跑一次，闸门虽已释放但循环已死且无人重拉，巡检从此
            // 永久失效（「绕过热重载直接改库」场景失去兜底）。改为 while 自愈
            // 结构：捕获 panic → 记日志 → 重新进入循环（循环首行 sleep 60s，
            // 即 panic 后间隔 60s 自动重启巡检）。reload_backoff/absent_ticks
            // 声明在 catch_unwind 闭包外（Cell），跨 panic 重启保留——退避语义
            // 不因重启清零。unwind 时持有中的锁 guard 随栈释放，safe_lock 防毒
            // 化恢复，不会留下死锁
            while let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(RECONCILE_INTERVAL_SECS));
            let Some(runtime_state) = app.try_state::<Mutex<Option<ApiServerRuntime>>>() else {
                // App 级退出（state 整体卸载，正常运行不会发生）：退出自愈循环，
                // 闸门统一在线程闭包尾（while 之外）释放
                return;
            };
            // 服务停止检测（审查 F-1 修复）：try_state 恒返回 Some（state 全程
            // manage、从不 unmanage），上述分支不可达；真正的停止信号是 runtime
            // 内容为 None（do_stop take() 清空）。先查 runtime 再做 DB 指纹计算，
            // 避免停止后每 60s 仍全量读 DB；连续 N tick 为 None 才自退——
            // do_start 装配窗口的短暂 None 不误退（60s 间隔下 N=2 ≈ 2 分钟）
            if safe_lock(&runtime_state).is_none() {
                absent_ticks.set(absent_ticks.get() + 1);
                if absent_ticks.get() >= RECONCILER_EXIT_TICKS {
                    // 服务停止：退出自愈循环，闸门统一在线程闭包尾（while 之外）释放
                    return;
                }
                continue;
            }
            absent_ticks.set(0);
            let state = app.state::<AppState>();
            // ── DB 侧指纹：复刻 apply_pool_snapshot 的 WB 池装配口径 ──
            //（分组筛选 ∩ 标签筛选 → effective_wb_uids 白名单）
            let fingerprint_pair: Option<(String, String)> = (|| {
                let pool_file = load_pool_file(&state.data_dir);
                if !pool_file.wb_enabled {
                    // WB 池未启用：跳过巡检（池仍可能保留旧账号，但路由层不派单）
                    return None;
                }
                let wb_accounts_all = crate::commands::workbuddy::wb_upstream_accounts(&state);
                let wb_group_filter: Option<std::collections::HashSet<&str>> =
                    if pool_file.wb_group_ids.is_empty() {
                        None
                    } else {
                        Some(pool_file.wb_group_ids.iter().map(|s| s.as_str()).collect())
                    };
                let tag_map =
                    crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));
                let wb_tag_filter =
                    crate::api_server::org_index::tag_uid_set(&pool_file.wb_tag_ids, &tag_map);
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
                let wb_uids: HashSet<String> =
                    effective_wb_uids(&pool_file, &wb_accounts).into_iter().collect();
                let expected = wb_pool_fingerprint(
                    &wb_accounts,
                    &wb_uids,
                    &PoolStrategy::resolve_wb(
                        &pool_file.strategy,
                        &pool_file.wb_strategy,
                    )
                    .as_str(),
                );
                let guard = safe_lock(&runtime_state);
                let Some(rt) = guard.as_ref() else {
                    return None; // 与停止竞态：本轮跳过
                };
                Some((expected, rt.shared.wb_pool.config_fingerprint()))
            })();
            let Some((expected, actual)) = fingerprint_pair else {
                continue; // wb_enabled=false / 与停止竞态：本轮跳过
            };
            if expected == actual {
                // 一致：无事可做（绝大多数 tick 命中此分支）。
                // 顺带复位熔断/退避计数：口径重新对齐后恢复重载能力（如用户改池
                // 配置、重登账号），否则一次熔断会让巡检永久失效
                if unconverged.get() > 0 {
                    unconverged.set(0);
                    unconverged_logged.set(false);
                    reload_backoff.set(0);
                    fs_utils::app_log(
                        &data_dir,
                        "池一致性巡检: 指纹已重新收敛，恢复热重载能力",
                    );
                }
                continue;
            }
            // 熔断（卡死修复）：连续未收敛达阈值即停止重载。口径漂移稳定存在时
            // 重载永远无法让两侧指纹相等，退避只能降频不改结局——继续重载只会
            // 持续空转全量重建、放大夜间任务窗口的锁争用。此处只降级为告警
            // （首次达阈值记一条），不再重建。
            // 恢复途径（如实披露，审查修复）：熔断期热重载停摆、运行侧指纹不再
            // 变化（rt_fp 仅 reload 可变），本巡检自身不会自然收敛——复位依赖
            // 事件驱动重载（凭据/成员变更联动 reload_pools_if_running、pool_set
            // 热应用后重算）或应用重启；重启后计数归零、恢复重载能力
            if unconverged.get() >= RELOAD_MAX_UNCONVERGED {
                if !unconverged_logged.get() {
                    unconverged_logged.set(true);
                    fs_utils::app_log(
                        &data_dir,
                        &format!(
                            "池一致性巡检: 连续 {} 次热重载后指纹仍未收敛，判定口径漂移，已停止热重载（仅告警）。DB={expected} 运行={actual}",
                            RELOAD_MAX_UNCONVERGED
                        ),
                    );
                }
                continue;
            }
            // 退避中：跳过本轮重载（防口径漂移导致无限重载），计数递减
            if reload_backoff.get() > 0 {
                reload_backoff.set(reload_backoff.get() - 1);
                continue;
            }
            fs_utils::app_log(
                &data_dir,
                &format!("池一致性巡检: WB 池指纹不一致（DB={expected} 运行={actual}）→ 触发热重载"),
            );
            // ── 热重载：全量重建四池账号（与规范路径 reload_pools_if_running
            // 同构：apply_pool_snapshot 在 runtime 锁外执行）──
            // 副作用记录（审查修复）：全量重建会清零账号运行态计数（冷却
            // err_count/until、熔断 cb_trips、粘性记账等）——与人工在配置页
            // 修改池配置触发的 reload_pools_if_running 重载同口径（同为全量
            // 重建），并非巡检独有副作用。指纹仅覆盖「账号集 + 入池态 + 策略」，
            // 不含冷却/熔断态，运行态波动不会造成两侧指纹失配 → 不会误触发
            // 本重载
            // 审查修复：去除 POOL_CFG_LOCK 守卫——apply_pool_snapshot 内部取池条目
            // 锁，持 cfg 叶子锁再取池锁违反「持 POOL_CFG_LOCK 期间严禁再取任何其他
            // 锁」纪律（见 POOL_CFG_LOCK 定义注释）；本线程非写点，读取走
            // load_pool_file（kv 读）无需整文档读互斥
            // 锁序纪律：runtime 锁内只克隆共享句柄，apply_pool_snapshot 的读库放锁外。
            // apply_pool_snapshot 连读八处（vault/pool/groups/cooldowns/credits/
            // device_map/tags/token_store），而 store 是单连接 Mutex；持 runtime 锁
            // 读库会与「持库锁等 runtime 锁」的命令路径交叉成 ABBA 死锁（夜间任务
            // 与巡检并发时表现为进程整体冻结、日志与 API 同时静默）
            let shared = safe_lock(&runtime_state).as_ref().map(|rt| rt.shared.clone());
            let reload_result = match shared {
                Some(shared) => apply_pool_snapshot(
                    &state,
                    &shared.pool,
                    &shared.wb_pool,
                    &shared.qoder_pool,
                    &shared.buddy_ai_pool,
                    &shared.codearts_pool,
                ),
                None => Err("网关已停止".to_string()),
            };
            match reload_result {
                Ok((_, wb_n, wb_total, _, _)) => {
                    fs_utils::app_log(
                        &data_dir,
                        &format!("池一致性巡检: WB 池热重载完成（入池 {wb_n} / 上游 {wb_total} 个账号）"),
                    );
                    // 策略热重设（审查修复）：apply_pool_snapshot 只重建账号条目不含
                    // 策略；指纹含策略（resolve_wb 口径），绕过 pool_set 直写 kv 改
                    // 策略时热重载不重设则指纹永不收敛 → 每 3 tick 空转整池重载。
                    // 口径对齐 pool_set 热应用段（Qoder/buddy-ai 空 = 跟随 Trae 池；
                    // WB 空 = fair_rotation 专属默认，resolve_wb 各自解析）。
                    // 严格版读取（2026-12 审查 M-1）：此处是运行态写入面（set_strategy），
                    // 宽松版读失败折 Default 会把五池策略静默重置成默认值——fail-closed
                    // 放弃本 tick 热应用，进退避下轮重试
                    let pool_file = load_pool_file_checked(&state.data_dir);
                    if let Err(e) = &pool_file {
                        fs_utils::app_log(
                            &state.data_dir,
                            &format!(
                                "池一致性巡检: 策略热应用前读取失败（{e}），本 tick 跳过策略热重设"
                            ),
                        );
                    }
                    // 收敛复验（审查修复）：重载后重算运行池指纹比对 DB 侧口径，
                    // 未收敛视为疑似口径漂移 → 进入退避，下轮重试。
                    // 读取失败时收敛判定恒 false：进入既有退避链路
                    let converged = match &pool_file {
                        Err(_) => false,
                        Ok(pool_file) => {
                        let guard = safe_lock(&runtime_state);
                        match guard.as_ref() {
                            Some(rt) => {
                                rt.shared.pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::parse(&pool_file.strategy),
                                );
                                rt.shared.wb_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_wb(
                                        &pool_file.strategy,
                                        &pool_file.wb_strategy,
                                    ),
                                );
                                rt.shared.qoder_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_qoder(
                                        &pool_file.strategy,
                                        &pool_file.qoder_strategy,
                                    ),
                                );
                                rt.shared.buddy_ai_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_buddy_ai(
                                        &pool_file.strategy,
                                        &pool_file.buddy_ai_strategy,
                                    ),
                                );
                                rt.shared.codearts_pool.set_strategy(
                                    crate::api_server::pool::PoolStrategy::resolve_codearts(
                                        &pool_file.strategy,
                                        &pool_file.codearts_strategy,
                                    ),
                                );
                                rt.shared.wb_pool.config_fingerprint() == expected
                            }
                            None => false, // 与停止竞态：下轮巡检自然退出
                        }
                    }
                };
                if converged {
                        reload_backoff.set(0);
                        unconverged.set(0);
                    } else {
                        reload_backoff.set(RELOAD_BACKOFF_TICKS);
                        unconverged.set(unconverged.get() + 1);
                        fs_utils::app_log(
                            &data_dir,
                            &format!(
                                "池一致性巡检: 热重载后指纹仍未收敛（疑似口径漂移，{}/{}），进入退避、下轮重试",
                                unconverged.get(),
                                RELOAD_MAX_UNCONVERGED
                            ),
                        );
                    }
                }
                Err(e) => {
                    // Err 来源 = ①api_pool 读库失败（apply_pool_snapshot fail-closed
                    // 上抛，审查修复：装配跳过、现有池态保留，不消耗 unconverged
                    // 熔断额度）②指纹计算后、取 shared 前网关被 stop 的竞态窗口。
                    // 进入退避防御；退出检测（absent_ticks）在循环开头先于退避判定，
                    // 不会延迟网关停止后的线程退出
                    reload_backoff.set(RELOAD_BACKOFF_TICKS);
                    fs_utils::app_log(
                        &data_dir,
                        &format!("池一致性巡检: 热重载失败(网关停止竞态，进入退避) {e}"),
                    );
                }
            }
            })) {
                // panic 恢复点：提取 payload 记日志（&str/String 两种常见形态，
                // 其余 panic 值记占位符），随后 while 重新进入巡检循环——循环首行
                // sleep RECONCILE_INTERVAL_SECS，即 panic 后间隔 60s 自动重启
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "<non-string panic payload>".to_string());
                fs_utils::app_log(
                    &data_dir,
                    &format!(
                        "池一致性巡检: 巡检线程 panic（{msg}），{RECONCILE_INTERVAL_SECS}s 后自动重启巡检循环"
                    ),
                );
            }
            // 闸门统一在此释放：仅正常自退路径（内层 return）能到达——panic 路径
            // 在 while 分支记日志后重启循环，不会落到此处
            RECONCILER_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    if spawn_result.is_err() {
        // 线程拉起失败：释放闸门，保证下次 do_start 能重试
        RECONCILER_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tauri::command]
pub async fn api_server_start(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<ApiServiceStatus, String> {
    do_start(&app, &state, &runtime).await
}

/// 停止 API 服务核心逻辑（页面命令 / 托盘菜单共用）
pub async fn do_stop(
    app: &tauri::AppHandle,
    state: &AppState,
    runtime: &Mutex<Option<ApiServerRuntime>>,
) -> Result<(), String> {
    let mut guard = safe_lock(runtime);
    if let Some(mut rt) = guard.take() {
        rt.handle.stop();
        // 批次 C/E：停止前排空用量脏队列、api_keys 计数与日志队列（flusher 已停）
        rt.shared.flush_pending_writes();
        fs_utils::app_log(&state.data_dir, "API 服务已停止");
        drop(guard);
        sync_tray_api_text(app, false);
        crate::notify::notify(app, "API 网关已停止", "本地网关已关闭");
    }
    Ok(())
}

#[tauri::command]
pub async fn api_server_stop(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<(), String> {
    do_stop(&app, &state, &runtime).await
}

/// 同步托盘「API 服务」菜单文本（服务未运行显示"启动"，运行中显示"停止"）
fn sync_tray_api_text(app: &tauri::AppHandle, running: bool) {
    if let Some(tray) = app.try_state::<crate::TrayMenu>() {
        let _ = tray
            .api_item
            .set_text(if running { "停止 API 服务" } else { "启动 API 服务" });
    }
}

/// 服务状态查询（前端 ApiService / GatewayHeader 均 3s 轮询，是最高频的同步命令）。
/// async：本命令需读库（gateway_settings::load → kv_get），改异步后由 Tauri 线程池
/// 承接，锁等待不再阻塞主线程（原同步实现下一旦 DB 连接被重任务长占，UI 直接冻结）。
/// 锁序纪律：读库全部在 runtime 锁之前完成，锁内只做纯内存读取。
#[tauri::command(async)]
pub fn api_server_status(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> ApiServiceStatus {
    // 端口显示与 do_start 同源（gateway_settings，§8.2），避免双源显示漂移。
    // 必须在取 runtime 锁之前读库：apply_pool_snapshot 等路径是「持库锁 → 取 runtime
    // 锁」，此处若反过来持 runtime 锁读库即构成 ABBA 死锁（午夜重任务窗口实测冻结）
    let port = crate::api_server::gateway_settings::load(&state.data_dir).port;
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => {
            let total = rt
                .shared
                .total_requests
                .load(std::sync::atomic::Ordering::Relaxed);
            let active = safe_lock(&rt.shared.active_uid).clone();
            let last_err = safe_lock(&rt.shared.last_error).clone();
            ApiServiceStatus {
                running: true,
                port,
                total_requests: total,
                active_uid: active,
                last_error: last_err,
                started_at: Some(rt.started_at),
            }
        }
        None => ApiServiceStatus {
            running: false,
            port,
            total_requests: 0,
            active_uid: None,
            last_error: None,
            started_at: None,
        },
    }
}

// ==================== 池管理命令 ====================

/// 解析 api_pool 原始文本 + 应用 Buddy 旧共享值一次性回填（生产共用核，第4轮
/// 审查 H1 修复）：严格化改造曾把回填逻辑随 #[cfg(test)] 收口一起从生产读取面
/// 移除——存量旧键（`account_concurrency_limit` / `pool_sticky_ttl_secs`）行解析
/// 成功但 wb 新字段缺失（serde 静默忽略未知旧键），读取恒落 serde default，下次
/// pool_set 整键写回即把默认值固化落盘、原配置不可恢复。回填口径（per-pool 拆分
/// 既定语义）：仅 Buddy 池沿用旧共享值——wb 新字段缺失且旧字段存在时回填（下次
/// pool_set 保存即落盘固化，读取侧幂等），Trae/Qoder 池直接落 serde default
///（并发 1 / 池粘性 300s / 会话粘性 1800s）。
/// 入参为 kv 原始文本；非法 JSON / 结构损坏 Err 上抛（fail-closed，拒绝覆写）
fn parse_pool_file_with_legacy_backfill(raw: &str) -> Result<ApiPoolFile, String> {
    let parsed: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| format!("api_pool 存量行损坏（非法 JSON），拒绝以默认值整键覆写: {e}"))?;
    let mut pf: ApiPoolFile = serde_json::from_value(parsed.clone())
        .map_err(|e| format!("api_pool 存量行结构损坏（字段类型不匹配），拒绝以默认值整键覆写: {e}"))?;
    if parsed.get("wb_account_concurrency_limit").is_none() {
        if let Some(old) = parsed
            .get("account_concurrency_limit")
            .and_then(serde_json::Value::as_u64)
        {
            pf.wb_account_concurrency_limit = old.min(u32::MAX as u64) as u32;
        }
    }
    if parsed.get("wb_pool_sticky_ttl_secs").is_none() {
        if let Some(old) = parsed
            .get("pool_sticky_ttl_secs")
            .and_then(serde_json::Value::as_u64)
        {
            pf.wb_pool_sticky_ttl_secs = old;
        }
    }
    Ok(pf)
}

/// 宽松版（仅测试面）：无记录 / 损坏行回退 Default（与旧 kv_get 回退语义一致），
/// 供既有单测锚定迁移口径；生产读取面一律走严格版 [`load_pool_file_checked`]
#[cfg(test)]
fn load_pool_file_with_legacy_migration(raw: Option<String>) -> ApiPoolFile {
    match raw {
        Some(text) => parse_pool_file_with_legacy_backfill(&text).unwrap_or_default(),
        None => ApiPoolFile::default(),
    }
}

/// 严格版读取（R1 fail-closed，审查修复）：区分「无键（Ok(None)）」与「读库失败
///（Err，lock_conn 超时兜底后现实可达）」。**全部读改写基线必须走本入口**——
/// 读失败折成 Default 再整键写回，会把 api_pool 全量配置（四池开关/策略/白名单/
/// TTL/并发/伪流式开关）覆盖丢失；与 migrate.rs redirect_api_pool_group_ids 同纪律。
/// 存量行损坏（非法 JSON/结构损坏）同样 Err 上抛（docker 批审查修复）：原经
/// 宽松版折 Default——写回点以 Default 基线整键覆写，api_pool 全量配置丢失且
/// 原始损坏文本被抹；严格上抛后写回点拒绝落盘，原始损坏文本保留可人工取证。
/// 合法行（含仅旧共享键的存量行）经 Buddy 旧值回填后返回（第4轮审查 H1 修复，
/// 回归测试 checked_reader_preserves_legacy_shared_values）
pub(crate) fn load_pool_file_checked(data_dir: &std::path::Path) -> Result<ApiPoolFile, String> {
    match crate::store::db(data_dir).kv_get_raw_checked("api_pool")? {
        None => Ok(ApiPoolFile::default()),
        Some(raw) => parse_pool_file_with_legacy_backfill(&raw),
    }
}

/// 便捷封装：读 api_pool 原始文本 + Buddy 旧共享值迁移（pub(crate)：纯展示/只读
/// 面统一走此入口——读失败落日志回退 Default，与既有 SQLite 错误口径一致，仅
/// 丢失展示不影响落库）。读改写基线（pool_set / persist_pseudo_pool_fields /
/// tags / shared_groups）必须走 [`load_pool_file_checked`] fail-closed
pub(crate) fn load_pool_file(data_dir: &std::path::Path) -> ApiPoolFile {
    match load_pool_file_checked(data_dir) {
        Ok(pf) => pf,
        Err(e) => {
            crate::fs_utils::app_log(
                data_dir,
                &format!("[api_pool] 读取失败，本次展示回退默认值（写回路径已 fail-closed，不落盘）: {e}"),
            );
            ApiPoolFile::default()
        }
    }
}

#[tauri::command]
pub fn pool_list(state: State<'_, AppState>) -> ApiPoolFile {
    load_pool_file(&state.data_dir)
}

/// 各池「账号保留剩余积分」生效值（issue #91 per-pool 化，纯函数便于单测）：
/// 本池显式值（Some）优先；None = 未单独设置，跟随全局 dispatch_policy.reserve_credits
/// （存量迁移口径：默认取原全局配置）；负值防御归零（0 = 关闭本池过滤）
pub(crate) fn effective_reserve(pool: Option<f64>, global: f64) -> f64 {
    pool.unwrap_or(global).max(0.0)
}

/// 清除某池「账号保留剩余积分」显式值，恢复跟随全局 dispatch_policy.reserve_credits
/// （issue #91 per-pool 化，2026-12 审查补遗）：pool_set 的 None = 保留原值语义与
/// 「未设置」编码撞车，显式值一经设置无法经 pool_set 清除（前端 null 双语义）——
/// 本命令补上显式清除入口。R1 fail-closed：读基线走严格版，读失败放弃写；
/// POOL_CFG_LOCK 互斥对齐 pool_set 写点。未知池名 Err 拒绝（防调用方拼写漂移）。
/// 返回清除后的生效值（follow_global），供前端 toast 回显。
#[tauri::command]
pub fn pool_reserve_reset(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    pool: String,
) -> Result<f64, String> {
    // 池名合法性校验（写侧字段选择用 if/else 直接改，避免 match 分支闭包生命周期）
    match pool.as_str() {
        "trae" | "buddy" | "qoder" | "buddy-ai" | "codearts" => {}
        other => return Err(format!("未知资源池: {other}")),
    };
    let _cfg = POOL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool_file = load_pool_file_checked(&state.data_dir)?;
    let field = match pool.as_str() {
        "trae" => &mut pool_file.trae_reserve_credits,
        "buddy" => &mut pool_file.wb_reserve_credits,
        "qoder" => &mut pool_file.qoder_reserve_credits,
        "buddy-ai" => &mut pool_file.buddy_ai_reserve_credits,
        _ => &mut pool_file.codearts_reserve_credits,
    };
    let existed = field.is_some();
    *field = None;
    if existed {
        crate::store::db(&state.data_dir).kv_set("api_pool", &pool_file)?;
    }
    drop(_cfg);
    // 热应用（配置锁外，对齐 pool_set）：运行中网关恢复该池跟随全局值；
    // 服务未运行时 no-op（下次启动按池文件 None 跟随全局，do_start 已同口径）
    if let Some(rt) = safe_lock(&runtime).as_ref() {
        let reserve_global =
            crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits;
        match pool.as_str() {
            "trae" => rt.shared.pool.set_reserve_credits(reserve_global),
            "buddy" => rt.shared.wb_pool.set_reserve_credits(reserve_global),
            "qoder" => rt.shared.qoder_pool.set_reserve_credits(reserve_global),
            "buddy-ai" => rt.shared.buddy_ai_pool.set_reserve_credits(reserve_global),
            "codearts" => rt.shared.codearts_pool.set_reserve_credits(reserve_global),
            _ => unreachable!("field 映射已校验池名"),
        }
    }
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "[api_pool] {pool} 池保留积分显式值已清除，恢复跟随全局 dispatch_policy（显式值原先在位: {existed}）"
        ),
    );
    Ok(crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits)
}

/// Buddy 池生效入池白名单（纯函数，便于单测）：显式 wb_enabled_uids 优先；
/// 空时兼容旧数据——旧版 WB 账号混存于共享 enabled_uids（wb- 前缀条目），有则沿用；
/// 两者皆空 = 全部含凭证账号自动入池（对齐 Buddy 页「含凭证账号参与 WB 上游调度」
/// 的设计语义。修复：WB 池此前误用 Trae 共享白名单过滤，而 UI 只能勾选 Trae 账号，
/// WB 池恒空 → Buddy 源模型永远 503 no_healthy_account、双源模型失去跨池兜底）
fn effective_wb_uids(
    pf: &ApiPoolFile,
    wb_accounts: &[crate::api_server::pool::WbSyncAccount],
) -> Vec<String> {
    if !pf.wb_enabled_uids.is_empty() {
        return pf.wb_enabled_uids.clone();
    }
    let legacy: Vec<String> = pf
        .enabled_uids
        .iter()
        .filter(|u| u.starts_with("wb-"))
        .cloned()
        .collect();
    if !legacy.is_empty() {
        return legacy;
    }
    wb_accounts.iter().map(|a| a.uid.clone()).collect()
}

/// Qoder 池生效入池白名单（纯函数，便于单测）：显式 qoder_enabled_uids 优先；
/// 空 = 全部含凭证账号自动入池（fail-open，对齐 Qoder 资源调度页「清空 = 全部入池」
/// 的设计语义，与 effective_wb_uids 同构）
fn effective_qoder_uids(pf: &ApiPoolFile, qoder_ids: &[String]) -> Vec<String> {
    if !pf.qoder_enabled_uids.is_empty() {
        return pf.qoder_enabled_uids.clone();
    }
    qoder_ids.to_vec()
}

/// 池到期表装配（issue #28）：通用积分（product_id != 209）最早到期优先，
/// 与 pool_credits 的通用口径对齐。回退规则：
/// - 通用剩余表未覆盖的老缓存账号（升级前未刷新过）→ 回退混合口径 expire_times
/// - 已刷新但通用包均长期有效/耗尽的账号（general 有键而 general_expire_times 无键）
///   → 不回退，无到期约束（混合口径里的 Work 包到期不得泄漏进调度）
fn merge_pool_expire_times(rc: &RemainingCreditsFile) -> std::collections::HashMap<String, i64> {
    let mut out: std::collections::HashMap<String, i64> = rc
        .expire_times
        .iter()
        .filter(|(uid, _)| !rc.general.contains_key(*uid))
        .map(|(uid, e)| (uid.clone(), *e))
        .collect();
    for (uid, exp) in &rc.general_expire_times {
        out.insert(uid.clone(), *exp);
    }
    out
}

/// 池装配公共逻辑（do_start 构建 / 凭据变更热重载共用）：
/// 读取 vault 账号 + 池配置 + 分组 + 冷却 + 积分 + 设备映射，全量重建三池内条目。
/// 返回 (trae 池条目数, wb 白名单长度, wb 账号总数, qoder 池条目数, codearts 池条目数) 供调用方记日志。
/// 读失败返 Err（审查修复 fail-closed）：api_pool 读失败折 Default 重建会
/// 空白名单 fail-open 全量入池 + sync_from_* 全量重建清零账号冷却/熔断计数 +
/// 运行态配置被默认值整份覆盖——调用方据此跳过本次装配、保留现有池态
///（下次重载自愈）；启动期调用方以空池降级（唯一存留降级口径，巡检可自愈）。
fn apply_pool_snapshot(
    state: &AppState,
    pool: &ApiPool,
    wb_pool: &ApiPool,
    qoder_pool: &ApiPool,
    buddy_ai_pool: &ApiPool,
    codearts_pool: &ApiPool,
) -> Result<(usize, usize, usize, usize, usize), String> {
    let accounts = crate::vault::load_accounts(state);
    let pool_file = load_pool_file_checked(&state.data_dir)?;
    let groups_file: crate::models::GroupsFile =
        crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
    let cooldowns_file: AccountCooldownsFile =
        crate::store::docs::account_cooldowns_load(&crate::store::db(&state.data_dir));
    let credits_file: RemainingCreditsFile =
        crate::store::docs::remaining_credits_load(&crate::store::db(&state.data_dir));
    let device_map: DeviceMap = crate::store::docs::device_map_load(&crate::store::db(&state.data_dir));
    // 池积分语义 = 通用积分（product_id 208，llm_utils_chat 实际扣减的类别）：
    // 优先取 general 表，账号未重新刷新过缓存时回退旧的总积分表（与 do_start 原装配一致）
    let pool_credits: std::collections::HashMap<String, f64> = credits_file
        .credits
        .iter()
        .map(|(uid, c)| (uid.clone(), credits_file.general.get(uid).copied().unwrap_or(*c)))
        .collect();
    // 共享标签筛选（P2 需求④）：tag_uid_set 非空时仅纳入带任一所选标签的账号，
    // 与分组筛选取交集（D5 池语义：组 ∩ 标签，均空 = 不限）
    let tag_map = crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));
    let trae_tag_filter = crate::api_server::org_index::tag_uid_set(&pool_file.trae_tag_ids, &tag_map);
    // 积分快照文件级采集时间（issue #91 缓存保鲜）：宽容解析 → unix 秒（B1）。
    // 一次刷新全量写入 credits 与 updated_at，文件级时间戳对全体条目生效；
    // 池据此判断 reserve 过滤新鲜度（陈旧快照 fail-open，见 pool.rs）。
    // 此前裸用 parse_from_rfc3339，对历史无偏移裸串恒失败 → 恒 None → fail-open
    let credits_fetched_at = credits_file
        .updated_at
        .as_deref()
        .and_then(crate::fs_utils::parse_ts_loose);
    let trae_accounts: Vec<_> = match &trae_tag_filter {
        Some(set) => accounts
            .accounts
            .iter()
            .filter(|a| a.user_id.as_deref().map(|u| set.contains(u)).unwrap_or(false))
            .cloned()
            .collect(),
        None => accounts.accounts.clone(),
    };
    pool.sync_from_accounts(
        &trae_accounts,
        &pool_file.enabled_uids,
        &pool_file.group_ids,
        &groups_file.membership,
        &cooldowns_file.cooldowns,
        &pool_credits,
        credits_fetched_at,
        &merge_pool_expire_times(&credits_file),
        &device_map,
    );
    let wb_accounts_all = crate::commands::workbuddy::wb_upstream_accounts(state);
    // Buddy 池分组筛选（对齐 Trae 池 T10 语义）：wb_group_ids 非空时仅纳入所选
    // 分组的 WB 账号，未分组账号不参与；空 = 不限分组。筛选在装配层先行完成，
    // sync_from_wb 白名单交集语义不变。标签筛选与分组合取（D5 交集）。
    let wb_group_filter: Option<std::collections::HashSet<&str>> = if pool_file.wb_group_ids.is_empty() {
        None
    } else {
        Some(pool_file.wb_group_ids.iter().map(|s| s.as_str()).collect())
    };
    let wb_tag_filter = crate::api_server::org_index::tag_uid_set(&pool_file.wb_tag_ids, &tag_map);
    let wb_accounts: Vec<_> = match (&wb_group_filter, &wb_tag_filter) {
        (Some(f), Some(t)) => wb_accounts_all
            .into_iter()
            .filter(|a| f.contains(a.group_id.as_str()) && t.contains(&a.uid))
            .collect(),
        (Some(f), None) => wb_accounts_all
            .into_iter()
            .filter(|a| f.contains(a.group_id.as_str()))
            .collect(),
        (None, Some(t)) => wb_accounts_all.into_iter().filter(|a| t.contains(&a.uid)).collect(),
        (None, None) => wb_accounts_all,
    };
    let wb_uids = effective_wb_uids(&pool_file, &wb_accounts);
    wb_pool.sync_from_wb(&wb_accounts, &wb_uids);
    // Qoder 池装配（p3-3 + 资源调度页账号池配置）：账号池行 + token store 快照 →
    // QoderSyncAccount。分组筛选先行（qoder_group_ids 非空时仅纳入所选分组的账号，
    // 未分组账号不参与，对齐 Buddy 池 T10 语义）；白名单 fail-open（空 = 全部含
    // 凭证账号入池，needs_relogin 单点表达禁用）；开关由 qoder_enabled 全局控制。
    // access_token 取 token store 快照（sync_from_qoder 跳过空令牌账号）；请求期
    // 真凭证由 identity 回调按次经 ensure_fresh 解析（含惰性刷新），池内快照仅作入池门槛。
    let qoder_accounts_raw = crate::commands::qoder::load_pool(state);
    let token_store = crate::tasks::qoder_common::load_token_store(state);
    let qoder_group_filter: Option<std::collections::HashSet<&str>> =
        if pool_file.qoder_group_ids.is_empty() {
            None
        } else {
            Some(pool_file.qoder_group_ids.iter().map(|s| s.as_str()).collect())
        };
    // Qoder 池标签筛选（与分组合取交集，D5）
    let qoder_tag_filter = crate::api_server::org_index::tag_uid_set(&pool_file.qoder_tag_ids, &tag_map);
    let qoder_sync: Vec<crate::api_server::pool::QoderSyncAccount> = qoder_accounts_raw
        .iter()
        .filter(|a| {
            let group_ok = qoder_group_filter
                .as_ref()
                .map_or(true, |f| f.contains(a.group_id.as_str()));
            let tag_ok = qoder_tag_filter.as_ref().map_or(true, |t| t.contains(&a.id));
            group_ok && tag_ok
        })
        .map(|a| crate::api_server::pool::QoderSyncAccount {
            uid: a.id.clone(),
            name: a.nickname.clone(),
            access_token: token_store
                .get("tokens")
                .and_then(|t| t.get(&a.id))
                .and_then(|c| c.get("access_token"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            machine_id: a
                .device_profile
                .as_ref()
                .map(|p| p.machine_id.clone())
                .unwrap_or_default(),
            needs_relogin: a.needs_relogin,
            // issue #102 智能调度 + issue #91 reserve 过滤：余额/到期/快照时间
            // 随 qoder_credits 回写链路入池（旧数据无字段 → None → fail-open）
            credits: a.credits_balance,
            credits_expire_at: a.credits_expire_at,
            credits_fetched_at: a
                .credits_fetched_at
                .as_deref()
                .and_then(fs_utils::parse_ts_loose),
        })
        .collect();
    let qoder_ids: Vec<String> = qoder_sync.iter().map(|a| a.uid.clone()).collect();
    let qoder_uids = effective_qoder_uids(&pool_file, &qoder_ids);
    qoder_pool.sync_from_qoder(&qoder_sync, &qoder_uids);
    // buddy-ai 独立池装配：buddy_ai_accounts 表独立取号独立入池，与 wb 池零混居
    //（§3.1 硬约束 1）；fail-open 全量含凭证账号入池（禁用由 needs_relogin 表达，
    // 对齐 Qoder 池语义）。分组筛选先行（buddy_ai_group_ids 非空时仅纳入所选分组，
    // 未分组账号不参与，对齐 WB/Qoder 池 T10 语义）+ 标签筛选取交集（D5 池语义）。
    // 开关 buddy_ai_enabled 在网关路由层消费（默认关，dispatch 显式开启制）
    let buddy_ai_accounts_raw = crate::commands::workbuddy::buddy_ai_upstream_accounts(state);
    let buddy_ai_group_filter: Option<std::collections::HashSet<&str>> =
        if pool_file.buddy_ai_group_ids.is_empty() {
            None
        } else {
            Some(
                pool_file
                    .buddy_ai_group_ids
                    .iter()
                    .map(|s| s.as_str())
                    .collect(),
            )
        };
    let buddy_ai_tag_filter =
        crate::api_server::org_index::tag_uid_set(&pool_file.buddy_ai_tag_ids, &tag_map);
    let buddy_ai_accounts: Vec<_> = match (&buddy_ai_group_filter, &buddy_ai_tag_filter) {
        (Some(f), Some(t)) => buddy_ai_accounts_raw
            .into_iter()
            .filter(|a| f.contains(a.group_id.as_str()) && t.contains(&a.uid))
            .collect(),
        (Some(f), None) => buddy_ai_accounts_raw
            .into_iter()
            .filter(|a| f.contains(a.group_id.as_str()))
            .collect(),
        (None, Some(t)) => buddy_ai_accounts_raw
            .into_iter()
            .filter(|a| t.contains(&a.uid))
            .collect(),
        (None, None) => buddy_ai_accounts_raw,
    };
    let buddy_ai_uids: Vec<String> = buddy_ai_accounts.iter().map(|a| a.uid.clone()).collect();
    buddy_ai_pool.sync_from_wb(&buddy_ai_accounts, &buddy_ai_uids);
    // CodeArts 池装配（阶段2）：账号池行 + token store（凭证存在徽标）→
    // CodeartsSyncAccount。AK/SK 明文不入池，池内 jwt 槽位恒空；真凭证由
    // codearts_identity 回调按次从 vault 解析。分组/标签筛选与其余池同构。
    let codearts_accounts_raw =
        crate::store::docs::codearts_pool_load(&crate::store::db(&state.data_dir));
    let codearts_tokens =
        crate::store::docs::codearts_token_store_load(&crate::store::db(&state.data_dir));
    let codearts_group_filter: Option<std::collections::HashSet<&str>> =
        if pool_file.codearts_group_ids.is_empty() {
            None
        } else {
            Some(pool_file.codearts_group_ids.iter().map(|s| s.as_str()).collect())
        };
    let codearts_tag_filter =
        crate::api_server::org_index::tag_uid_set(&pool_file.codearts_tag_ids, &tag_map);
    let codearts_sync: Vec<crate::api_server::pool::CodeartsSyncAccount> = codearts_accounts_raw
        .get("accounts")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|a| {
            let id = a.get("id").and_then(Value::as_str)?.to_string();
            let group_ok = codearts_group_filter
                .as_ref()
                .map_or(true, |f| f.contains(a.get("group_id").and_then(Value::as_str).unwrap_or("")));
            let tag_ok = codearts_tag_filter.as_ref().map_or(true, |t| t.contains(&id));
            if !group_ok || !tag_ok {
                return None;
            }
            // 凭证存在 = token store 中有该账号占位行（credential_source=vault）
            let has_cred = codearts_tokens
                .get("tokens")
                .and_then(|t| t.get(&id))
                .and_then(|r| r.get("credential_source"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let credits_fetched_at = a
                .get("credits_fetched_at")
                .and_then(Value::as_str)
                .and_then(fs_utils::parse_ts_loose);
            Some(crate::api_server::pool::CodeartsSyncAccount {
                uid: id,
                name: a.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                enabled: has_cred,
                credits: a.get("credits_balance").and_then(Value::as_f64),
                credits_expire_at: a.get("credits_expire_at").and_then(Value::as_i64),
                credits_fetched_at,
            })
        })
        .collect();
    let codearts_ids: Vec<String> = codearts_sync.iter().map(|a| a.uid.clone()).collect();
    let codearts_uids = if pool_file.codearts_enabled_uids.is_empty() {
        codearts_ids
    } else {
        pool_file.codearts_enabled_uids.clone()
    };
    codearts_pool.sync_from_codearts(&codearts_sync, &codearts_uids);

    // 429 账号×模型冷却恢复（独立表 account_model_cooldowns）：
    // 先删已解冻行，再按池标签注入；内存已有条目取 max（热重载不缩短窗口）。
    // 账号已不在池内的行不注入；过期行由上面的 delete_expired 兜底清理。
    {
        let store = crate::store::db(&state.data_dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let expired = crate::store::docs::account_model_cooldowns_delete_expired(&store, now)
            .unwrap_or(0);
        if expired > 0 {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!("account model cooldown cleanup: removed {expired} expired row(s)"),
            );
        }
        let model_cds = crate::store::docs::account_model_cooldowns_load(&store);
        pool.restore_model_cooldowns("trae", &model_cds);
        wb_pool.restore_model_cooldowns("buddy", &model_cds);
        qoder_pool.restore_model_cooldowns("qoder", &model_cds);
        buddy_ai_pool.restore_model_cooldowns("buddy-ai", &model_cds);
    }
    Ok((pool.count(), wb_uids.len(), wb_accounts.len(), qoder_pool.count(), codearts_pool.count()))
}

/// 网关运行中热重载两池（凭据/成员变更联动）：OAuth 重登、refresh_token 刷新、
/// 手动更新 JWT、导入账号、保存账号池后调用；服务未运行时为 no-op。
/// 全量重建修复运行中池的陈旧快照——旧 JWT / SessionDead 禁用 / 冷却 / 积分 /
/// 新勾选成员缺失（此前仅 note_refresh_success 单点回填 JWT，覆盖不了这些场景，
/// 用户实测「刚登录的 JWT 网关还是不行」即此根因）。
pub fn reload_pools_if_running(
    state: &AppState,
    runtime: &Mutex<Option<ApiServerRuntime>>,
) {
    // 锁序纪律：runtime 锁内只克隆共享句柄，apply_pool_snapshot 的读库全部放锁外。
    // apply_pool_snapshot 要连读 vault/pool/groups/cooldowns/credits/device_map/tags/
    // token_store 八处，而 store 是单连接 Mutex——持 runtime 锁读库会与「持库锁等
    // runtime 锁」的命令路径（push_credits_if_running、api_unified_models、
    // dispatch_policy_set 等）交叉成 ABBA 死锁
    let shared = safe_lock(runtime).as_ref().map(|rt| rt.shared.clone());
    let Some(shared) = shared else { return };
    let (trae, wb_uids, wb_total, qoder, codearts) = match apply_pool_snapshot(
        state,
        &shared.pool,
        &shared.wb_pool,
        &shared.qoder_pool,
        &shared.buddy_ai_pool,
        &shared.codearts_pool,
    ) {
        Ok(t) => t,
        Err(e) => {
            // 审查修复 fail-closed：读失败跳过本次装配、保留现有池态（下次重载自愈）
            fs_utils::app_log(
                &state.data_dir,
                &format!("[api_pool] 凭据/成员变更联动热重载读失败，保留现有池态: {e}"),
            );
            return;
        }
    };
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务池热重载(凭据/成员变更联动): trae_pool={trae} wb_whitelist={wb_uids} wb_accounts={wb_total} qoder_pool={qoder} codearts_pool={codearts}"
        ),
    );
}

/// 网关运行中回写 Trae 池积分快照（issue #67）：refresh_remaining_credits 刷新后
/// 调用，让 expire_first 等策略基于最新积分选号。此前刷新只写库不回写池，秃号
/// 内存中 credits>0 永远 selectable、粘性/策略持续命中同一账号。服务未运行时
/// no-op；仅回写 Trae 池（WB 池经 write_back_pool_balances 独立链路运行期拨新）。
/// `fresh_uids`（2026-12 审查问题1 逐 uid 门控）：本轮真实采集成功的 uid 集合。
/// Some 时快照仅回写这些 uid——pool 侧 update_credits_snapshot 对命中的每个 uid
/// 无条件拨新 credits_fetched_at，把「本轮查询失败、余额未变」的账号也判「新鲜」
/// 会让 reserve 过滤 fail-open（陈旧余额持续可取号），与 impl 侧 updated_at 的
/// ok_count 门控同口径；None = 不过滤（既有调用面语义，保留给非 impl 入口）。
pub fn push_credits_if_running(
    state: &AppState,
    runtime: &Mutex<Option<ApiServerRuntime>>,
    fresh_uids: Option<&std::collections::BTreeSet<String>>,
) {
    // 锁序纪律（同 reload_pools_if_running）：runtime 锁内只克隆共享句柄，
    // remaining_credits 读库放锁外，避免与「持库锁等 runtime 锁」的命令路径互相等待
    let shared = safe_lock(runtime).as_ref().map(|rt| rt.shared.clone());
    let Some(shared) = shared else { return };
    let credits_file: RemainingCreditsFile =
        crate::store::docs::remaining_credits_load(&crate::store::db(&state.data_dir));
    // 三键拨新（issue #109）：此前只拨余额两键，credits_expire_at 钉死在装配时刻——
    // 网关启动后新登录/新刷新的账号池内 expire=None，被 expire_first
    // 「有过期时间者优先」恒压（调度持续命中带旧到期信息的老账号，新会话同样命中）；
    // 充值续期后的新到期也进不了池，旧值已过期的账号甚至被 selectable 整体排除。
    // 积分与到期均对齐 apply_pool_snapshot 装配口径：优先 general 表，到期用
    // merge_pool_expire_times（general 优先、混合口径兜底），池状态与重启后一致
    let expire_times = merge_pool_expire_times(&credits_file);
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
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "API服务池积分回写(运行期): n={}{}",
            pool_snapshot.len(),
            fresh_uids.map(|s| format!("（本轮采集成功 {} / 快照 {}，失败 uid 不拨新）", s.len(), credits_file.credits.len())).unwrap_or_default(),
        ),
    );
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
    qoder_enabled: Option<bool>,
    qoder_hedge_threshold_ms: Option<u64>,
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
        trae_hedge_threshold_ms: trae_hedge_threshold_ms.unwrap_or(existing.trae_hedge_threshold_ms),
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
        qoder_hedge_threshold_ms: qoder_hedge_threshold_ms
            .unwrap_or(existing.qoder_hedge_threshold_ms),
        qoder_sticky_enabled: qoder_sticky_enabled.unwrap_or(existing.qoder_sticky_enabled),
        qoder_flash_free_rate: qoder_flash_free_rate.unwrap_or(existing.qoder_flash_free_rate),
        qoder_enabled_uids: qoder_uids.unwrap_or_else(|| existing.qoder_enabled_uids.clone()),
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
/// + Qoder 池配置：白名单 / 分组筛选 / 池内策略（未传字段保留原值）。
/// 策略与参数热应用；成员/分组变更走凭据/成员变更联动热重载，保存后立即生效。
/// async：本命令含多次读库 + 一次全量池重建（apply_pool_snapshot），
/// 同步执行会阻塞主线程；锁序不变（配置锁先释放、runtime 锁只做热应用）。
#[tauri::command(async)]
pub fn pool_set(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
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
    // Qoder 竞速对冲阈值毫秒（F-80-余 v2，0 = 关闭）；None = 保留原值
    qoder_hedge_threshold_ms: Option<u64>,
    // Qoder 会话粘性开关（F-80-余 v2）；None = 保留原值
    qoder_sticky_enabled: Option<bool>,
    // Qwen3.8-Flash 免费活动倍率覆盖开关（issue #111，默认开）；None = 保留原值
    qoder_flash_free_rate: Option<bool>,
    // Qoder 池入池白名单（qd- 前缀账号 id）；None = 保留原值
    qoder_uids: Option<Vec<String>>,
    // Qoder 池分组筛选；None = 保留原值
    qoder_group_ids: Option<Vec<String>>,
    // Qoder 池内调度策略（空串 = 跟随 Trae 池）；None = 保留原值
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
    // B1（审查修复清单 v1.4.9）：api_pool 整文档覆盖写互斥——3 个写点
    // （本命令 / shared_groups ③段 / tags ③段）并发「load→merge→kv_set」互相
    // 覆盖丢配置。进程级叶子锁：写点均在池/org 锁释放后获取，持锁期间不再取
    // 其他锁（热重载在锁外）；启动迁移在 server bind 前无并发窗口，不取锁
    let _cfg = POOL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // R1 fail-closed（审查修复）：读改写基线走严格版读取——读失败上抛放弃写，
    // 绝不以 Default 为基线整键写回（否则 api_pool 全量配置覆盖丢失）
    let existing: ApiPoolFile = load_pool_file_checked(&state.data_dir)?;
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
    // 签名不动，存量单测零改动）；热应用统一在 POOL_CFG_LOCK 临界区外执行（M8）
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
    if let Some(v) = codearts_enabled { pool_file.codearts_enabled = v; }
    if let Some(v) = codearts_strategy { pool_file.codearts_strategy = v; }
    if let Some(v) = codearts_uids { pool_file.codearts_enabled_uids = v; }
    if let Some(v) = codearts_group_ids { pool_file.codearts_group_ids = v; }
    if let Some(v) = codearts_tag_ids { pool_file.codearts_tag_ids = v; }
    if let Some(v) = codearts_account_concurrency_limit { pool_file.codearts_account_concurrency_limit = v; }
    if let Some(v) = codearts_pool_sticky_ttl_secs { pool_file.codearts_pool_sticky_ttl_secs = v; }
    if let Some(v) = codearts_sticky_ttl_secs { pool_file.codearts_sticky_ttl_secs = v; }
    if let Some(v) = codearts_hedge_threshold_ms { pool_file.codearts_hedge_threshold_ms = v; }
    if let Some(v) = codearts_sticky_enabled { pool_file.codearts_sticky_enabled = v; }
    crate::store::db(&state.data_dir).kv_set("api_pool", &pool_file)?;
    drop(_cfg);
    // 热应用（配置锁外）：运行中即改内存池策略（Buddy 池空值沿用 Trae 池策略，与启动逻辑一致）
    if let Some(rt) = safe_lock(&runtime).as_ref() {
        rt.shared
            .pool
            .set_strategy(crate::api_server::pool::PoolStrategy::parse(&pool_file.strategy));
        rt.shared.wb_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_wb(&pool_file.strategy, &pool_file.wb_strategy),
        );
        // Qoder 池策略热应用（空 = 跟随 Trae 池，与启动逻辑一致）
        rt.shared.qoder_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_qoder(&pool_file.strategy, &pool_file.qoder_strategy),
        );
        // buddy-ai 池策略热应用（空 = 跟随 Trae 池，与启动逻辑一致）
        rt.shared.buddy_ai_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_buddy_ai(
                &pool_file.strategy,
                &pool_file.buddy_ai_strategy,
            ),
        );
        // per-pool 三参数热应用（F-76②/F-77 拆分版）：并发上限 / 池粘性 TTL /
        // 显式会话粘性 TTL 三池各自生效
        rt.shared
            .pool
            .set_concurrency_limit(pool_file.trae_account_concurrency_limit);
        rt.shared
            .wb_pool
            .set_concurrency_limit(pool_file.wb_account_concurrency_limit);
        rt.shared
            .qoder_pool
            .set_concurrency_limit(pool_file.qoder_account_concurrency_limit);
        rt.shared
            .trae_sticky
            .set_explicit_ttl(pool_file.trae_sticky_ttl_secs as i64);
        // Trae 池竞速对冲阈值热应用（F-76③ 同构，per-pool 独立配置）
        rt.shared.trae_hedge_threshold_ms.store(
            pool_file.trae_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.wb_sticky.set_explicit_ttl(pool_file.wb_sticky_ttl_secs as i64);
        rt.shared
            .qoder_sticky
            .set_explicit_ttl(pool_file.qoder_sticky_ttl_secs as i64);
        rt.shared.wb_longctx_downgrade.store(
            pool_file.wb_longctx_downgrade,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.wb_hedge_threshold_ms.store(
            pool_file.wb_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.trae_pool_sticky_ttl_secs.store(
            pool_file.trae_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.wb_pool_sticky_ttl_secs.store(
            pool_file.wb_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.qoder_pool_sticky_ttl_secs.store(
            pool_file.qoder_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        // buddy-ai 池粘性 TTL + 显式会话粘性热应用（§4.2）
        rt.shared.buddy_ai_pool_sticky_ttl_secs.store(
            pool_file.buddy_ai_pool_sticky_ttl_secs,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.buddy_ai_sticky_enabled.store(
            pool_file.buddy_ai_sticky_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // buddy-ai per-pool 三参数热应用（并发上限 / 显式会话粘性 TTL / 对冲阈值）
        rt.shared
            .buddy_ai_pool
            .set_concurrency_limit(pool_file.buddy_ai_account_concurrency_limit);
        rt.shared
            .buddy_ai_sticky
            .set_explicit_ttl(pool_file.buddy_ai_sticky_ttl_secs as i64);
        rt.shared.buddy_ai_hedge_threshold_ms.store(
            pool_file.buddy_ai_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        // buddy-ai 池上游开关热应用（审查修复（M8）：原在 POOL_CFG_LOCK 临界区内
        // 嵌套等待 runtime 锁放大持锁时长，移到锁外热应用段统一执行；None = 存原值，
        // 与旧行为等价）
        rt.shared.buddy_ai_enabled.store(
            pool_file.buddy_ai_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Buddy 资源开关热应用（此前仅启动时读取，改动需重启服务生效）
        rt.shared
            .wb_enabled
            .store(pool_file.wb_enabled, std::sync::atomic::Ordering::Relaxed);
        // Trae 池开关热应用（每池自管开关，默认开）
        rt.shared.trae_enabled.store(
            pool_file.trae_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.wb_default_thinking.store(
            pool_file.wb_default_thinking,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared
            .wb_tool_exec
            .store(pool_file.wb_tool_exec, std::sync::atomic::Ordering::Relaxed);
        rt.shared
            .wb_bg_downgrade
            .store(pool_file.wb_bg_downgrade, std::sync::atomic::Ordering::Relaxed);
        // Qoder 上游开关热应用（p3-3）
        rt.shared.qoder_enabled.store(
            pool_file.qoder_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Qoder 竞速对冲阈值 + 会话粘性热应用（F-80-余 v2）
        rt.shared.qoder_hedge_threshold_ms.store(
            pool_file.qoder_hedge_threshold_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.qoder_sticky_enabled.store(
            pool_file.qoder_sticky_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Qwen3.8-Flash 免费活动倍率覆盖热应用（issue #111）
        rt.shared.qoder_flash_free_rate.store(
            pool_file.qoder_flash_free_rate,
            std::sync::atomic::Ordering::Relaxed,
        );
        // CodeArts 池策略/并发/开关热应用（阶段2）
        rt.shared.codearts_pool.set_strategy(
            crate::api_server::pool::PoolStrategy::resolve_codearts(
                &pool_file.strategy, &pool_file.codearts_strategy,
            ),
        );
        rt.shared.codearts_pool.set_concurrency_limit(pool_file.codearts_account_concurrency_limit);
        rt.shared.codearts_enabled.store(
            pool_file.codearts_enabled, std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.codearts_sticky_enabled.store(
            pool_file.codearts_sticky_enabled, std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.codearts_hedge_threshold_ms.store(
            pool_file.codearts_hedge_threshold_ms, std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.codearts_pool_sticky_ttl_secs.store(
            pool_file.codearts_pool_sticky_ttl_secs, std::sync::atomic::Ordering::Relaxed,
        );
        rt.shared.codearts_sticky.set_explicit_ttl(pool_file.codearts_sticky_ttl_secs as i64);
        // 各池保留积分阈值热应用（issue #91 per-pool 化）：显式值优先，
        // 未设置（None）池跟随全局 dispatch_policy.reserve_credits——全局值取
        // save_policy 写盘后的最新值（与 dispatch_policy_set 热应用同一读法），
        // dispatch_policy 自带缓存，无读库开销
        let reserve_global = crate::api_server::dispatch::load_policy(&state.data_dir).reserve_credits;
        rt.shared.pool.set_reserve_credits(effective_reserve(
            pool_file.trae_reserve_credits,
            reserve_global,
        ));
        rt.shared.wb_pool.set_reserve_credits(effective_reserve(
            pool_file.wb_reserve_credits,
            reserve_global,
        ));
        rt.shared.qoder_pool.set_reserve_credits(effective_reserve(
            pool_file.qoder_reserve_credits,
            reserve_global,
        ));
        rt.shared.buddy_ai_pool.set_reserve_credits(effective_reserve(
            pool_file.buddy_ai_reserve_credits,
            reserve_global,
        ));
        rt.shared.codearts_pool.set_reserve_credits(effective_reserve(
            pool_file.codearts_reserve_credits,
            reserve_global,
        ));
    }
    // 成员/分组热应用：此前仅策略/参数热生效，成员变更要求重启服务；
    // 现统一走凭据/成员变更联动热重载，保存账号池后立即生效
    reload_pools_if_running(&state, &runtime);
    Ok(())
}

/// 返回运行中池的实时状态（冷却/积分等）；服务未运行时返回空数组
#[tauri::command(async)]
pub fn pool_status(runtime: State<'_, Mutex<Option<ApiServerRuntime>>>) -> Vec<PoolStatus> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt.shared.pool.status_list(),
        None => vec![],
    }
}

/// 返回运行中 WB 池的实时状态（F-77⑤ 可观测：含 per-account inflight 在途计数）；
/// 服务未运行时返回空数组
#[tauri::command(async)]
pub fn wb_pool_status(runtime: State<'_, Mutex<Option<ApiServerRuntime>>>) -> Vec<PoolStatus> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt.shared.wb_pool.status_list(),
        None => vec![],
    }
}

/// WB 池逐账号诊断（issue #278 P0-2）：透出 pool::diagnose() 的禁用归因与
/// 禁用来源（sync_disabled 区分「DB 同步侧禁用」与「网关运行期禁用」），
/// 前端账号页据此把「备用」徽标升级为「会话失效（红）/ 上游限制（橙）」并
/// 提供「重新启用」操作。服务未运行时返回空数组
#[derive(serde::Serialize)]
pub struct WbPoolAccountDiag {
    pub uid: String,
    pub name: String,
    pub disabled: bool,
    /// true = DB 同步侧禁用（需重新登录）；false 且 disabled = 仅运行期禁用（可重新启用）
    pub sync_disabled: bool,
    pub reason: String,
}

#[tauri::command(async)]
pub fn wb_pool_diagnose(
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Vec<WbPoolAccountDiag> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt
            .shared
            .wb_pool
            .diagnose()
            .into_iter()
            .map(|d| WbPoolAccountDiag {
                uid: d.uid,
                name: d.name,
                disabled: d.disabled,
                sync_disabled: d.sync_disabled,
                reason: d.reason,
            })
            .collect(),
        None => vec![],
    }
}

/// WB 账号「重新启用」（issue #278 P1-3）：清除网关运行期禁用（纯内存态）。
/// 前端约定：调用前先经 `workbuddy_refresh_token` 探测凭证——刷新成功才调本
/// 命令（后端仅复位内存态，不触上游）；刷新失败（401/refresh_token 失效）时
/// 不调用，前端展示失败原因引导重登。
/// 仅对「仅运行期禁用」条目生效；DB 同步侧禁用（needs_relogin）返回 Ok(false)
/// 由前端引导走重登链路。
#[tauri::command(async)]
pub fn wb_pool_reenable(
    uid: String,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<bool, String> {
    let guard = safe_lock(&runtime);
    let pool = match guard.as_ref() {
        Some(rt) => &rt.shared.wb_pool,
        None => return Err("API 服务未运行，无需重新启用".into()),
    };
    if pool.clear_runtime_disabled(&uid) {
        Ok(true)
    } else {
        // 区分「同步侧禁用」与「不在池/本就健康」，给前端明确引导
        match pool.disable_origin(&uid) {
            None => Err("该账号不在 WB 运行池中".into()),
            Some(true) => Err("该账号为登录态失效（需重新登录），请先重新登录账号".into()),
            Some(false) => Ok(false), // 本就健康（或已被其它路径恢复），幂等成功
        }
    }
}

/// 返回运行中 Qoder 池的实时状态（Qoder「资源调度」页可观测，含 per-account
/// inflight 在途计数）；服务未运行时返回空数组
#[tauri::command(async)]
pub fn qoder_pool_status(runtime: State<'_, Mutex<Option<ApiServerRuntime>>>) -> Vec<PoolStatus> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt.shared.qoder_pool.status_list(),
        None => vec![],
    }
}

/// 返回运行中 CodeArts 池的实时状态（阶段2「资源调度」页可观测，含 per-account
/// inflight 在途计数）；服务未运行时返回空数组
#[tauri::command(async)]
pub fn codearts_pool_status(runtime: State<'_, Mutex<Option<ApiServerRuntime>>>) -> Vec<PoolStatus> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt.shared.codearts_pool.status_list(),
        None => vec![],
    }
}

/// issue #289：模型级冷却快照（资源总览可观测）——当前冷却中的模型、剩余秒数、
/// 成因（queued 上游排队限流 / server 上游 5xx / timeout 首字超时）与最近探测
/// 时刻。冷却表为进程级内存态（重启清零、不落盘），快照直接读静态表，服务未
/// 运行时残留条目随窗口自然过期，无需运行时判空。
#[tauri::command(async)]
pub fn api_server_model_cooldowns() -> Vec<crate::api_server::qoder_route::ModelCooldownSnapshot> {
    crate::api_server::qoder_route::model_cooldown_snapshots()
}

/// 手动同步 CodeArts 模型目录（资源调度页「立即同步」按钮；与 scheduler/CLI 同款）。
#[tauri::command]
pub async fn codearts_catalog_sync(state: State<'_, AppState>) -> Result<usize, String> {
    let st = AppState {
        data_dir: state.data_dir.clone(),
        jwt_refresh_lock: state.inner().jwt_refresh_lock.clone(),
        qoder_pool_lock: state.inner().qoder_pool_lock.clone(),
        codearts_pool_lock: state.inner().codearts_pool_lock.clone(),
        wb_pool_lock: state.inner().wb_pool_lock.clone(),
        buddy_ai_pool_lock: state.inner().buddy_ai_pool_lock.clone(),
        doubao_pool_lock: state.inner().doubao_pool_lock.clone(),
        group_defs_lock: state.inner().group_defs_lock.clone(),
    };
    tauri::async_runtime::spawn_blocking(move || {
        let out = crate::tasks::codearts_catalog::run_task(&st)?;
        Ok(out.get("models").and_then(serde_json::Value::as_u64).unwrap_or(0) as usize)
    })
    .await
    .map_err(|e| format!("目录同步任务失败: {e}"))?
}

/// 返回运行中 Buddy 国际版（buddy-ai）池的实时状态（全局 API 管理·API Keys
/// 调度配置候选 + 摘要卡可观测，含 per-account inflight 在途计数）；
/// 服务未运行时返回空数组
#[tauri::command(async)]
pub fn buddy_ai_pool_status(runtime: State<'_, Mutex<Option<ApiServerRuntime>>>) -> Vec<PoolStatus> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt.shared.buddy_ai_pool.status_list(),
        None => vec![],
    }
}

// ==================== 池级指纹清洗开关（issue #158 P1-4） ====================

/// 池级指纹清洗开关视图：`wb_sanitize`（wb + Trae 池共用）与 `qoder_sanitize`
/// （Qoder 池独立，池级风控画像分开治理）。清洗是防风控手段，默认恒开；
/// 服务未运行时返回错误（与 sanitize_switch_set 同口径）——前端按加载失败
/// 置灰展示，避免「可点但保存必失败」的误导态（审查修复：此前回显默认值，
/// 置灰设计失效）
#[tauri::command(async)]
pub fn sanitize_switches_get(
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<serde_json::Value, String> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => Ok(serde_json::json!({
            "wb": rt.shared.wb_sanitize.load(std::sync::atomic::Ordering::Relaxed),
            "qoder": rt
                .shared
                .qoder_sanitize
                .load(std::sync::atomic::Ordering::Relaxed),
        })),
        None => Err("API 服务未运行，开关不可用".into()),
    }
}

/// 池级指纹清洗开关热切换：仅改内存 AtomicBool，下一请求即生效，无持久化
/// （重启复位默认开——关清洗属临时排障手段，不做持久默认）
#[tauri::command]
pub fn sanitize_switch_set(
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    pool: String,
    enabled: bool,
) -> Result<(), String> {
    // 锁内只改内存 Atomic + 取 data_dir；日志文件 IO 移到锁外，缩短临界区
    let (label, data_dir) = {
        let guard = safe_lock(&runtime);
        let Some(rt) = guard.as_ref() else {
            return Err("API 服务未运行，开关不可用".into());
        };
        let (flag, label) = match pool.as_str() {
            "wb" => (&rt.shared.wb_sanitize, "wb/Trae"),
            "qoder" => (&rt.shared.qoder_sanitize, "qoder"),
            "codearts" => (&rt.shared.codearts_sanitize, "codearts"),
            other => return Err(format!("未知清洗开关池: {other}")),
        };
        flag.store(enabled, std::sync::atomic::Ordering::Relaxed);
        (label, rt.shared.data_dir.clone())
    };
    // 关清洗是排障动作（会重新暴露客户端指纹、可能触发渠道风控），落一行
    // app.log 留痕：事后复盘「何时关过哪个池」可查，无需依赖用户记忆
    crate::fs_utils::app_log(
        &data_dir,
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
    let _cfg = POOL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // R1 fail-closed（审查修复）：同 pool_set，读失败上抛放弃写
    let mut pf = load_pool_file_checked(data_dir)?;
    apply(&mut pf);
    crate::store::db(data_dir).kv_set("api_pool", &pf)
}

/// 池级伪流式开关视图（issue #213）：`wb_pseudo_stream`（Buddy CN 档）与
/// `buddy_ai_pseudo_stream`（BuddyAI Intl 档独立灰度）。运行中回内存热切换值；
/// 服务未运行时回读持久化值（P3-1a：UI 可见启动默认，不再置灰误显默认关）
/// async：含读库回退分支（load_pool_file），不占主线程。
/// 锁序纪律：持久化值在锁外先读，锁内只取内存 Atomic。
#[tauri::command(async)]
pub fn pseudo_stream_switches_get(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<serde_json::Value, String> {
    // 锁序纪律：runtime 锁内只取内存 Atomic（含 trae），读库回退放锁外，
    // 避免与「持库锁等 runtime 锁」路径成环（卡死修复）
    let running = {
        let guard = safe_lock(&runtime);
        guard.as_ref().map(|rt| {
            (
                rt.shared
                    .wb_pseudo_stream
                    .load(std::sync::atomic::Ordering::Relaxed),
                rt.shared
                    .buddy_ai_pseudo_stream
                    .load(std::sync::atomic::Ordering::Relaxed),
                rt.shared
                    .trae_pseudo_stream
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        })
    };
    let (wb, buddy_ai, trae) = match running {
        Some(v) => v,
        None => {
            // 锁外读库：持 runtime 锁读库会与「持库锁等 runtime 锁」路径成环
            let pf = load_pool_file(&state.data_dir);
            (pf.wb_pseudo_stream, pf.buddy_ai_pseudo_stream, pf.trae_pseudo_stream)
        }
    };
    Ok(serde_json::json!({ "wb": wb, "buddy_ai": buddy_ai, "trae": trae }))
}

/// 池级伪流式开关切换（issue #213 P3-1a）：内存 AtomicBool 即时生效 +
/// api_pool 持久化写回（重启保留）；持久化值作启动默认，运行时可随时改。
/// 服务未运行时仅持久化（启动即按该值装载），不再硬性拒绝
#[tauri::command]
pub fn pseudo_stream_switch_set(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    pool: String,
    enabled: bool,
) -> Result<(), String> {
    let (label, data_dir) = {
        let guard = safe_lock(&runtime);
        match guard.as_ref() {
            Some(rt) => {
                let flag = match pool.as_str() {
                    "wb" => &rt.shared.wb_pseudo_stream,
                    "buddy_ai" => &rt.shared.buddy_ai_pseudo_stream,
                    "trae" => &rt.shared.trae_pseudo_stream,
                    other => return Err(format!("未知伪流式开关池: {other}")),
                };
                flag.store(enabled, std::sync::atomic::Ordering::Relaxed);
                (
                    match pool.as_str() {
                        "wb" => "wb",
                        "buddy_ai" => "buddy-ai",
                        "trae" => "trae",
                        _ => unreachable!("上方 match 已拒绝未知池"),
                    },
                    rt.shared.data_dir.clone(),
                )
            }
            None => {
                // 服务未运行也要校验 pool（审查修复）：未知池此前会静默假成功
                //（不写任何字段却返回 Ok + 落「已切换」日志失真）
                if pool != "wb" && pool != "buddy_ai" && pool != "trae" {
                    return Err(format!("未知伪流式开关池: {pool}"));
                }
                (
                    match pool.as_str() {
                        "wb" => "wb",
                        "buddy_ai" => "buddy-ai",
                        "trae" => "trae",
                        _ => unreachable!("上方已校验"),
                    },
                    state.data_dir.clone(),
                )
            }
        }
    };
    let pool_key = pool.clone();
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
/// async：含读库回退分支（load_pool_file），不占主线程；锁序同伪流式开关视图。
#[tauri::command(async)]
pub fn retry_budgets_get(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<serde_json::Value, String> {
    let running = {
        let guard = safe_lock(&runtime);
        guard
            .as_ref()
            .map(|rt| (rt.shared.retry_budget(false), rt.shared.retry_budget(true)))
    };
    let (wb, buddy_ai) = match running {
        Some(v) => v,
        None => {
            // 锁外读库：持 runtime 锁读库会与「持库锁等 runtime 锁」路径成环
            let pf = load_pool_file(&state.data_dir);
            (pf.wb_retry_budget, pf.buddy_ai_retry_budget)
        }
    };
    Ok(serde_json::json!({ "wb": wb, "buddy_ai": buddy_ai }))
}

/// 池级换号重试预算设置（issue #213 P3-1a）：内存 AtomicU32 即时生效 +
/// api_pool 持久化写回（重启保留）；与 hedge 阈值同档；pool ∈ {"wb", "buddy_ai"}。
/// 服务未运行时仅持久化（启动即按该值装载）
#[tauri::command]
pub fn retry_budget_set(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    pool: String,
    value: u32,
) -> Result<(), String> {
    // clamp 对齐前端 UI（BuddyApiService/BuddyAiApiService 0-16）：防御直调
    // invoke 设置超大值使换号轮数失去上限（budget_exhausted 恒 false）
    let value = value.min(16);
    let data_dir = {
        let guard = safe_lock(&runtime);
        match guard.as_ref() {
            Some(rt) => {
                match pool.as_str() {
                    "wb" => rt
                        .shared
                        .wb_retry_budget
                        .store(value, std::sync::atomic::Ordering::Relaxed),
                    "buddy_ai" => rt
                        .shared
                        .buddy_ai_retry_budget
                        .store(value, std::sync::atomic::Ordering::Relaxed),
                    other => return Err(format!("未知重试预算池: {other}")),
                }
                rt.shared.data_dir.clone()
            }
            None => {
                if pool != "wb" && pool != "buddy_ai" {
                    return Err(format!("未知重试预算池: {pool}"));
                }
                state.data_dir.clone()
            }
        }
    };
    let pool_key = pool.clone();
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
/// async：含读库回退分支（load_pool_file），不占主线程；锁序同伪流式开关视图。
#[tauri::command(async)]
pub fn pseudo_keepalive_get(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<u64, String> {
    let running = {
        let guard = safe_lock(&runtime);
        guard.as_ref().map(|rt| {
            rt.shared
                .pseudo_keepalive_secs
                .load(std::sync::atomic::Ordering::Relaxed)
        })
    };
    Ok(match running {
        Some(v) => v,
        // 锁外读库：持 runtime 锁读库会与「持库锁等 runtime 锁」路径成环
        None => load_pool_file(&state.data_dir).pseudo_keepalive_secs,
    })
}

/// 伪流式等待期 keep-alive 间隔设置（秒；clamp 0–60，0 = 关闭）；
/// 内存 AtomicU64 即时生效 + api_pool 持久化写回（issue #213 P3-1a，重启保留）。
/// 服务未运行时仅持久化（启动即按该值装载）
#[tauri::command]
pub fn pseudo_keepalive_set(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    secs: u64,
) -> Result<(), String> {
    let clamped = secs.clamp(0, 60);
    let data_dir = {
        let guard = safe_lock(&runtime);
        match guard.as_ref() {
            Some(rt) => {
                rt.shared
                    .pseudo_keepalive_secs
                    .store(clamped, std::sync::atomic::Ordering::Relaxed);
                rt.shared.data_dir.clone()
            }
            None => state.data_dir.clone(),
        }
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
/// async：含读库回退分支（load_pool_file），不占主线程；锁序同伪流式开关视图。
#[tauri::command(async)]
pub fn pseudo_ttft_fallback_get(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<u64, String> {
    let running = {
        let guard = safe_lock(&runtime);
        guard.as_ref().map(|rt| rt.shared.ttft_fallback_secs())
    };
    Ok(match running {
        Some(v) => v,
        // 锁外读库：持 runtime 锁读库会与「持库锁等 runtime 锁」路径成环
        None => load_pool_file(&state.data_dir).pseudo_ttft_fallback_secs,
    })
}

/// 伪流式首字降级阈值设置（秒；clamp 0–60，0 = 关闭降级）：内存 AtomicU64
/// 即时生效 + api_pool 持久化写回（issue #213 P3-3，重启保留）。
/// 服务未运行时仅持久化（启动即按该值装载）
#[tauri::command]
pub fn pseudo_ttft_fallback_set(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    secs: u64,
) -> Result<(), String> {
    let clamped = secs.clamp(0, 60);
    let data_dir = {
        let guard = safe_lock(&runtime);
        match guard.as_ref() {
            Some(rt) => {
                rt.shared
                    .pseudo_ttft_fallback_secs
                    .store(clamped, std::sync::atomic::Ordering::Relaxed);
                rt.shared.data_dir.clone()
            }
            None => state.data_dir.clone(),
        }
    };
    persist_pseudo_pool_fields(&data_dir, |pf| pf.pseudo_ttft_fallback_secs = clamped)?;
    crate::fs_utils::app_log(
        &data_dir,
        &format!("伪流式首字降级阈值设置：secs={clamped}（即时生效，已持久化，重启保留；0 = 关闭降级）"),
    );
    Ok(())
}

/// 手动同步 Qoder 模型目录（Qoder「资源调度」页；复用每日调度任务入口
/// qoder_catalog::run_task，按池序逐可用账号拉取 CN 区 model/list 并原子采纳）。
/// 返回采纳的模型数；无账号/无凭证返回 Ok(0) 语义的信息（与调度器静默跳过一致）
#[tauri::command]
pub async fn qoder_catalog_sync(state: State<'_, AppState>) -> Result<usize, String> {
    // AppState 可 Clone 语义的字段快照（Arc 锁与真实状态共享，token 刷新互斥不失效）
    let st = AppState {
        data_dir: state.data_dir.clone(),
        jwt_refresh_lock: state.inner().jwt_refresh_lock.clone(),
        qoder_pool_lock: state.inner().qoder_pool_lock.clone(),
        codearts_pool_lock: state.inner().codearts_pool_lock.clone(),
        wb_pool_lock: state.inner().wb_pool_lock.clone(),
        buddy_ai_pool_lock: state.inner().buddy_ai_pool_lock.clone(),
        doubao_pool_lock: state.inner().doubao_pool_lock.clone(),
        group_defs_lock: state.inner().group_defs_lock.clone(),
    };
    tauri::async_runtime::spawn_blocking(move || {
        // run_task 返回 json：{ok:true, models:n} 或 {ok:true, skipped:...}
        let out = crate::tasks::qoder_catalog::run_task(&st)?;
        if let Some(n) = out.get("models").and_then(serde_json::Value::as_u64) {
            Ok(n as usize)
        } else {
            Err(out
                .get("skipped")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("目录未更新")
                .to_string())
        }
    })
    .await
    .map_err(|e| format!("同步任务执行失败: {e}"))?
}

/// 列出 API 日志可用日期列表
#[tauri::command]
pub fn api_logs_list(state: State<'_, AppState>) -> Vec<String> {
    let logger = ApiLogger::for_query(state.logs_dir());
    logger.list_dates(30)
}

/// 读取指定日期的 API 日志内容
#[tauri::command]
pub fn api_logs_detail(state: State<AppState>, date: String) -> Option<String> {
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

#[tauri::command]
pub fn api_logs_search(state: State<AppState>, opts: ApiLogSearchOpts) -> Option<String> {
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
    /// "ok" = 2xx / "fail" = 非 2xx / None = 全部；其他值（含大小写不符）→ 空结果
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

/// B-6：异步命令 + spawn_blocking——30 天扫描（双上限 80 万行/256MB）不再卡
/// UI 线程；Ok 时 Promise 仍 resolve 为 ApiLogRecentResult，前端 invoke 泛型不变
#[tauri::command(async)]
pub async fn api_logs_recent(
    state: State<'_, AppState>,
    opts: ApiLogRecentOpts,
) -> Result<ApiLogRecentResult, String> {
    let dir = state.logs_dir();
    Ok(tauri::async_runtime::spawn_blocking(move || {
        ApiLogger::for_query(dir).recent_entries(
            opts.days,
            opts.page,
            opts.page_size,
            opts.pool.as_deref(),
            opts.result.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("日志查询任务执行失败: {e}"))?)
}

/// 切换 API Debug 模式（开启后记录完整请求/响应）
#[tauri::command]
pub fn api_debug_toggle(
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> Result<bool, String> {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => {
            let current = rt
                .shared
                .debug_enabled
                .load(std::sync::atomic::Ordering::Relaxed);
            let new_val = !current;
            rt.shared
                .debug_enabled
                .store(new_val, std::sync::atomic::Ordering::Relaxed);
            Ok(new_val)
        }
        None => Err("API 服务未运行".into()),
    }
}

/// 查询 API Debug 模式状态
#[tauri::command]
pub fn api_debug_status(
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
) -> bool {
    let guard = safe_lock(&runtime);
    match guard.as_ref() {
        Some(rt) => rt
            .shared
            .debug_enabled
            .load(std::sync::atomic::Ordering::Relaxed),
        None => false,
    }
}

// ==================== 模型列表命令 ====================

/// 读取模型列表（api_models.json，缺失时写入默认列表）
#[tauri::command]
pub fn api_models_list(state: State<'_, AppState>) -> Vec<models_sync::ModelOption> {
    models_sync::load_models(&state.data_dir)
}

/// 从官网配置接口同步模型列表（batch_get_detail_param，不消耗积分）
#[tauri::command]
pub async fn api_models_sync(
    state: State<'_, AppState>,
) -> Result<Vec<models_sync::ModelOption>, String> {
    let data_dir = state.data_dir.clone();
    // 预先在调用方解密账号（vault 依赖 AppState，阻塞线程内不便访问）
    let accounts = crate::vault::load_accounts(&state);
    // 阻塞网络请求放入阻塞线程池，避免卡住异步运行时
    tauri::async_runtime::spawn_blocking(move || models_sync::fetch_official(&data_dir, accounts))
        .await
        .map_err(|e| format!("同步任务执行失败: {e}"))?
}

/// 从 WB 上游模型目录接口同步 wb_model_catalog.json（T5.1/F-37，动态替换；
/// 网关启动时已自动做一次，此命令供手动刷新）。取任一含凭证的 WB 账号。
#[tauri::command]
pub async fn api_wb_catalog_sync(state: State<'_, AppState>) -> Result<usize, String> {
    // 阻塞网络请求放入阻塞线程池，避免卡住异步运行时
    let st = state.inner().clone();
    let accounts = crate::commands::workbuddy::wb_upstream_accounts(&state);
    tauri::async_runtime::spawn_blocking(move || wb_catalog_sync_impl(&st, &accounts))
        .await
        .map_err(|e| format!("同步任务执行失败: {e}"))?
}

/// WB 上游模型目录同步实现（手动命令与调度器 wb-catalog-sync 共用）：
/// accounts 由调用方取好（wb_upstream_accounts，避免双读 pool/token store），
/// 按池序逐可用账号尝试，任一成功即收口返回；全部失败才 Err（调度侧据此转
/// 静默跳过不计失败）。state 仅在交叉确认后回写 needs_relogin 徽标用。
pub(crate) fn wb_catalog_sync_impl(
    state: &crate::state::AppState,
    accounts: &[crate::api_server::pool::WbSyncAccount],
) -> Result<usize, String> {
    wb_catalog_sync_impl_inner(state, accounts, |dir, uid, token, domain, eid, global| {
        crate::api_server::wb_catalog::fetch_and_replace(dir, uid, token, domain, eid, global)
    })
}

/// 逐号顺延核心逻辑（fetch 步骤注入化供单测）：state 仅在交叉确认后回写
/// needs_relogin 徽标用。其余注释见 wb_catalog_sync_impl。
fn wb_catalog_sync_impl_inner(
    state: &crate::state::AppState,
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
    use super::{wb_catalog_sync_impl_inner, wb_catalog_auth_reject_code};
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
            doubao_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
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
            proxy_url: None,
            credits: None,
            credits_expire_at: None,
            credits_fetched_at: None,
            needs_relogin,
            group_id: String::new(),
        }
    }

    /// 池内写入 wb_accounts（uid 反查数据源）：id=池键、uid=上游真 uid。
    /// needs_relogin/relogin_reason 显式落默认值——wb_pool_load 直读行文档，
    /// 缺字段的行读回 Null，断言口径须与落库形态一致。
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
        // 死号徽标回写：wb_pool 内 wb-aaa needs_relogin=true、reason 含交叉确认字样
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
    /// 同档交叉回写行为由 first_account_401_falls_through_and_marks_badge 覆盖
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
                Ok(3) // 国际档成功收口——若跨档不隔离，CN 死号会被此处误标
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


/// 列出 wb_model_catalog.json 中的 WB 模型（Buddy API 服务页展示模型 id/倍率/档位）
#[tauri::command]
pub fn api_wb_catalog_list(state: State<'_, AppState>) -> Vec<crate::api_server::wb_catalog::WbModel> {
    crate::api_server::wb_catalog::load(&state.data_dir)
}

/// Buddy 国际版（buddy-ai）模型目录：kv 动态目录（/v3/config 同步落盘）优先，
/// 缺失回落内置静态表（§4.4）。此前恒回静态表（倍率占位 1.0、能力字段全空），
/// 「同步官网模型」落盘后表格仍不更新的根因。
#[tauri::command]
pub fn api_buddy_ai_catalog_list(state: State<'_, AppState>) -> Vec<crate::api_server::wb_catalog::WbModel> {
    crate::api_server::wb_catalog::buddy_ai_load(&state.data_dir)
}

/// 查询最近 N 天的 API 用量统计（Trae 模型请求桶，按日聚合，直接读盘，服务未运行也可查）
#[tauri::command]
pub fn api_usage_stats(state: State<'_, AppState>, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent(&state.data_dir, days, false)
}

/// 查询最近 N 天的 WB 上游用量统计（wb_days 桶，Buddy「API 服务」页专用，与 Trae 侧分账）
#[tauri::command]
pub fn api_wb_usage_stats(state: State<'_, AppState>, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent(&state.data_dir, days, true)
}

/// 查询最近 N 天的自定义模型用量统计（custom_days 桶，API 管理·用量统计「自定义」筛选专用）
#[tauri::command]
pub fn api_custom_usage_stats(state: State<'_, AppState>, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::Custom,
    )
}

/// 查询最近 N 天的 buddy-ai 国际池用量统计（buddy_ai_days 桶，BuddyAI「积分看板·模型消耗排行」专用）
#[tauri::command]
pub fn api_buddy_ai_usage_stats(
    state: State<'_, AppState>,
    days: Option<u32>,
) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(30).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::BuddyAi,
    )
}

/// 查询最近 N 天的 Qoder 上游用量统计（qoder_days 桶，与 Trae/WB/Custom 侧分账；上游接入前恒空）
#[tauri::command]
pub fn api_qoder_usage_stats(state: State<'_, AppState>, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::Qoder,
    )
}

/// 查询最近 N 天的 CodeArts 上游用量统计（codearts_days 桶，与其余池分账；阶段2）
#[tauri::command]
pub fn api_codearts_usage_stats(state: State<'_, AppState>, days: Option<u32>) -> Vec<crate::api_server::usage::UsageDayView> {
    let days = days.unwrap_or(14).clamp(1, 90);
    crate::api_server::usage::query_recent_in(
        &state.data_dir,
        days,
        crate::api_server::usage::UsageBucket::CodeArts,
    )
}

// ==================== 多 API Key 命令 ====================

/// 读取 API Key 列表与鉴权开关
#[tauri::command(async)]
pub fn api_keys_list(
    state: State<'_, AppState>,
) -> crate::api_server::api_keys::ApiKeysFile {
    crate::api_server::api_keys::load(&state.data_dir)
}

/// 保存 API Key 列表（整表写盘；每次请求重读文件，改动立即生效）。
/// `auth_disabled` 不传时保留现值（避免整表保存覆盖鉴权开关）。
/// 审查 G3：保存动作同样是鉴权状态的写入点，非环回监听时与启动门禁
/// （server.rs::ensure_bind_auth_policy）同策略拦截——否则服务运行中经
/// 此命令关闭鉴权/清空 Key 可绕过启动时校验，局域网裸奔。
/// async：含多处读库（api_keys::load / gateway_settings::load / api_keys::save），
/// 不占主线程；锁序：listen_host 在 runtime 锁内只取内存值，配置回退在锁外读库。
#[tauri::command(async)]
pub fn api_keys_save(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    keys: Vec<crate::api_server::api_keys::ApiKeyEntry>,
    auth_disabled: Option<bool>,
) -> Result<(), String> {
    let prev = crate::api_server::api_keys::load(&state.data_dir);
    let file = crate::api_server::api_keys::ApiKeysFile {
        keys,
        auth_disabled: auth_disabled.unwrap_or(prev.auth_disabled),
    };
    // 非环回监听 + （新状态显式关闭鉴权 或 无任何启用 Key）→ 拒绝保存
    // host 与运行时物理同源（对齐 auth.rs /health 豁免的 M3 修复）：服务运行中读
    // rt.shared.listen_host（实际绑定值）——配置被改回 127.0.0.1 但服务仍监听
    // 0.0.0.0 时按实际值判定，不出现「配置值 vs 实际监听值」分离导致的 fail-open；
    // 未运行时读配置值（下次启动还有 ensure_bind_auth_policy 兜底）。
    // 锁序纪律：runtime 锁内只取内存 listen_host，读库回退必须在锁外完成
    let running_host = {
        let guard = safe_lock(&runtime);
        guard.as_ref().map(|rt| {
            rt.shared
                .listen_host
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
    };
    let host = match running_host {
        Some(h) => h,
        None => crate::api_server::gateway_settings::load(&state.data_dir).host,
    };
    if !crate::api_server::server::is_loopback_host(&host)
        && (file.auth_disabled || !file.has_enabled())
    {
        return Err(format!(
            "当前网关监听地址为 {host}（非本机环回），局域网可访问；\
             出于安全要求必须启用至少一个 API Key 且不可关闭鉴权"
        ));
    }
    crate::api_server::api_keys::save(&state.data_dir, &file)?;
    Ok(())
}

/// Key 组/标签约束覆盖预览（D4/D5）：对传入条目按 org_index 实时展开计算
/// 各池覆盖账号数（前端「覆盖账号数 = 0」强提示用；只读不落盘）。
/// 返回 {key_id: {trae: n, buddy: n, qoder: n, total: n}}。
#[tauri::command]
pub fn api_keys_org_preview(
    state: State<'_, AppState>,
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
        // 与运行时 pool_constraints 分池语义对齐（issue #30 + 2026-12 审查 H-1）：
        // 裸 uid 归属 = 绑定池（缺失归 buddy），混合/非混合统一口径——运行时
        // pool_constraints 的 mixed 分支裸条目同样归 bind_pool；非混合时白名单
        // 整体作用于 bind_pool 所指池（未绑定 = buddy，F-35 旧语义）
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
/// 服务运行中用实时池健康派生 enabled 标记；未运行时放宽（池健康视为可选，
/// wb_enabled 读落盘值）——目录展示不因服务停启而失真（§3.3 #5）
/// async：含大量读库（unified_models_ex 多次 kv_get），不占主线程；
/// 锁序：runtime 锁内只取内存池健康，落盘回退在锁外读库。
#[tauri::command(async)]
pub fn api_unified_models(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    available_only: Option<bool>,
) -> Vec<crate::api_server::unified_catalog::UnifiedModel> {
    let (
        wb_enabled,
        qoder_enabled,
        trae_ok,
        buddy_ok,
        qoder_ok,
        buddy_ai_enabled,
        buddy_ai_ok,
        qoder_flash_free,
        codearts_enabled,
        codearts_ok,
    ) = {
        let guard = safe_lock(&runtime);
        match guard.as_ref() {
            Some(rt) => {
                let s = &rt.shared;
                (
                    s.wb_enabled.load(std::sync::atomic::Ordering::Relaxed),
                    s.qoder_enabled.load(std::sync::atomic::Ordering::Relaxed),
                    // Trae 开关（默认开）参与可用性：关闭时 Trae 源徽章置灰
                    s.trae_enabled.load(std::sync::atomic::Ordering::Relaxed)
                        && s.pool.has_selectable(),
                    s.wb_pool.has_selectable(),
                    s.qoder_pool.has_selectable(),
                    s.buddy_ai_enabled
                        .load(std::sync::atomic::Ordering::Relaxed),
                    s.buddy_ai_pool.has_selectable(),
                    // Qwen3.8-Flash 免费活动覆盖（issue #111），与取号/排序同口径
                    s.qoder_flash_free_rate
                        .load(std::sync::atomic::Ordering::Relaxed),
                    s.codearts_enabled.load(std::sync::atomic::Ordering::Relaxed),
                    s.codearts_pool.has_selectable(),
                )
            }
            None => {
                // 先释放 runtime 锁再读库：持 runtime 锁读库会与「持库锁等
                // runtime 锁」路径（apply_pool_snapshot / push_credits）成环
                drop(guard);
                let pf: ApiPoolFile = crate::store::db(&state.data_dir).kv_get("api_pool");
                (
                    pf.wb_enabled,
                    pf.qoder_enabled,
                    pf.trae_enabled,
                    true,
                    true,
                    pf.buddy_ai_enabled,
                    true,
                    pf.qoder_flash_free_rate,
                    pf.codearts_enabled,
                    true,
                )
            }
        }
    };
    let data_dir = state.data_dir.clone();
    let mut list = crate::api_server::unified_catalog::unified_models_ex(
        &data_dir,
        wb_enabled,
        trae_ok,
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
    list
}

/// 读取全局模型白名单（canonical 归一列表；空 = 不限，issue #26）
#[tauri::command]
pub fn model_whitelist_get(state: State<'_, AppState>) -> Vec<String> {
    crate::api_server::unified_catalog::load_whitelist(&state.data_dir)
}

/// 保存全局模型白名单（canonical 归一 + 去空 + 去重；空列表 = 不限）；
/// 返回归一后的生效值（前端展示以返回值为准）
#[tauri::command]
pub fn model_whitelist_set(
    state: State<'_, AppState>,
    models: Vec<String>,
) -> Result<Vec<String>, String> {
    crate::api_server::unified_catalog::save_whitelist(&state.data_dir, &models)
}

/// 读取调度策略（规范化后视图：非法池名/空优先级已回退默认）
#[tauri::command]
pub fn dispatch_policy_get(
    state: State<'_, AppState>,
) -> crate::api_server::dispatch::DispatchPolicy {
    crate::api_server::dispatch::load_policy(&state.data_dir)
}

/// 保存调度策略；返回规范化后的生效值（前端展示以返回值为准）
#[tauri::command]
pub fn dispatch_policy_set(
    state: State<'_, AppState>,
    runtime: State<'_, Mutex<Option<ApiServerRuntime>>>,
    policy: crate::api_server::dispatch::DispatchPolicy,
) -> Result<crate::api_server::dispatch::DispatchPolicy, String> {
    crate::api_server::dispatch::save_policy(&state.data_dir, &policy)?;
    // 账号保留剩余积分（issue #91 per-pool 化）热应用：保存后仅对「未单独设置」
    // 的池即时生效全局默认值——已显式设置本池值的池不受全局保存影响（否则任何
    // 一次调度策略中心保存都会把各应用页的独立值覆盖回去）；None = 跟随全局。
    // 读侧走严格版（R1 fail-closed）：读失败跳过热应用保持池内存现值——若按
    // fail-open 折 Default（全 None），会把运行中各池显式值错误覆盖回全局值。
    //（配置锁外，与 pool_set 热应用同模式；负值由 set_reserve_credits 防御归零）
    let pool_cfg = load_pool_file_checked(&state.data_dir);
    if let Ok(pool_cfg) = pool_cfg {
        if let Some(rt) = safe_lock(&runtime).as_ref() {
            if pool_cfg.trae_reserve_credits.is_none() {
                rt.shared.pool.set_reserve_credits(policy.reserve_credits);
            }
            if pool_cfg.wb_reserve_credits.is_none() {
                rt.shared.wb_pool.set_reserve_credits(policy.reserve_credits);
            }
            if pool_cfg.qoder_reserve_credits.is_none() {
                rt.shared
                    .qoder_pool
                    .set_reserve_credits(policy.reserve_credits);
            }
            if pool_cfg.buddy_ai_reserve_credits.is_none() {
                rt.shared
                    .buddy_ai_pool
                    .set_reserve_credits(policy.reserve_credits);
            }
            if pool_cfg.codearts_reserve_credits.is_none() {
                rt.shared
                    .codearts_pool
                    .set_reserve_credits(policy.reserve_credits);
            }
        }
    }
    Ok(crate::api_server::dispatch::load_policy(&state.data_dir))
}

/// 读取网关设置（port / default_model；缺失时从 app_settings 旧字段一次性迁移）
#[tauri::command]
pub fn gateway_settings_get(
    state: State<'_, AppState>,
) -> crate::api_server::gateway_settings::GatewaySettings {
    crate::api_server::gateway_settings::load(&state.data_dir)
}

/// 网关设置保存载荷（patch 合并语义）：None 字段保留现值——监听地址/端口/默认
/// 模型仅由显式修改才变，部分载荷（旧版前端/其他入口缺字段）不会把用户已配置的
/// 非环回监听地址覆盖回 127.0.0.1（审查 G2 场景的结构化修复）
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GatewaySettingsPatch {
    pub port: Option<u16>,
    pub host: Option<String>,
    pub default_model: Option<String>,
}

/// 保存网关设置（patch 合并：读现值 → 应用 Some 字段 → 落盘；端口改动在下次
/// 启动 API 服务后生效；返回规范化后的生效值）
#[tauri::command]
pub fn gateway_settings_set(
    state: State<'_, AppState>,
    settings: GatewaySettingsPatch,
) -> Result<crate::api_server::gateway_settings::GatewaySettings, String> {
    let mut s = crate::api_server::gateway_settings::load(&state.data_dir);
    if let Some(p) = settings.port {
        s.port = p;
    }
    if let Some(h) = settings.host {
        s.host = h;
    }
    if let Some(m) = settings.default_model {
        s.default_model = m;
    }
    crate::api_server::gateway_settings::save(&state.data_dir, s)?;
    Ok(crate::api_server::gateway_settings::load(&state.data_dir))
}

// ==================== 局域网接入地址（issue #34：网关 0.0.0.0 监听展示用） ====================

/// 局域网网卡地址条目（前端展示网关接入地址：`http://{ip}:{port}/v1`）
#[derive(Debug, Clone, serde::Serialize)]
pub struct LanIfaceIp {
    /// 接口名（如「以太网」「WLAN」）
    pub name: String,
    /// IPv4 地址
    pub ip: String,
}

/// 虚拟/回环接口名黑名单（小写子串匹配）：Docker 网桥与 veth 对端、虚拟化平台
/// Host-Only/NAT 网卡（Hyper-V / WSL / VMware / VirtualBox）、TUN/TAP 代理与
/// VPN 虚拟网卡（Tailscale / ZeroTier / Clash 等）、蓝牙 PAN / 拨号虚拟适配器。
/// 中文接口名（「以太网」「WLAN」「本地连接」）与常规英文网卡名均不含关键词
fn is_virtual_iface(name: &str) -> bool {
    const BLACKLIST: &[&str] = &[
        "loopback", "docker", "br-", "veth", "virbr", "vmnet", "vethernet", "vmware",
        "virtualbox", "virtual", "hyper-v", "wsl", "bluetooth", "tailscale", "zerotier",
        "hamachi", "tap", "tun", "wintun", "clash", "sing-box", "singbox", "mihomo",
        "wireguard", "openvpn", "wan miniport", "ras async", "wi-fi direct",
    ];
    let n = name.to_lowercase();
    if BLACKLIST.iter().any(|k| n.contains(k)) {
        return true;
    }
    // Linux/macOS 回环接口名 lo / lo0 / lo1…：精确匹配（"lo" 子串会误伤
    // 「Local Area Connection」等物理网卡命名，故单独处理）
    n == "lo" || (n.starts_with("lo") && n.as_bytes()[2..].iter().all(|b| b.is_ascii_digit()))
}

/// 局域网网卡 IPv4 地址列表（多物理网卡多 IP）：
/// 仅 IPv4 单播；排除回环（127/8）、链路本地（169.254/16）、Docker/虚拟化/
/// 代理虚拟网卡（名称黑名单）；按 IP 去重、保持系统枚举顺序
#[tauri::command]
pub fn lan_iface_ips() -> Vec<LanIfaceIp> {
    lan_iface_ips_impl()
}

fn lan_iface_ips_impl() -> Vec<LanIfaceIp> {
    let mut out: Vec<LanIfaceIp> = Vec::new();
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return out;
    };
    for ifa in ifaces {
        let std::net::IpAddr::V4(v4) = ifa.ip() else { continue };
        if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
            continue;
        }
        if is_virtual_iface(&ifa.name) {
            continue;
        }
        let ip_str = v4.to_string();
        if out.iter().any(|e| e.ip == ip_str) {
            continue; // 同 IP 多接口（如桥接别名）只保留首条
        }
        out.push(LanIfaceIp { name: ifa.name, ip: ip_str });
    }
    out
}

// ==================== 自定义模型资源池（custom_models.json） ====================

/// 自定义模型列表（OpenAI 兼容上游直通；命中即直达，§custom_models）
#[tauri::command]
pub fn custom_models_list(
    state: State<'_, AppState>,
) -> Vec<crate::api_server::custom_models::CustomModel> {
    crate::api_server::custom_models::load(&state.data_dir)
}

/// 保存自定义模型（upsert：id 为空新增并生成 cm- id，存在则整条覆盖；
/// 校验 name/base_url 必填 + 名称 canonical 唯一；返回保存后的完整列表）
#[tauri::command]
pub fn custom_models_save(
    state: State<'_, AppState>,
    model: crate::api_server::custom_models::CustomModel,
) -> Result<Vec<crate::api_server::custom_models::CustomModel>, String> {
    crate::api_server::custom_models::upsert(&state.data_dir, model)
}

/// 删除自定义模型（按 id）；返回是否确有删除
#[tauri::command]
pub fn custom_models_remove(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    crate::api_server::custom_models::remove(&state.data_dir, &id)
}

/// 自定义模型连通性测试：向上游发一条最小 chat 请求（max_tokens=16），
/// 成功返回摘要、失败返回原因（保存/编辑前的前置校验入口）。
/// 阻塞 IO 放 spawn_blocking，外加 30s 总超时（覆盖连接 5s + 首字读 10s + 出字余量；
/// probe 走独立短超时 agent，不复用主路径 custom_agent 连接池——B3）。
#[tauri::command]
pub async fn custom_model_test(
    model: crate::api_server::custom_models::CustomModel,
) -> Result<String, String> {
    // 与保存侧（custom_models::upsert）完全同口径的参数预检：给出明确错误而非
    // 透传上游 4xx。base_url 必须先过 norm_base 归一（scheme 小写 + 剥默认端口
    // 443/80 + 去尾斜杠），校验镜像 upsert——否则 HTTPS://x:443/ 能保存、此处
    // 探活却被大小写敏感 starts_with 拒绝，两侧口径分裂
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

#[tauri::command]
pub fn custom_lb_status() -> Vec<CustomUpstreamCircuitStatus> {
    crate::api_server::custom_lb::circuit_snapshot()
        .into_iter()
        .map(|(id, fails, cooling_secs)| CustomUpstreamCircuitStatus { id, fails, cooling_secs })
        .collect()
}

/// Trae 模型元数据人工覆盖（L1 覆盖层，键 canonical_id；编辑后聚合视图即时生效）
#[tauri::command]
pub fn trae_model_meta_set(
    state: State<'_, AppState>,
    model: String,
    meta: crate::api_server::unified_catalog::TraeModelMeta,
) -> Result<(), String> {
    crate::api_server::unified_catalog::meta_set(&state.data_dir, &model, meta)
}

/// 读取 Trae 模型元数据人工覆盖（编辑弹框回显用；None = 无人工值，交由自动来源链）
#[tauri::command]
pub fn trae_model_meta_get(
    state: State<'_, AppState>,
    model: String,
) -> Option<crate::api_server::unified_catalog::TraeModelMeta> {
    crate::api_server::unified_catalog::load_meta(&state.data_dir)
        .remove(&crate::api_server::unified_catalog::canonical_id(&model))
}

/// 清除 Trae 模型元数据人工覆盖；返回是否存在过
#[tauri::command]
pub fn trae_model_meta_clear(state: State<'_, AppState>, model: String) -> Result<bool, String> {
    crate::api_server::unified_catalog::meta_clear(&state.data_dir, &model)
}

// ==================== 按模型长上下文（按池隔离：Trae 开关 / Qoder 数值） ====================

/// Trae 长上下文开关视图：已开启的模型（canonical_id）；未列出 = 跟随上游
#[derive(Debug, Clone, serde::Serialize)]
pub struct TraeLongContextView {
    pub enabled: Vec<String>,
}

#[tauri::command]
pub fn trae_long_context_list(state: State<'_, AppState>) -> TraeLongContextView {
    TraeLongContextView {
        enabled: crate::api_server::context_window::trae_list(&state.data_dir)
            .into_iter()
            .collect(),
    }
}

/// 开启/关闭单模型长上下文（仅 Trae 池）；支持表外模型拒绝开启。返回生效状态
#[tauri::command]
pub fn trae_long_context_set(
    state: State<'_, AppState>,
    model: String,
    enabled: bool,
) -> Result<bool, String> {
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

#[tauri::command]
pub fn qoder_context_length_list(state: State<'_, AppState>) -> QoderContextLengthView {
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
#[tauri::command]
pub fn qoder_context_length_set(
    state: State<'_, AppState>,
    model: String,
    tokens: Option<u64>,
) -> Result<Option<u64>, String> {
    crate::api_server::context_window::qoder_set(&state.data_dir, &model, tokens)
}

// ==================== 单元测试：pool_set 合并语义（调度策略收口） ====================

#[cfg(test)]
mod legacy_migration_tests {
    use super::load_pool_file_with_legacy_migration;

    #[test]
    fn buddy_inherits_legacy_shared_values() {
        // 旧格式文件（只有旧共用字段，无 per-pool 新字段）：Buddy 沿用旧共享值，
        // Trae/Qoder 池不沿用、直接落 serde default（并发 1 / 池粘性 300s / 会话粘性 1800s）
        let raw = r#"{
            "enabled_uids": ["u1"],
            "strategy": "weighted",
            "account_concurrency_limit": 4,
            "pool_sticky_ttl_secs": 900
        }"#;
        let pf = load_pool_file_with_legacy_migration(Some(raw.into()));
        assert_eq!(pf.wb_account_concurrency_limit, 4);
        assert_eq!(pf.wb_pool_sticky_ttl_secs, 900);
        assert_eq!(pf.trae_account_concurrency_limit, 1);
        assert_eq!(pf.trae_pool_sticky_ttl_secs, 300);
        assert_eq!(pf.trae_sticky_ttl_secs, 1800);
        assert_eq!(pf.qoder_account_concurrency_limit, 1);
        assert_eq!(pf.qoder_pool_sticky_ttl_secs, 300);
        assert_eq!(pf.qoder_sticky_ttl_secs, 1800);
    }

    #[test]
    fn explicit_wb_fields_win_over_legacy() {
        // 新格式文件（Buddy 新字段已存在）：旧共用字段即使残留也不回填
        let raw = r#"{
            "account_concurrency_limit": 4,
            "pool_sticky_ttl_secs": 900,
            "wb_account_concurrency_limit": 2,
            "wb_pool_sticky_ttl_secs": 620
        }"#;
        let pf = load_pool_file_with_legacy_migration(Some(raw.into()));
        assert_eq!(pf.wb_account_concurrency_limit, 2);
        assert_eq!(pf.wb_pool_sticky_ttl_secs, 620);
    }

    #[test]
    fn missing_or_invalid_raw_falls_back_to_default() {
        // 无记录 / 非法 JSON：全默认（与 kv_get 回退语义一致）
        let pf = load_pool_file_with_legacy_migration(None);
        assert_eq!(pf.wb_account_concurrency_limit, 1);
        assert_eq!(pf.wb_pool_sticky_ttl_secs, 300);
        let bad = load_pool_file_with_legacy_migration(Some("not-json".into()));
        assert_eq!(bad.wb_account_concurrency_limit, 1);
        assert_eq!(bad.wb_pool_sticky_ttl_secs, 300);
    }

    #[test]
    fn legacy_value_overflow_clamped_to_u32_max() {
        // 旧并发值超出 u32 范围：钳制为 u32::MAX（防 as 转换静默截断）
        let raw = r#"{ "account_concurrency_limit": 99999999999 }"#;
        let pf = load_pool_file_with_legacy_migration(Some(raw.into()));
        assert_eq!(pf.wb_account_concurrency_limit, u32::MAX);
    }

    #[test]
    fn pseudo_ttft_fallback_defaults_to_10_when_missing() {
        // issue #213 P3-3：旧版 api_pool.json 缺该字段 → serde default 10（0 =
        // 显式关闭降级，不得因缺字段静默关闭）；None（无记录）同样全默认
        let raw = r#"{ "wb_enabled": true }"#;
        let pf = load_pool_file_with_legacy_migration(Some(raw.into()));
        assert_eq!(pf.pseudo_ttft_fallback_secs, 10);
        let none = load_pool_file_with_legacy_migration(None);
        assert_eq!(none.pseudo_ttft_fallback_secs, 10);
        let bad = load_pool_file_with_legacy_migration(Some("not-json".into()));
        assert_eq!(bad.pseudo_ttft_fallback_secs, 10);
    }

    #[test]
    fn checked_reader_preserves_legacy_shared_values() {
        // 第4轮审查 H1 回归：严格版生产读取必须保留 Buddy 旧共享值回填——严格化
        // 改造曾把回填逻辑随宽松版一起从生产读取面移除，存量旧键行解析成功但 wb
        // 新字段缺失（serde 静默忽略未知旧键），读取恒落 default，下次 pool_set
        // 整键写回即把默认值固化落盘、原配置不可恢复
        let dir = std::env::temp_dir().join(format!(
            "twa_pool_checked_legacy_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let raw = r#"{
            "enabled_uids": ["u1"],
            "strategy": "weighted",
            "account_concurrency_limit": 4,
            "pool_sticky_ttl_secs": 900
        }"#;
        crate::store::db(&dir).kv_set_raw("api_pool", raw).unwrap();
        let pf = super::load_pool_file_checked(&dir).expect("合法存量行（含仅旧键）不得 Err");
        assert_eq!(pf.wb_account_concurrency_limit, 4);
        assert_eq!(pf.wb_pool_sticky_ttl_secs, 900);
        // Trae/Qoder 池不沿用旧共享值（per-pool 拆分既定语义）
        assert_eq!(pf.trae_account_concurrency_limit, 1);
        assert_eq!(pf.trae_pool_sticky_ttl_secs, 300);
        // 损坏行仍 Err（fail-closed 不回归）
        crate::store::db(&dir).kv_set_raw("api_pool", "not-json").unwrap();
        assert!(super::load_pool_file_checked(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod pool_merge_tests {
    use super::merge_pool_set;
    use crate::models::ApiPoolFile;

    /// 模拟已存在的 api_pool.json（各字段均非默认值，验证"保留"是否生效）
    fn existing() -> ApiPoolFile {
        ApiPoolFile {
            trae_enabled: true,
            enabled_uids: vec!["u1".into()],
            strategy: "weighted".into(),
            wb_strategy: "p2c".into(),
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
            qoder_hedge_threshold_ms: 4000,
            qoder_sticky_enabled: true,
            qoder_flash_free_rate: true,
            qoder_account_concurrency_limit: 3,
            qoder_pool_sticky_ttl_secs: 900,
            qoder_sticky_ttl_secs: 3600,
            qoder_strategy: "p2c".into(),
            qoder_enabled_uids: vec!["qd-1".into()],
            qoder_group_ids: Vec::new(),
            trae_tag_ids: Vec::new(),
            wb_tag_ids: Vec::new(),
            qoder_tag_ids: Vec::new(),
            buddy_ai_enabled: false,
            buddy_ai_sticky_enabled: true,
            buddy_ai_pool_sticky_ttl_secs: 300,
            buddy_ai_account_concurrency_limit: 1,
            buddy_ai_sticky_ttl_secs: 1800,
            buddy_ai_hedge_threshold_ms: 8000,
            buddy_ai_group_ids: Vec::new(),
            buddy_ai_tag_ids: Vec::new(),
            buddy_ai_strategy: "credit_first".into(),
            wb_pseudo_stream: true,
            buddy_ai_pseudo_stream: true,
            trae_pseudo_stream: true,
            pseudo_keepalive_secs: 7,
            wb_retry_budget: 3,
            buddy_ai_retry_budget: 4,
            pseudo_ttft_fallback_secs: 12,
            codearts_enabled: false,
            codearts_strategy: String::new(),
            codearts_enabled_uids: Vec::new(),
            codearts_group_ids: Vec::new(),
            codearts_tag_ids: Vec::new(),
            codearts_hedge_threshold_ms: 8000,
            codearts_sticky_enabled: false,
            codearts_account_concurrency_limit: 1,
            codearts_pool_sticky_ttl_secs: 300,
            codearts_sticky_ttl_secs: 1800,
            // issue #91 per-pool 化：各池显式保留积分阈值（非默认值，验证保留语义）
            trae_reserve_credits: Some(30.0),
            wb_reserve_credits: Some(40.0),
            qoder_reserve_credits: None,
            buddy_ai_reserve_credits: Some(60.0),
            codearts_reserve_credits: None,
        }
    }

    #[test]
    fn none_fields_preserve_existing() {
        // 只改成员（uids 必传覆盖），其余未传 → 全部保留原值（含 F-76/F-77 新参数）
        let m = merge_pool_set(
            &existing(),
            vec!["u2".into()],
            None, None, None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None,
            // buddy-ai 粘性开关 + 池粘性 TTL 未传 → 保留原值
            None, None,
            // Qwen3.8-Flash 免费活动覆盖未传 → 保留原值
            None,
            // 各池保留积分阈值未传 → 保留原值（issue #91 per-pool 化）
            None, None, None, None, None,
        );
        assert_eq!(m.enabled_uids, vec!["u2".to_string()]);
        assert!(m.buddy_ai_sticky_enabled, "未传应保留原值");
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
        assert_eq!(m.trae_account_concurrency_limit, 2);
        assert_eq!(m.trae_pool_sticky_ttl_secs, 600);
        assert_eq!(m.trae_sticky_ttl_secs, 2400);
        assert_eq!(m.trae_hedge_threshold_ms, 5000);
        assert_eq!(m.wb_sticky_ttl_secs, 3600);
        // per-pool 三参数未传 → 各自保留原值
        assert_eq!(m.wb_account_concurrency_limit, 2);
        assert_eq!(m.wb_pool_sticky_ttl_secs, 620);
        assert_eq!(m.qoder_account_concurrency_limit, 3);
        assert_eq!(m.qoder_pool_sticky_ttl_secs, 900);
        assert_eq!(m.qoder_sticky_ttl_secs, 3600);
        // Qoder 开关未传 → 保留原值（p3-3）；Qoder v2 参数未传 → 保留原值；
        // Trae 开关未传 → 保留原值（默认开）
        assert!(m.qoder_enabled);
        assert_eq!(m.qoder_hedge_threshold_ms, 4000);
        assert!(m.qoder_sticky_enabled);
        assert!(m.trae_enabled);
        // buddy-ai 池内策略未传 → 保留原值（pool_set 在 merge 后追加应用，本函数恒保留）
        assert_eq!(m.buddy_ai_strategy, "credit_first");
        // issue #213：伪流式/重试预算/keep-alive 未传 → 原样保留（merge 不消费）
        assert!(m.wb_pseudo_stream);
        assert!(m.buddy_ai_pseudo_stream);
        assert!(m.trae_pseudo_stream);
        assert_eq!(m.pseudo_keepalive_secs, 7);
        assert_eq!(m.wb_retry_budget, 3);
        assert_eq!(m.buddy_ai_retry_budget, 4);
        // issue #213 P3-3：首字降级阈值未传 → 原样保留（merge 不消费）
        assert_eq!(m.pseudo_ttft_fallback_secs, 12);
        // issue #91 per-pool 化：各池保留积分阈值未传 → 原样保留（显式值/None 各自保真）
        assert_eq!(m.trae_reserve_credits, Some(30.0));
        assert_eq!(m.wb_reserve_credits, Some(40.0));
        assert_eq!(m.qoder_reserve_credits, None);
        assert_eq!(m.buddy_ai_reserve_credits, Some(60.0));
        assert_eq!(m.codearts_reserve_credits, None);
    }

    #[test]
    fn reserve_credits_explicit_overrides_and_none_preserves() {
        // issue #91 per-pool 化：Some 显式覆盖本池值；None 保留 existing（含 None 跟随全局）
        let m = merge_pool_set(
            &existing(),
            vec!["u1".into()],
            None, None, None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None,
            None, None,
            None,
            // trae 显式覆盖为 0（关闭过滤）；qoder None→显式 80；buddy-ai None 归位
            Some(0.0),
            None,
            Some(80.0),
            None,
            Some(15.0),
        );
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
    fn trae_save_migrates_legacy_wb_uids() {
        // 旧版共享白名单混存 wb- 条目：Trae 页保存（未传 wb_uids）时 wb- 条目
        // 从 enabled_uids 剥离并迁移进 wb_enabled_uids，Buddy 池成员不丢失
        let mut legacy = existing();
        legacy.enabled_uids = vec!["1001".into(), "wb-abc".into(), "1002".into()];
        legacy.wb_enabled_uids = Vec::new();
        let m = merge_pool_set(
            &legacy,
            vec!["1001".into(), "wb-abc".into(), "1002".into(), "wb-def".into()],
            None, None, None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None,
            None, None,
            // Qwen3.8-Flash 免费活动覆盖未传 → 保留原值
            None,
            None, None, None, None, None,
        );
        // Trae 白名单剥离 wb- 条目
        assert_eq!(m.enabled_uids, vec!["1001".to_string(), "1002".to_string()]);
        // 仅 existing 混存的 wb- 条目迁移进 WB 白名单；传入名单中的未知 wb- 条目
        // （wb-def，非本次迁移来源）不并入，随剥离丢弃（白名单隔离语义）
        assert_eq!(m.wb_enabled_uids, vec!["wb-abc".to_string()]);
    }

    // ── merge_pool_expire_times（issue #28：调度到期 = 通用口径）────────────

    use super::merge_pool_expire_times;
    use crate::models::RemainingCreditsFile;

    #[test]
    fn merge_expires_prefers_general_table() {
        // 新旧两表同账号并存 → 通用口径胜出（Work 包污染的混合值不参与）
        let mut rc = RemainingCreditsFile::default();
        rc.expire_times.insert("u1".into(), 1000);
        rc.general.insert("u1".into(), 90.0);
        rc.general_expire_times.insert("u1".into(), 2000);
        let got = merge_pool_expire_times(&rc);
        assert_eq!(got.get("u1"), Some(&2000));
    }

    #[test]
    fn merge_expires_legacy_fallback_without_general_cache() {
        // 老缓存账号（通用剩余表未覆盖，升级前未刷新过）→ 回退混合口径保底
        let mut rc = RemainingCreditsFile::default();
        rc.expire_times.insert("legacy".into(), 1000);
        let got = merge_pool_expire_times(&rc);
        assert_eq!(got.get("legacy"), Some(&1000));
    }

    #[test]
    fn merge_expires_no_fallback_when_refreshed_without_general_expiry() {
        // 已刷新（general 有键）但通用包均长期有效/耗尽（general_expire_times 无键）
        // → 不回退，混合口径里的 Work 包到期不得泄漏进调度
        let mut rc = RemainingCreditsFile::default();
        rc.expire_times.insert("u1".into(), 1000);
        rc.general.insert("u1".into(), 0.0);
        let got = merge_pool_expire_times(&rc);
        assert!(got.get("u1").is_none());
    }

    #[test]
    fn merge_expires_end_to_end_after_persistence_roundtrip() {
        // issue #75 验收链路：刷新任务写 general_expire_times → 持久化 →
        // 重启后 load 恢复 → merge 命中调度口径（Work 包混合口径不泄漏）。
        // 持久化层断链回归测试：save/load 列名或字段不一致时此处必失败。
        let dir = std::env::temp_dir().join(format!("twa_merge_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let s = crate::store::db(&dir);
            let mut rc = RemainingCreditsFile::default();
            rc.general.insert("u1".into(), 90.0);
            rc.expire_times.insert("u1".into(), 1000);
            rc.general_expire_times.insert("u1".into(), 2000);
            crate::store::docs::remaining_credits_save(&s, &rc).unwrap();
        }
        let got = {
            let s = crate::store::db(&dir);
            let rc = crate::store::docs::remaining_credits_load(&s);
            merge_pool_expire_times(&rc)
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.get("u1"), Some(&2000));
    }

    #[test]
    fn explicit_wb_uids_override() {
        // Buddy 页勾选保存：显式传 wb_uids → 覆盖（不再走旧数据迁移）
        let mut legacy = existing();
        legacy.enabled_uids = vec!["u1".into(), "wb-old".into()];
        let m = merge_pool_set(
            &legacy,
            vec!["u1".into()],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            // per-pool 三参数 + 对冲阈值（trae_sticky / trae 对冲 / wb 并发 /
            // wb 池粘性 / qoder 并发 / qoder 池粘性 / qoder 会话粘性）未传 → 保留原值
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(vec!["wb-new".into()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            // buddy-ai 粘性开关 + 池粘性 TTL 未传 → 保留原值
            None,
            None,
            // Qwen3.8-Flash 免费活动覆盖未传 → 保留原值
            None,
            None, None, None, None, None,
        );
        assert_eq!(m.wb_enabled_uids, vec!["wb-new".to_string()]);
        assert_eq!(m.enabled_uids, vec!["u1".to_string()]);
    }

    #[test]
    fn effective_wb_uids_priority() {
        use super::effective_wb_uids;
        use crate::api_server::pool::WbSyncAccount;
        let acc = |uid: &str| WbSyncAccount {
            uid: uid.into(),
            name: String::new(),
            token: "t".into(),
            domain: String::new(),
            enterprise_id: String::new(),
            global_region: false,
            proxy_url: None,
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
    fn effective_qoder_uids_failopen_and_explicit() {
        // Qoder 池白名单生效语义（与 effective_wb_uids 同构）：空 = fail-open 全量，
        // 显式白名单优先（交集过滤由 sync_from_qoder 完成）
        use super::effective_qoder_uids;
        let mut pf = ApiPoolFile::default();
        let ids = vec!["qd-1".to_string(), "qd-2".to_string()];
        assert_eq!(effective_qoder_uids(&pf, &ids), ids);
        pf.qoder_enabled_uids = vec!["qd-2".into()];
        assert_eq!(effective_qoder_uids(&pf, &ids), vec!["qd-2".to_string()]);
    }

    #[test]
    fn some_fields_override_and_empty_string_is_legal_value() {
        // 显式空串 = "跟随默认"合法值（区别于 None 未传）；显式空数组 = 清空分组
        let m = merge_pool_set(
            &existing(),
            vec![],
            Some("p2c".into()),
            Some("".into()),
            Some(vec![]),
            // wb_group_ids 显式覆盖
            Some(vec!["wg2".into()]),
            Some(false),
            Some(false),
            Some(true),
            Some(true),
            Some(false),
            Some(3000),
            Some(0),
            Some(60),
            Some(120),
            // per-pool 三参数显式传入 → 覆盖（trae 显式粘性 / wb 并发 / wb 池粘性 /
            // qoder 并发 / qoder 池粘性 / qoder 会话粘性）；trae 对冲阈值未传 → 保留
            Some(90),
            None,
            Some(2),
            Some(240),
            Some(3),
            Some(360),
            Some(2400),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            // buddy-ai 粘性开关 + 池粘性 TTL 未传 → 保留原值
            None,
            None,
            // Qwen3.8-Flash 免费活动覆盖未传 → 保留原值
            None,
            // 各池保留积分阈值：显式传入 → 覆盖；未传 → 保留原值（issue #91 per-pool 化）
            Some(10.0),
            None,
            None,
            None,
            None,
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
        // per-pool 三参数显式传入 → 覆盖；trae 对冲阈值未传 → 保留原值
        assert_eq!(m.trae_sticky_ttl_secs, 90);
        assert_eq!(m.trae_hedge_threshold_ms, 5000);
        assert_eq!(m.wb_account_concurrency_limit, 2);
        assert_eq!(m.wb_pool_sticky_ttl_secs, 240);
        assert_eq!(m.qoder_account_concurrency_limit, 3);
        assert_eq!(m.qoder_pool_sticky_ttl_secs, 360);
        assert_eq!(m.qoder_sticky_ttl_secs, 2400);
    }

    #[test]
    fn strategy_only_caller_does_not_touch_wb_and_flags() {
        // Trae 资源调度页收口后只保存成员/分组：不传 strategy/wb_strategy/开关组 → 均保留
        let m = merge_pool_set(
            &existing(),
            vec!["u1".into(), "u3".into()],
            None, None, Some(vec!["g2".into()]), None, None, None, None,
            None, None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None, None, None, None,
            None, None,
            None,
            None, None, None, None, None,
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
        let m = merge_pool_set(
            &ApiPoolFile::default(),
            vec!["u1".into()],
            None, None, None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None,
            None, None,
            // Qwen3.8-Flash 免费活动覆盖未传 → 保留原值
            None,
            None, None, None, None, None,
        );
        assert_eq!(m.strategy, "");
        assert_eq!(m.wb_strategy, "");
        assert!(m.group_ids.is_empty());
        assert!(!m.wb_enabled);
        assert!(!m.wb_longctx_downgrade);
        assert_eq!(m.wb_hedge_threshold_ms, 8000);
        assert_eq!(m.trae_account_concurrency_limit, 1);
        assert_eq!(m.trae_pool_sticky_ttl_secs, 300);
        assert_eq!(m.wb_sticky_ttl_secs, 1800);
        // per-pool 三参数 serde default：三池并发 1 / 池粘性 300s / 显式粘性 1800s
        assert_eq!(m.trae_sticky_ttl_secs, 1800);
        assert_eq!(m.trae_hedge_threshold_ms, 8000);
        assert_eq!(m.wb_account_concurrency_limit, 1);
        assert_eq!(m.wb_pool_sticky_ttl_secs, 300);
        assert_eq!(m.qoder_account_concurrency_limit, 1);
        assert_eq!(m.qoder_pool_sticky_ttl_secs, 300);
        assert_eq!(m.qoder_sticky_ttl_secs, 1800);
        // Trae 开关 serde default = true（主池缺省恒可用）
        assert!(m.trae_enabled);
    }
}

// ==================== 单元测试：局域网网卡地址过滤（issue #34） ====================

#[cfg(test)]
mod lan_iface_tests {
    use super::{is_virtual_iface, lan_iface_ips_impl};

    /// 黑名单命中：Docker / 虚拟化平台 / 代理 TUN / 回环 / 蓝牙 PAN / 拨号
    #[test]
    fn virtual_iface_blacklist() {
        assert!(is_virtual_iface("Loopback Pseudo-Interface 1"));
        assert!(is_virtual_iface("lo0"));
        assert!(is_virtual_iface("docker0"));
        assert!(is_virtual_iface("br-3f9a2b1c"));
        assert!(is_virtual_iface("veth9a2b1c0"));
        assert!(is_virtual_iface("virbr0"));
        assert!(is_virtual_iface("vEthernet (Default Switch)"));
        assert!(is_virtual_iface("vEthernet (WSL)"));
        assert!(is_virtual_iface("VMware Network Adapter VMnet1"));
        assert!(is_virtual_iface("VirtualBox Host-Only Network"));
        assert!(is_virtual_iface("TAP-Windows Adapter V9"));
        assert!(is_virtual_iface("Wintun Userspace Tunnel"));
        assert!(is_virtual_iface("Tailscale"));
        assert!(is_virtual_iface("ZeroTier One [Ethernet]"));
        assert!(is_virtual_iface("Clash"));
        assert!(is_virtual_iface("Mihomo"));
        assert!(is_virtual_iface("WireGuard Tunnel"));
        assert!(is_virtual_iface("Bluetooth Device (Personal Area Network)"));
        assert!(is_virtual_iface("WAN Miniport (IP)"));
        assert!(is_virtual_iface("Microsoft Wi-Fi Direct Virtual Adapter"));
    }

    /// 物理网卡（中英文常见命名）不误伤
    #[test]
    fn physical_iface_not_blocked() {
        assert!(!is_virtual_iface("以太网"));
        assert!(!is_virtual_iface("本地连接"));
        assert!(!is_virtual_iface("Ethernet"));
        assert!(!is_virtual_iface("Ethernet 2"));
        assert!(!is_virtual_iface("WLAN"));
        assert!(!is_virtual_iface("Wi-Fi"));
        assert!(!is_virtual_iface("Intel(R) Wi-Fi 6 AX201 160MHz"));
        assert!(!is_virtual_iface("Realtek Gaming 2.5GbE Family Controller"));
    }

    /// 真机冒烟：不 panic；结果无回环/链路本地/IPv6，无虚拟网卡名，按 IP 去重
    #[test]
    fn lan_iface_ips_smoke() {
        let ips = lan_iface_ips_impl();
        for (i, e) in ips.iter().enumerate() {
            assert!(!e.ip.starts_with("127."), "回环泄漏: {}", e.ip);
            assert!(!e.ip.starts_with("169.254."), "链路本地泄漏: {}", e.ip);
            assert!(!e.ip.contains(':'), "混入 IPv6: {}", e.ip);
            assert!(!is_virtual_iface(&e.name), "虚拟网卡泄漏: {}", e.name);
            assert!(!ips[..i].iter().any(|p| p.ip == e.ip), "重复 IP: {}", e.ip);
        }
    }
}
