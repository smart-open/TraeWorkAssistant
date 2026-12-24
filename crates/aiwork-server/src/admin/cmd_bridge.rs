//! T5 命令桥：`POST /api/cmd/{command}` → aiwork-core 命令函数白名单分发。
//!
//! 参数约定沿用 tauri invoke：body 为 JSON 对象，按原命令参数名为键取字段
//! （无参命令 body 可为 `{}`）；core 函数多为 ureq/IO 阻塞调用，
//! handler 统一 `spawn_blocking` 包裹，避免卡住异步运行时。
//!
//! 响应契约：
//! - 成功            → 200 `{"ok":true,"data":<返回值>}`
//! - core 返回 Err   → 500 `{"ok":false,"error":<e>}`
//! - 未注册命令      → 404 `{"ok":false,"error":"未知命令: <name>"}`
//! - 参数解析失败    → 500 `{"ok":false,"error":"参数错误: ..."}`

use std::sync::Arc;

use aiwork_core::commands::{
    accounts, api_server as api_server_cmd, checkin as checkin_cmd, codearts, misc, oauth, qoder,
    shared_groups, tags, usage_history, wb_config, workbuddy,
};
use aiwork_core::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Value};

use super::{json_response, AdminState};

/// 未注册命令错误前缀（handler 据此把 dispatch 的 Err 映射为 404）
const UNKNOWN_PREFIX: &str = "未知命令: ";

/// POST /api/cmd/:command 入口：解析 body → spawn_blocking 分发 → 契约响应
pub(super) async fn cmd_handler(
    State(admin): State<Arc<AdminState>>,
    Path(command): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    // tauri invoke 约定：参数为 JSON 对象；空 body 视为 {}
    let args: Value = if body.is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"ok": false, "error": format!("参数错误: {e}")}),
                )
            }
        }
    };
    // core 函数多为阻塞 IO：放阻塞线程池执行（闭包内不 await）
    let result = tokio::task::spawn_blocking(move || dispatch(&admin, &command, args)).await;
    match result {
        Ok(Ok(data)) => json_response(StatusCode::OK, json!({"ok": true, "data": data})),
        Ok(Err(e)) => {
            if e.starts_with(UNKNOWN_PREFIX) {
                json_response(StatusCode::NOT_FOUND, json!({"ok": false, "error": e}))
            } else {
                json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"ok": false, "error": e}))
            }
        }
        // 工作线程 panic 等异常
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok": false, "error": format!("命令任务执行失败: {e}")}),
        ),
    }
}

/// 必填参数：按原 tauri 参数名取字段，缺失/类型不符 → "参数错误: ..."
fn arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    let v = args
        .get(key)
        .ok_or_else(|| format!("参数错误: 缺少必填参数 {key}"))?;
    serde_json::from_value(v.clone()).map_err(|e| format!("参数错误: {key} 解析失败: {e}"))
}

/// 可选参数：字段缺失或为 null → None；存在但类型不符 → "参数错误: ..."
fn opt_arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("参数错误: {key} 解析失败: {e}")),
    }
}

/// 返回值 → serde_json::Value（Vec/结构体/基础类型统一序列化）
fn to_json<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| format!("结果序列化失败: {e}"))
}

/// 在阻塞线程内执行 core async 函数：优先复用当前运行时 Handle
/// （spawn_blocking 闭包内可用），兜底建临时 current-thread runtime。
fn block_on_async<F: std::future::Future>(fut: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(fut),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建临时 runtime 失败")
            .block_on(fut),
    }
}

/// 命令白名单分发表：命令名 → core 函数调用。
/// 实参解析一律按 core 中真实签名（原 tauri 参数名 = rust snake_case 参数名）。
pub fn dispatch(admin: &AdminState, name: &str, args: Value) -> Result<Value, String> {
    let state: &AppState = &admin.state;
    match name {
        // ==================== accounts（账号/分组/积分） ====================
        "accounts_list" => to_json(accounts::accounts_list(state)),
        // device_binding_stats（issue #270，移植 main 007ef7bc）：设备绑定分布统计，
        // 账号页绑定超限预警横幅数据源（impl 设 pub 供本桥接层调用）
        "device_binding_stats" => to_json(oauth::device_binding_stats_impl(state)),
        "accounts_export_raw" => {
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            accounts::accounts_export_raw(state, ids).and_then(to_json)
        }
        "accounts_import" => {
            let content = arg(&args, "content")?;
            let only = opt_arg(&args, "only")?;
            accounts::accounts_import(state, content, only).and_then(to_json)
        }
        "accounts_import_preview" => {
            let content = arg(&args, "content")?;
            accounts::accounts_import_preview(state, content).and_then(to_json)
        }
        "account_add_manual" => {
            let name_ = arg(&args, "name")?;
            let jwt = arg(&args, "jwt")?;
            let group_id = opt_arg(&args, "group_id")?;
            accounts::account_add_manual(state, name_, jwt, group_id).and_then(to_json)
        }
        "account_delete" => {
            let user_id = arg(&args, "user_id")?;
            // delete_profile 未传默认 false（保守：不连带删除 profile 目录）
            let delete_profile = opt_arg(&args, "delete_profile")?.unwrap_or(false);
            accounts::account_delete(state, user_id, delete_profile).and_then(to_json)
        }
        "account_update" => {
            let user_id = arg(&args, "user_id")?;
            let name_ = opt_arg(&args, "name")?;
            let jwt = opt_arg(&args, "jwt")?;
            accounts::account_update(state, user_id, name_, jwt).and_then(to_json)
        }
        "account_get_jwt" => {
            let user_id = arg(&args, "user_id")?;
            accounts::account_get_jwt(state, user_id).and_then(to_json)
        }
        "groups_list" => to_json(accounts::groups_list(state)),
        "group_create" => {
            let name_ = arg(&args, "name")?;
            let color = arg(&args, "color")?;
            accounts::group_create(state, name_, color).and_then(to_json)
        }
        "group_update" => {
            let id = arg(&args, "id")?;
            let name_ = opt_arg(&args, "name")?;
            let color = opt_arg(&args, "color")?;
            let order = opt_arg(&args, "order")?;
            accounts::group_update(state, id, name_, color, order).and_then(to_json)
        }
        "group_delete" => {
            let id = arg(&args, "id")?;
            accounts::group_delete(state, id).and_then(to_json)
        }
        "group_move" => {
            let user_id = arg(&args, "user_id")?;
            let group_id = opt_arg(&args, "group_id")?;
            accounts::group_move(state, user_id, group_id).and_then(to_json)
        }
        "fetch_remaining_credits" => {
            let user_id = arg(&args, "user_id")?;
            accounts::fetch_remaining_credits(state, user_id).and_then(to_json)
        }
        "fetch_credit_detail" => {
            let user_id = arg(&args, "user_id")?;
            accounts::fetch_credit_detail(state, user_id).and_then(to_json)
        }
        "refresh_remaining_credits" => accounts::refresh_remaining_credits(state).and_then(to_json),
        "credits_daily_list" => to_json(accounts::credits_daily_list(state)),
        "usage_history" => {
            let fresh = opt_arg(&args, "fresh")?;
            usage_history::usage_history_fetch(state, fresh).and_then(to_json)
        }
        "usage_sessions_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let model = opt_arg(&args, "model")?;
            let user_id = opt_arg(&args, "user_id")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            usage_history::usage_sessions_query(state, start, end, model, user_id, page, page_size)
                .and_then(to_json)
        }
        "trae_expired_ents" => usage_history::trae_expired_ents(state).and_then(to_json),
        "cooldown_clear" => {
            let user_id = arg(&args, "user_id")?;
            accounts::cooldown_clear(state, user_id).and_then(to_json)
        }
        "cooldown_clear_all" => accounts::cooldown_clear_all(state).and_then(to_json),
        "refresh_jwt" => {
            let user_id = arg(&args, "user_id")?;
            let force = opt_arg(&args, "force")?;
            accounts::refresh_jwt(state, user_id, force).and_then(to_json)
        }

        // ==================== shared_groups/tags（共享分组与账号标签，D1-D3） ====================
        "shared_groups_list" => shared_groups::shared_groups_list(state).and_then(to_json),
        "shared_groups_create" => {
            let name_ = arg(&args, "name")?;
            let color = arg(&args, "color")?;
            shared_groups::shared_groups_create(state, name_, color).and_then(to_json)
        }
        "shared_groups_update" => {
            let id = arg(&args, "id")?;
            let name_ = opt_arg(&args, "name")?;
            let color = opt_arg(&args, "color")?;
            let order = opt_arg(&args, "order")?;
            shared_groups::shared_groups_update(state, id, name_, color, order).and_then(to_json)
        }
        "shared_groups_delete" => {
            let id = arg(&args, "id")?;
            shared_groups::shared_groups_delete(state, id).and_then(to_json)
        }
        "tags_list" => to_json(tags::tags_list(state)),
        "tags_create" => {
            let name_ = arg(&args, "name")?;
            let color = arg(&args, "color")?;
            tags::tags_create(state, name_, color).and_then(to_json)
        }
        "tags_update" => {
            let id = arg(&args, "id")?;
            let name_ = opt_arg(&args, "name")?;
            let color = opt_arg(&args, "color")?;
            let order = opt_arg(&args, "order")?;
            tags::tags_update(state, id, name_, color, order).and_then(to_json)
        }
        "tags_delete" => {
            let id = arg(&args, "id")?;
            tags::tags_delete(state, id).and_then(to_json)
        }
        "account_tags_set" => {
            let uid = arg(&args, "uid")?;
            let tag_ids = arg(&args, "tag_ids")?;
            tags::account_tags_set(state, uid, tag_ids).and_then(to_json)
        }
        "account_tags_map" => to_json(tags::account_tags_map(state)),

        // ==================== checkin（Trae 签到） ====================
        "checkin_start" => {
            // body 即 CheckinOpts：scope / user_ids / skip_checked_in / skip_expired
            let opts: checkin_cmd::CheckinOpts = serde_json::from_value(args.clone())
                .map_err(|e| format!("参数错误: {e}"))?;
            let events = admin.events.clone();
            let emitter: checkin_cmd::CheckinEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            checkin_cmd::start_checkin_core(admin.state.clone(), admin.guard.clone(), opts, emitter)
                .and_then(to_json)
        }
        "checkin_trends" => {
            let days = opt_arg(&args, "days")?;
            to_json(checkin_cmd::checkin_trends(state, days))
        }
        "checkin_device_conflicts" => to_json(checkin_cmd::checkin_device_conflicts(state)),

        // ==================== misc（JWT/日志/设置） ====================
        "jwt_parse" => {
            let jwt = arg(&args, "jwt")?;
            to_json(misc::jwt_parse(jwt))
        }
        "logs_query" => {
            let opts = arg(&args, "opts")?;
            to_json(misc::logs_query(state, opts))
        }
        "logs_clear" => {
            let log_type = arg(&args, "log_type")?;
            misc::logs_clear(state, log_type).and_then(to_json)
        }
        "settings_get" => to_json(misc::settings_get(state)),
        "startup_notice_take" => to_json(misc::startup_notice_take(state)),
        "settings_set" => {
            // patch = body.patch（存在时）或整个 body
            let patch = args
                .get("patch")
                .cloned()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| args.clone());
            misc::settings_set(state, patch).and_then(to_json)
        }

        // ==================== api_server（网关管理） ====================
        "pool_list" => to_json(api_server_cmd::pool_list(state)),
        // 清除某池「账号保留剩余积分」显式值，恢复跟随全局（issue #91 per-pool 化）
        "pool_reserve_reset" => {
            // 缺参显式报错（审查 L-4）：空串落进「未知资源池: 」文案可读性差
            let pool = opt_arg::<String>(&args, "pool")?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "参数错误: pool_reserve_reset 缺少 pool 参数（trae|buddy|qoder|buddy-ai|codearts）".to_string())?;
            to_json(api_server_cmd::pool_reserve_reset(state, pool))
        }
        "pool_set" => {
            let uids = opt_arg::<Vec<String>>(&args, "uids")?.unwrap_or_default();
            let strategy = opt_arg(&args, "strategy")?;
            let wb_strategy = opt_arg(&args, "wb_strategy")?;
            let group_ids = opt_arg(&args, "group_ids")?;
            let wb_group_ids = opt_arg(&args, "wb_group_ids")?;
            let wb_enabled = opt_arg(&args, "wb_enabled")?;
            let wb_default_thinking = opt_arg(&args, "wb_default_thinking")?;
            let wb_tool_exec = opt_arg(&args, "wb_tool_exec")?;
            let wb_bg_downgrade = opt_arg(&args, "wb_bg_downgrade")?;
            let wb_longctx_downgrade = opt_arg(&args, "wb_longctx_downgrade")?;
            let wb_hedge_threshold_ms = opt_arg(&args, "wb_hedge_threshold_ms")?;
            let trae_account_concurrency_limit =
                opt_arg(&args, "trae_account_concurrency_limit")?;
            let trae_pool_sticky_ttl_secs = opt_arg(&args, "trae_pool_sticky_ttl_secs")?;
            let wb_sticky_ttl_secs = opt_arg(&args, "wb_sticky_ttl_secs")?;
            let trae_sticky_ttl_secs = opt_arg(&args, "trae_sticky_ttl_secs")?;
            let trae_hedge_threshold_ms = opt_arg(&args, "trae_hedge_threshold_ms")?;
            let wb_account_concurrency_limit = opt_arg(&args, "wb_account_concurrency_limit")?;
            let wb_pool_sticky_ttl_secs = opt_arg(&args, "wb_pool_sticky_ttl_secs")?;
            let qoder_account_concurrency_limit =
                opt_arg(&args, "qoder_account_concurrency_limit")?;
            let qoder_pool_sticky_ttl_secs = opt_arg(&args, "qoder_pool_sticky_ttl_secs")?;
            let qoder_sticky_ttl_secs = opt_arg(&args, "qoder_sticky_ttl_secs")?;
            let wb_uids = opt_arg(&args, "wb_uids")?;
            let qoder_enabled = opt_arg(&args, "qoder_enabled")?;
            let qoder_hedge_threshold_ms = opt_arg(&args, "qoder_hedge_threshold_ms")?;
            let qoder_sticky_enabled = opt_arg(&args, "qoder_sticky_enabled")?;
            let qoder_flash_free_rate = opt_arg(&args, "qoder_flash_free_rate")?;
            let qoder_uids = opt_arg(&args, "qoder_uids")?;
            let qoder_group_ids = opt_arg(&args, "qoder_group_ids")?;
            let qoder_strategy = opt_arg(&args, "qoder_strategy")?;
            let trae_enabled = opt_arg(&args, "trae_enabled")?;
            let buddy_ai_enabled = opt_arg(&args, "buddy_ai_enabled")?;
            let buddy_ai_sticky_enabled = opt_arg(&args, "buddy_ai_sticky_enabled")?;
            let buddy_ai_pool_sticky_ttl_secs =
                opt_arg(&args, "buddy_ai_pool_sticky_ttl_secs")?;
            let buddy_ai_account_concurrency_limit =
                opt_arg(&args, "buddy_ai_account_concurrency_limit")?;
            let buddy_ai_sticky_ttl_secs = opt_arg(&args, "buddy_ai_sticky_ttl_secs")?;
            let buddy_ai_hedge_threshold_ms = opt_arg(&args, "buddy_ai_hedge_threshold_ms")?;
            let buddy_ai_group_ids = opt_arg(&args, "buddy_ai_group_ids")?;
            let buddy_ai_tag_ids = opt_arg(&args, "buddy_ai_tag_ids")?;
            let buddy_ai_strategy = opt_arg(&args, "buddy_ai_strategy")?;
            let trae_tag_ids = opt_arg(&args, "trae_tag_ids")?;
            let wb_tag_ids = opt_arg(&args, "wb_tag_ids")?;
            let qoder_tag_ids = opt_arg(&args, "qoder_tag_ids")?;
            let codearts_enabled = opt_arg(&args, "codearts_enabled")?;
            let codearts_strategy = opt_arg(&args, "codearts_strategy")?;
            let codearts_uids = opt_arg(&args, "codearts_uids")?;
            let codearts_group_ids = opt_arg(&args, "codearts_group_ids")?;
            let codearts_tag_ids = opt_arg(&args, "codearts_tag_ids")?;
            let codearts_account_concurrency_limit =
                opt_arg(&args, "codearts_account_concurrency_limit")?;
            let codearts_pool_sticky_ttl_secs =
                opt_arg(&args, "codearts_pool_sticky_ttl_secs")?;
            let codearts_sticky_ttl_secs = opt_arg(&args, "codearts_sticky_ttl_secs")?;
            let codearts_hedge_threshold_ms = opt_arg(&args, "codearts_hedge_threshold_ms")?;
            let codearts_sticky_enabled = opt_arg(&args, "codearts_sticky_enabled")?;
            // 各池账号保留剩余积分阈值（issue #91 per-pool 化）；None = 保留原值
            let trae_reserve_credits = opt_arg(&args, "trae_reserve_credits")?;
            let wb_reserve_credits = opt_arg(&args, "wb_reserve_credits")?;
            let qoder_reserve_credits = opt_arg(&args, "qoder_reserve_credits")?;
            let buddy_ai_reserve_credits = opt_arg(&args, "buddy_ai_reserve_credits")?;
            let codearts_reserve_credits = opt_arg(&args, "codearts_reserve_credits")?;
            api_server_cmd::pool_set(
                state,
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
                buddy_ai_enabled,
                buddy_ai_sticky_enabled,
                buddy_ai_pool_sticky_ttl_secs,
                buddy_ai_account_concurrency_limit,
                buddy_ai_sticky_ttl_secs,
                buddy_ai_hedge_threshold_ms,
                buddy_ai_group_ids,
                buddy_ai_tag_ids,
                buddy_ai_strategy,
                trae_tag_ids,
                wb_tag_ids,
                qoder_tag_ids,
                codearts_enabled,
                codearts_strategy,
                codearts_uids,
                codearts_group_ids,
                codearts_tag_ids,
                codearts_account_concurrency_limit,
                codearts_pool_sticky_ttl_secs,
                codearts_sticky_ttl_secs,
                codearts_hedge_threshold_ms,
                codearts_sticky_enabled,
                trae_reserve_credits,
                wb_reserve_credits,
                qoder_reserve_credits,
                buddy_ai_reserve_credits,
                codearts_reserve_credits,
            )
            .and_then(to_json)
        }
        "pool_status" => to_json(api_server_cmd::pool_status()),
        "wb_pool_status" => to_json(api_server_cmd::wb_pool_status()),
        "wb_pool_diagnose" => to_json(api_server_cmd::wb_pool_diagnose()),
        "wb_pool_reenable" => {
            let uid = arg::<String>(&args, "uid")?;
            api_server_cmd::wb_pool_reenable(uid)
                .map(|ok| serde_json::json!(ok))
                .and_then(to_json)
        }
        "qoder_pool_status" => to_json(api_server_cmd::qoder_pool_status()),
        "buddy_ai_pool_status" => to_json(api_server_cmd::buddy_ai_pool_status()),
        "codearts_pool_status" => to_json(api_server_cmd::codearts_pool_status()),
        // 模型级冷却快照（issue #289，资源总览可观测）：冷却中的模型、剩余秒数、
        // 成因（queued 上游排队限流 / server 上游 5xx / timeout 首字超时）与最近
        // 探测时刻。进程级内存态，重启清零；无冷却返回 []
        "api_server_model_cooldowns" => {
            to_json(api_server_cmd::api_server_model_cooldowns())
        }
        // CodeArts 模型目录同步（阶段2；同步调用，返回入目录模型数）
        "codearts_catalog_sync" => {
            api_server_cmd::codearts_catalog_sync(state).and_then(to_json)
        }
        // 池级指纹清洗开关（issue #158 P1-4，移植 main@be198af）
        "sanitize_switches_get" => api_server_cmd::sanitize_switches_get().and_then(to_json),
        "sanitize_switch_set" => {
            let pool = arg::<String>(&args, "pool")?;
            let enabled = arg(&args, "enabled")?;
            api_server_cmd::sanitize_switch_set(&pool, enabled).and_then(to_json)
        }
        // 伪流式开关 / 换号重试预算 / keep-alive 间隔（issue #213 S7，移植 main 6f8a8cb）；
        // docker 适配：网关可能未运行，带 state 以便未运行时走 load_pool_file 回读/仅持久化
        "pseudo_stream_switches_get" => {
            api_server_cmd::pseudo_stream_switches_get(state).and_then(to_json)
        }
        "pseudo_stream_switch_set" => {
            let pool = arg::<String>(&args, "pool")?;
            let enabled = arg(&args, "enabled")?;
            api_server_cmd::pseudo_stream_switch_set(state, &pool, enabled).and_then(to_json)
        }
        "retry_budgets_get" => api_server_cmd::retry_budgets_get(state).and_then(to_json),
        "retry_budget_set" => {
            let pool = arg::<String>(&args, "pool")?;
            let value = arg::<u32>(&args, "value")?;
            api_server_cmd::retry_budget_set(state, &pool, value).and_then(to_json)
        }
        "pseudo_keepalive_get" => api_server_cmd::pseudo_keepalive_get(state).and_then(to_json),
        "pseudo_keepalive_set" => {
            let secs = arg::<u64>(&args, "secs")?;
            api_server_cmd::pseudo_keepalive_set(state, secs).and_then(to_json)
        }
        // 伪流式 TTFT 兜底秒数（移植 main：运行中改内存+持久化、未运行仅持久化/回读）
        "pseudo_ttft_fallback_get" => {
            api_server_cmd::pseudo_ttft_fallback_get(state).and_then(to_json)
        }
        "pseudo_ttft_fallback_set" => {
            let secs = arg::<u64>(&args, "secs")?;
            api_server_cmd::pseudo_ttft_fallback_set(state, secs).and_then(to_json)
        }
        "api_logs_list" => to_json(api_server_cmd::api_logs_list(state)),
        "api_logs_detail" => {
            let date = arg(&args, "date")?;
            to_json(api_server_cmd::api_logs_detail(state, date))
        }
        "api_logs_search" => {
            let opts = arg(&args, "opts")?;
            to_json(api_server_cmd::api_logs_search(state, opts))
        }
        "api_logs_recent" => {
            let opts = arg(&args, "opts")?;
            to_json(api_server_cmd::api_logs_recent(state, opts))
        }
        "api_debug_toggle" => api_server_cmd::api_debug_toggle().and_then(to_json),
        "api_debug_status" => to_json(api_server_cmd::api_debug_status()),
        "api_models_list" => to_json(api_server_cmd::api_models_list(state)),
        "api_models_sync" => {
            block_on_async(api_server_cmd::api_models_sync(state)).and_then(to_json)
        }
        "api_wb_catalog_sync" => {
            block_on_async(api_server_cmd::api_wb_catalog_sync(state)).and_then(to_json)
        }
        "api_qoder_catalog_sync" => {
            block_on_async(api_server_cmd::api_qoder_catalog_sync(state)).and_then(to_json)
        }
        "api_wb_catalog_list" => to_json(api_server_cmd::api_wb_catalog_list(state)),
        "api_buddy_ai_catalog_list" => to_json(api_server_cmd::api_buddy_ai_catalog_list(state)),
        "api_usage_stats" => {
            let days = opt_arg(&args, "days")?;
            to_json(api_server_cmd::api_usage_stats(state, days))
        }
        "api_wb_usage_stats" => {
            let days = opt_arg(&args, "days")?;
            to_json(api_server_cmd::api_wb_usage_stats(state, days))
        }
        "api_custom_usage_stats" => {
            let days = opt_arg(&args, "days")?;
            to_json(api_server_cmd::api_custom_usage_stats(state, days))
        }
        "api_qoder_usage_stats" => {
            let days = opt_arg(&args, "days")?;
            to_json(api_server_cmd::api_qoder_usage_stats(state, days))
        }
        "api_codearts_usage_stats" => {
            let days = opt_arg(&args, "days")?;
            to_json(api_server_cmd::api_codearts_usage_stats(state, days))
        }
        "api_buddy_ai_usage_stats" => {
            let days = opt_arg(&args, "days")?;
            to_json(api_server_cmd::api_buddy_ai_usage_stats(state, days))
        }
        "api_keys_list" => to_json(api_server_cmd::api_keys_list(state)),
        "api_keys_save" => {
            let keys = arg(&args, "keys")?;
            let auth_disabled = opt_arg(&args, "auth_disabled")?;
            api_server_cmd::api_keys_save(state, keys, auth_disabled).and_then(to_json)
        }
        "api_keys_org_preview" => {
            let keys = arg(&args, "keys")?;
            to_json(api_server_cmd::api_keys_org_preview(state, keys))
        }
        "api_unified_models" => {
            let available_only = opt_arg(&args, "available_only")?;
            api_server_cmd::api_unified_models(state, available_only).and_then(to_json)
        }
        "model_whitelist_get" => to_json(api_server_cmd::model_whitelist_get(state)),
        "model_whitelist_set" => {
            let models = arg(&args, "models")?;
            api_server_cmd::model_whitelist_set(state, models).and_then(to_json)
        }
        "dispatch_policy_get" => to_json(api_server_cmd::dispatch_policy_get(state)),
        "dispatch_policy_set" => {
            let policy = arg(&args, "policy")?;
            api_server_cmd::dispatch_policy_set(state, policy).and_then(to_json)
        }
        "gateway_settings_get" => to_json(api_server_cmd::gateway_settings_get(state)),
        "gateway_settings_set" => {
            let settings = arg(&args, "settings")?;
            api_server_cmd::gateway_settings_set(state, settings).and_then(to_json)
        }
        "custom_models_list" => to_json(api_server_cmd::custom_models_list(state)),
        "custom_models_save" => {
            let model = arg(&args, "model")?;
            api_server_cmd::custom_models_save(state, model).and_then(to_json)
        }
        "custom_models_remove" => {
            let id = arg(&args, "id")?;
            api_server_cmd::custom_models_remove(state, id).and_then(to_json)
        }
        "custom_model_test" => {
            let model = arg(&args, "model")?;
            block_on_async(api_server_cmd::custom_model_test(model)).and_then(to_json)
        }
        "custom_lb_status" => to_json(api_server_cmd::custom_lb_status()),
        "trae_model_meta_set" => {
            let model = arg(&args, "model")?;
            let meta = arg(&args, "meta")?;
            api_server_cmd::trae_model_meta_set(state, model, meta).and_then(to_json)
        }
        "trae_model_meta_get" => {
            let model = arg(&args, "model")?;
            to_json(api_server_cmd::trae_model_meta_get(state, model))
        }
        "trae_model_meta_clear" => {
            let model = arg(&args, "model")?;
            api_server_cmd::trae_model_meta_clear(state, model).and_then(to_json)
        }
        // 按模型长上下文（按池隔离；只影响请求侧，不改目录/计费）
        "trae_long_context_list" => to_json(api_server_cmd::trae_long_context_list(state)),
        "trae_long_context_set" => {
            let model = arg(&args, "model")?;
            let enabled = arg(&args, "enabled")?;
            api_server_cmd::trae_long_context_set(state, model, enabled).and_then(to_json)
        }
        "qoder_context_length_list" => to_json(api_server_cmd::qoder_context_length_list(state)),
        "qoder_context_length_set" => {
            let model = arg(&args, "model")?;
            let tokens = opt_arg(&args, "tokens")?;
            api_server_cmd::qoder_context_length_set(state, model, tokens).and_then(to_json)
        }

        // ==================== wb_config（WB 手工配置） ====================
        "wb_route_config_get" => wb_config::wb_route_config_get(state),
        "wb_route_config_set" => {
            let config = arg(&args, "config")?;
            wb_config::wb_route_config_set(state, config).and_then(to_json)
        }
        "wb_template_map_get" => {
            let tier = opt_arg(&args, "tier")?;
            wb_config::wb_template_map_get(state, tier)
        }
        "wb_template_map_set" => {
            let tier = opt_arg(&args, "tier")?;
            let map = arg(&args, "map")?;
            wb_config::wb_template_map_set(state, tier, map).and_then(to_json)
        }
        // 工具别名表（移植 main f04d495 / issue #150：kv tool_alias_map，单键不分档）
        "wb_tool_alias_map_get" => wb_config::wb_tool_alias_map_get(state),
        "wb_tool_alias_map_set" => {
            let map = arg(&args, "map")?;
            wb_config::wb_tool_alias_map_set(state, map).and_then(to_json)
        }
        // 指纹样本（issue #125 增强：一键从样本生成清洗规则）
        "fingerprint_samples_get" => {
            let v = wb_config::fingerprint_samples_get()?;
            Ok(v)
        }
        "fingerprint_samples_clear" => {
            wb_config::fingerprint_samples_clear()?;
            Ok(json!({}))
        }

        // ==================== oauth（OAuth 登录） ====================
        "oauth_get_login_url" => to_json(oauth::oauth_get_login_url(state)),
        "oauth_parse_callback" => {
            let callback_url = arg(&args, "callback_url")?;
            oauth::oauth_parse_callback(state, callback_url).and_then(to_json)
        }
        "oauth_login" => {
            let callback_url = arg(&args, "callback_url")?;
            let account_name = opt_arg(&args, "account_name")?;
            let group_id = opt_arg(&args, "group_id")?;
            let expect_uid = opt_arg(&args, "expect_uid")?;
            oauth::oauth_login(state, callback_url, account_name, group_id, expect_uid)
                .and_then(to_json)
        }

        // ==================== workbuddy（WorkBuddy 全域） ====================
        "workbuddy_accounts_list" => workbuddy::workbuddy_accounts_list(state).and_then(to_json),
        "workbuddy_account_save" => {
            let user_id = arg(&args, "user_id")?;
            let name_ = opt_arg(&args, "name")?;
            let note = opt_arg(&args, "note")?;
            let proxy_url = opt_arg(&args, "proxy_url")?;
            workbuddy::workbuddy_account_save(state, user_id, name_, note, proxy_url)
                .and_then(to_json)
        }
        "workbuddy_account_move" => {
            let user_id = arg(&args, "user_id")?;
            let group_id = opt_arg(&args, "group_id")?;
            workbuddy::workbuddy_account_move(state, user_id, group_id).and_then(to_json)
        }
        "workbuddy_groups_list" => to_json(workbuddy::workbuddy_groups_list(state)),
        "workbuddy_groups_create" => {
            let name_ = arg(&args, "name")?;
            let color = arg(&args, "color")?;
            workbuddy::workbuddy_groups_create(state, name_, color).and_then(to_json)
        }
        "workbuddy_groups_update" => {
            let id = arg(&args, "id")?;
            let name_ = opt_arg(&args, "name")?;
            let color = opt_arg(&args, "color")?;
            let order = opt_arg(&args, "order")?;
            workbuddy::workbuddy_groups_update(state, id, name_, color, order).and_then(to_json)
        }
        "workbuddy_groups_remove" => {
            let id = arg(&args, "id")?;
            workbuddy::workbuddy_groups_remove(state, id).and_then(to_json)
        }
        "workbuddy_account_remove" => {
            let user_id = arg(&args, "user_id")?;
            let delete_snapshot = opt_arg(&args, "delete_snapshot")?;
            workbuddy::workbuddy_account_remove(state, user_id, delete_snapshot).and_then(to_json)
        }
        "workbuddy_scan_auth_file" => workbuddy::workbuddy_scan_auth_file(state).and_then(to_json),
        "workbuddy_account_import_auth" => {
            let name_ = opt_arg(&args, "name")?;
            workbuddy::workbuddy_account_import_auth(state, name_).and_then(to_json)
        }
        "workbuddy_refresh_token" => {
            let user_id = arg(&args, "user_id")?;
            let force = opt_arg(&args, "force")?;
            workbuddy::workbuddy_refresh_token(state, user_id, force).and_then(to_json)
        }
        "workbuddy_checkin_start" => {
            // 真实签名 (state, opts, emit)：轮次锁 + 工作线程模式，立即返回；
            // 兼容 {"opts":{...}} 包装与 body 即 opts 两种传参
            let raw = args.get("opts").cloned().unwrap_or_else(|| args.clone());
            let opts: workbuddy::WbCheckinOpts =
                serde_json::from_value(raw).map_err(|e| format!("参数错误: {e}"))?;
            let events = admin.events.clone();
            let emit: workbuddy::WbCheckinEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            workbuddy::workbuddy_checkin_start(state, opts, emit).and_then(to_json)
        }
        "workbuddy_growth_run" => {
            let events = admin.events.clone();
            let emit: workbuddy::WbCheckinEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            workbuddy::workbuddy_growth_run(state, emit).and_then(to_json)
        }
        "workbuddy_checkin_results" => {
            let days = opt_arg(&args, "days")?;
            workbuddy::workbuddy_checkin_results(state, days).and_then(to_json)
        }
        "workbuddy_credits_fetch" => {
            let user_id = opt_arg(&args, "user_id")?;
            let fresh = opt_arg(&args, "fresh")?;
            workbuddy::workbuddy_credits_fetch(state, user_id, fresh).and_then(to_json)
        }
        "workbuddy_credits_history_list" => {
            workbuddy::workbuddy_credits_history_list(state).and_then(to_json)
        }
        "workbuddy_editions_backfill" => {
            workbuddy::workbuddy_editions_backfill(state).and_then(to_json)
        }
        "workbuddy_settings_get" => to_json(workbuddy::workbuddy_settings_get(state)),
        "workbuddy_settings_set" => {
            let patch = arg(&args, "patch")?;
            workbuddy::workbuddy_settings_set(state, patch).and_then(to_json)
        }
        "workbuddy_accounts_export" => {
            let include_credentials = opt_arg(&args, "include_credentials")?;
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            workbuddy::workbuddy_accounts_export(state, include_credentials, ids).and_then(to_json)
        }
        "workbuddy_accounts_import" => {
            let payload = arg(&args, "payload")?;
            workbuddy::workbuddy_accounts_import(state, payload).and_then(to_json)
        }
        "workbuddy_oauth_login" => {
            // 扫码全流程在后台线程执行，事件经 "wb-oauth-progress"/"wb-oauth-done" 广播
            let events = admin.events.clone();
            let emit: workbuddy::WbOauthEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            workbuddy::workbuddy_oauth_login(state, emit).and_then(to_json)
        }
        "workbuddy_usage_official" => {
            let user_id = opt_arg(&args, "user_id")?;
            let refresh = opt_arg(&args, "refresh")?;
            workbuddy::workbuddy_usage_official(state, user_id, refresh).and_then(to_json)
        }
        "workbuddy_usage_fallback" => workbuddy::workbuddy_usage_fallback(state).and_then(to_json),
        "workbuddy_credits_trend" => workbuddy::workbuddy_credits_trend(state).and_then(to_json),
        "workbuddy_usage_official_all" => {
            workbuddy::workbuddy_usage_official_all(state).and_then(to_json)
        }
        "workbuddy_sessions_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let model = opt_arg(&args, "model")?;
            let user_id = opt_arg(&args, "user_id")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            workbuddy::workbuddy_sessions_query(state, start, end, model, user_id, page, page_size)
                .and_then(to_json)
        }
        "workbuddy_activity_info" => {
            let user_id = opt_arg(&args, "user_id")?;
            let refresh = opt_arg(&args, "refresh")?;
            workbuddy::workbuddy_activity_info(state, user_id, refresh).and_then(to_json)
        }

        // ==================== buddy-ai（国际版独立池，§3.1 失败域隔离） ====================
        // 桌面专属命令不移植：buddy_ai_local_scan / buddy_ai_env_reset /
        // buddy_ai_open_data_dir / buddy_ai_token_stats——均依赖本机客户端文件
        // 系统/进程（%USERPROFILE% 数据目录、explorer），Web 版本地数据源整体下线
        "buddy_ai_oauth_login" => {
            // 扫码全流程在后台线程执行，事件经 "buddy-ai-oauth-progress"/"buddy-ai-oauth-done" 广播
            let events = admin.events.clone();
            let emit: workbuddy::WbOauthEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            workbuddy::buddy_ai_oauth_login(state, emit).and_then(to_json)
        }
        "buddy_ai_account_import_creds" => {
            let name = opt_arg(&args, "name")?;
            // 审查修复：前端未填 AT 时传 null，arg() 对 Null 直接 500「参数错误」，
            // 业务侧的「access_token 不能为空」校验永远走不到。改 opt_arg 由业务校验
            let access_token = opt_arg(&args, "access_token")?.unwrap_or_default();
            let refresh_token = opt_arg(&args, "refresh_token")?;
            let domain = opt_arg(&args, "domain")?;
            workbuddy::buddy_ai_account_import_creds(state, name, access_token, refresh_token, domain)
                .and_then(to_json)
        }
        "buddy_ai_accounts_list" => workbuddy::buddy_ai_accounts_list(state).and_then(to_json),
        "buddy_ai_account_remove" => {
            let user_id = arg(&args, "user_id")?;
            workbuddy::buddy_ai_account_remove(state, user_id).and_then(to_json)
        }
        "buddy_ai_refresh_token" => {
            let user_id = arg(&args, "user_id")?;
            workbuddy::buddy_ai_refresh_token(state, user_id).and_then(to_json)
        }
        "buddy_ai_checkin_start" => {
            // 签到轮次互斥 + 工作线程模式，立即返回；进度经 "buddy-ai-checkin-progress" NDJSON 广播
            let events = admin.events.clone();
            let emit: workbuddy::BuddyAiCheckinEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            workbuddy::buddy_ai_checkin_start(state, emit).and_then(to_json)
        }
        "buddy_ai_checkin_results" => {
            let days = opt_arg(&args, "days")?;
            workbuddy::buddy_ai_checkin_results(state, days).and_then(to_json)
        }
        "buddy_ai_account_save" => {
            let user_id = arg(&args, "user_id")?;
            let name = opt_arg(&args, "name")?;
            let note = opt_arg(&args, "note")?;
            let group_id = opt_arg(&args, "group_id")?;
            workbuddy::buddy_ai_account_save(state, user_id, name, note, group_id).and_then(to_json)
        }
        "buddy_ai_account_toggle" => {
            let user_id = arg(&args, "user_id")?;
            let disabled = arg(&args, "disabled")?;
            workbuddy::buddy_ai_account_toggle(state, user_id, disabled).and_then(to_json)
        }
        "buddy_ai_credits_fetch" => workbuddy::buddy_ai_credits_fetch(state).and_then(to_json),
        "buddy_ai_credits_history" => {
            let days = opt_arg(&args, "days")?;
            workbuddy::buddy_ai_credits_history(state, days).and_then(to_json)
        }
        "buddy_ai_accounts_export" => {
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            // 审查修复第二轮：含凭证导出走口令加密信封（对齐 qoder_accounts_export）
            let include_credentials = opt_arg(&args, "include_credentials")?;
            let password = opt_arg(&args, "password")?;
            workbuddy::buddy_ai_accounts_export(state, include_credentials, password, ids).and_then(to_json)
        }
        "buddy_ai_accounts_import" => {
            let pool_json = arg(&args, "pool_json")?;
            let password = opt_arg(&args, "password")?;
            workbuddy::buddy_ai_accounts_import(state, pool_json, password).and_then(to_json)
        }
        "buddy_ai_request_usage" => {
            let user_id = arg(&args, "user_id")?;
            let days = opt_arg(&args, "days")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            workbuddy::buddy_ai_request_usage(state, user_id, days, page, page_size).and_then(to_json)
        }
        "buddy_ai_usage_official_all" => {
            workbuddy::buddy_ai_usage_official_all(state).and_then(to_json)
        }
        "buddy_ai_sessions_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let model = opt_arg(&args, "model")?;
            let user_id = opt_arg(&args, "user_id")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            workbuddy::buddy_ai_sessions_query(state, start, end, model, user_id, page, page_size)
                .and_then(to_json)
        }
        "buddy_ai_catalog_sync" => workbuddy::buddy_ai_catalog_sync(state).and_then(to_json),

        // ==================== qoder（Qoder 全域） ====================
        "qoder_settings_get" => to_json(qoder::qoder_settings_get(state)),
        "qoder_settings_set" => {
            // QoderSettings：body.patch 存在时取 patch，否则整个 body 即设置
            let patch = args
                .get("patch")
                .cloned()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| args.clone());
            let settings: qoder::QoderSettings =
                serde_json::from_value(patch).map_err(|e| format!("参数错误: {e}"))?;
            qoder::qoder_settings_set(state, settings).and_then(to_json)
        }
        "qoder_accounts_list" => qoder::qoder_accounts_list(state).and_then(to_json),
        "qoder_account_save" => {
            let user_id = arg(&args, "user_id")?;
            let name_ = opt_arg(&args, "name")?;
            let note = opt_arg(&args, "note")?;
            qoder::qoder_account_save(state, user_id, name_, note).and_then(to_json)
        }
        "qoder_account_remove" => {
            let user_id = arg(&args, "user_id")?;
            qoder::qoder_account_remove(state, user_id).and_then(to_json)
        }
        "qoder_account_import_pat" => {
            let name_ = opt_arg(&args, "name")?;
            let pat = arg(&args, "pat")?;
            qoder::qoder_account_import_pat(state, name_, pat).and_then(to_json)
        }
        "qoder_account_refresh_token" => {
            let account_id = arg(&args, "account_id")?;
            qoder::qoder_account_refresh_token(state, account_id).and_then(to_json)
        }
        "qoder_account_move" => {
            let user_id = arg(&args, "user_id")?;
            let group_id = opt_arg(&args, "group_id")?;
            qoder::qoder_account_move(state, user_id, group_id).and_then(to_json)
        }
        "qoder_groups_list" => to_json(qoder::qoder_groups_list(state)),
        "qoder_groups_create" => {
            let name_ = arg(&args, "name")?;
            let color = arg(&args, "color")?;
            qoder::qoder_groups_create(state, name_, color).and_then(to_json)
        }
        "qoder_groups_update" => {
            let id = arg(&args, "id")?;
            let name_ = opt_arg(&args, "name")?;
            let color = opt_arg(&args, "color")?;
            let order = opt_arg(&args, "order")?;
            qoder::qoder_groups_update(state, id, name_, color, order).and_then(to_json)
        }
        "qoder_groups_remove" => {
            let id = arg(&args, "id")?;
            qoder::qoder_groups_remove(state, id).and_then(to_json)
        }
        "qoder_checkin_start" => {
            // 真实签名 (state, opts, emit)：轮次锁 + 工作线程模式，立即返回；
            // 兼容 {"opts":{...}} 包装与 body 即 opts 两种传参
            let raw = args.get("opts").cloned().unwrap_or_else(|| args.clone());
            let opts: qoder::QoderCheckinOptsDto =
                serde_json::from_value(raw).map_err(|e| format!("参数错误: {e}"))?;
            let events = admin.events.clone();
            let emit: qoder::QoderCheckinEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            qoder::qoder_checkin_start(state, opts, emit).and_then(to_json)
        }
        "qoder_checkin_results" => {
            let days = opt_arg(&args, "days")?;
            qoder::qoder_checkin_results(state, days).and_then(to_json)
        }
        "qoder_credits_fetch" => {
            let user_id = opt_arg(&args, "user_id")?;
            let fresh = opt_arg(&args, "fresh")?;
            qoder::qoder_credits_fetch(state, user_id, fresh).and_then(to_json)
        }
        "qoder_credits_history_list" => {
            qoder::qoder_credits_history_list(state).and_then(to_json)
        }
        "qoder_oauth_login" => {
            // 扫码全流程在后台线程执行，事件经 "qoder-oauth-progress"/"qoder-oauth-done" 广播；
            // compat：授权超时后前端改用的兼容模式（授权 URL 不带 client_id）
            let compat = opt_arg(&args, "compat")?;
            let events = admin.events.clone();
            let emit: qoder::QoderOauthEmitter =
                Arc::new(move |name: &str, payload: serde_json::Value| {
                    let _ = events.send((name.to_string(), payload));
                });
            qoder::qoder_oauth_login(state, emit, compat).and_then(to_json)
        }
        "qoder_oauth_cancel" => qoder::qoder_oauth_cancel().and_then(to_json),
        "qoder_accounts_export" => {
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            let include_credentials = opt_arg(&args, "include_credentials")?;
            let password = opt_arg(&args, "password")?;
            block_on_async(qoder::qoder_accounts_export(state, include_credentials, password, ids))
                .and_then(to_json)
        }
        "qoder_accounts_import" => {
            let payload = arg(&args, "payload")?;
            let password = opt_arg(&args, "password")?;
            qoder::qoder_accounts_import(state, payload, password).and_then(to_json)
        }
        "qoder_sessions_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let model = opt_arg(&args, "model")?;
            let user_id = opt_arg(&args, "user_id")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            qoder::qoder_sessions_query(state, start, end, model, user_id, page, page_size)
                .and_then(to_json)
        }
        // 会话聚合展开明细（移植 main 11d23c1）：sid 空仅按 preview 匹配（失败桶），
        // 非空按 (session_id OR preview) 双捞历史随机 sid 行。参数键为 snake_case：
        // 前端经 tauri.ts toSnakeKey 统一转换后桥接（2026-10-12 审查 P2 修复）
        "qoder_session_detail_query" => {
            let date = arg(&args, "date")?;
            let uid = arg(&args, "uid")?;
            let session_id = opt_arg(&args, "session_id")?.unwrap_or_default();
            let preview = opt_arg(&args, "preview")?.unwrap_or_default();
            qoder::qoder_session_detail_query(state, date, uid, session_id, preview)
                .and_then(to_json)
        }
        // Custom 池会话明细（移植 main c2464e3 / issue #149）：custom_sessions 本地流水
        // 读时聚合；参数键 snake_case，经 tauri.ts toSnakeKey 统一转换后桥接
        "custom_sessions_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let model = opt_arg(&args, "model")?;
            let user_id = opt_arg(&args, "user_id")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            aiwork_core::commands::custom::custom_sessions_query(
                state, start, end, model, user_id, page, page_size,
            )
            .and_then(to_json)
        }
        "custom_session_detail_query" => {
            let date = arg(&args, "date")?;
            let uid = arg(&args, "uid")?;
            let session_id = opt_arg(&args, "session_id")?.unwrap_or_default();
            let preview = opt_arg(&args, "preview")?.unwrap_or_default();
            aiwork_core::commands::custom::custom_session_detail_query(
                state, date, uid, session_id, preview,
            )
            .and_then(to_json)
        }

        // ==================== codearts（华为云码道，国内站） ====================
        "codearts_settings_get" => to_json(codearts::codearts_settings_get(state)),
        "codearts_settings_set" => {
            // CodeartsSettings：body.patch 存在时取 patch，否则整个 body 即设置（与 qoder 同款）
            let patch = args
                .get("patch")
                .cloned()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| args.clone());
            let settings: codearts::CodeartsSettings =
                serde_json::from_value(patch).map_err(|e| format!("参数错误: {e}"))?;
            codearts::codearts_settings_set(state, settings).and_then(to_json)
        }
        "codearts_accounts_list" => to_json(codearts::codearts_accounts_list(state)),
        "codearts_account_import_ak_sk" => {
            let name_ = opt_arg(&args, "name")?;
            let ak = arg(&args, "ak")?;
            let sk = arg(&args, "sk")?;
            let group_id = opt_arg(&args, "group_id")?;
            codearts::codearts_account_import_ak_sk(state, name_, ak, sk, group_id)
                .and_then(to_json)
        }
        "codearts_account_save" => {
            let id = arg(&args, "id")?;
            let name_ = opt_arg(&args, "name")?;
            let note = opt_arg(&args, "note")?;
            let group_id = opt_arg(&args, "group_id")?;
            codearts::codearts_account_save(state, id, name_, note, group_id).and_then(to_json)
        }
        "codearts_account_remove" => {
            let id = arg(&args, "id")?;
            codearts::codearts_account_remove(state, id).and_then(to_json)
        }
        "codearts_accounts_export" => {
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            codearts::codearts_accounts_export(state, ids).and_then(to_json)
        }
        "codearts_credentials_refresh" => {
            block_on_async(codearts::codearts_credentials_refresh(state)).and_then(to_json)
        }
        "codearts_accounts_import_preview" => {
            let content = arg(&args, "content")?;
            codearts::codearts_accounts_import_preview(state, content).and_then(to_json)
        }
        "codearts_accounts_import" => {
            let content = arg(&args, "content")?;
            let only = opt_arg(&args, "only")?;
            codearts::codearts_accounts_import(state, content, only).and_then(to_json)
        }
        "codearts_checkin_start" => {
            // 真实签名 (state, opts)：命名线程后台执行，进度经 "codearts-checkin-progress"
            // 广播（state.emit_event → admin.events → WS/SSE），立即返回
            let user_ids = opt_arg(&args, "user_ids")?;
            let skip_checked_in = opt_arg(&args, "skip_checked_in")?;
            codearts::codearts_checkin_start(state, user_ids, skip_checked_in).and_then(to_json)
        }
        "codearts_checkin_results" => {
            let days = opt_arg(&args, "days")?;
            to_json(codearts::codearts_checkin_results(state, days))
        }
        "codearts_credits_fetch" => {
            let user_id = opt_arg(&args, "user_id")?;
            let fresh = opt_arg(&args, "fresh")?;
            codearts::codearts_credits_fetch(state, user_id, fresh).and_then(to_json)
        }
        "codearts_credits_history_list" => {
            codearts::codearts_credits_history_list(state).and_then(to_json)
        }
        "codearts_oauth_login" => {
            // docker 无回环回调服务器：同步返回授权页 URL，前端 window.open 打开；
            // 用户粘贴回调授权码后走 codearts_oauth_submit_code 完成换取
            codearts::codearts_oauth_login(state).and_then(to_json)
        }
        "codearts_oauth_cancel" => codearts::codearts_oauth_cancel().and_then(to_json),
        "codearts_oauth_submit_code" => {
            let code = arg(&args, "code")?;
            codearts::codearts_oauth_submit_code(state, code).and_then(to_json)
        }
        "codearts_usage_sync" => {
            let user_id = opt_arg(&args, "user_id")?;
            let fresh = opt_arg(&args, "fresh")?;
            codearts::codearts_usage_sync(state, user_id, fresh).and_then(to_json)
        }
        "codearts_usage_daily_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let user_id = opt_arg(&args, "user_id")?;
            let model = opt_arg(&args, "model")?;
            codearts::codearts_usage_daily_query(state, start, end, user_id, model).and_then(to_json)
        }
        "codearts_usage_status" => to_json(codearts::codearts_usage_status(state)),
        "codearts_usage_sessions_query" => {
            let start = arg(&args, "start")?;
            let end = arg(&args, "end")?;
            let user_id = opt_arg(&args, "user_id")?;
            let model = opt_arg(&args, "model")?;
            let page = opt_arg(&args, "page")?;
            let page_size = opt_arg(&args, "page_size")?;
            codearts::codearts_usage_sessions_query(state, start, end, user_id, model, page, page_size)
                .and_then(to_json)
        }

        // ==================== scheduler（调度器） ====================
        "scheduler_status" => Ok(aiwork_core::scheduler::scheduler_status(state)),
        "scheduler_config_get" => Ok(aiwork_core::scheduler::scheduler_config_get(state)),
        "scheduler_config_set" => {
            let cfg = arg(&args, "config")?;
            aiwork_core::scheduler::scheduler_config_set(state, cfg).and_then(to_json)
        }

        // ==================== notify（通知渠道，Phase 3 T11） ====================
        "notify_config_get" => to_json(aiwork_core::notify::notify_config_get(state)),
        "notify_config_set" => {
            let config = arg(&args, "config")?;
            aiwork_core::notify::notify_config_set(state, config).and_then(to_json)
        }
        "notify_test" => {
            let config = arg(&args, "config")?;
            Ok(aiwork_core::notify::notify_test(state, config))
        }
        "notify_last_result_get" => Ok(aiwork_core::notify::notify_last_result_get(state)),

        // ==================== ip_allowlist（IP 允许列表，Phase 3 T12a） ====================
        "ip_allowlist_get" => to_json(super::ip_allow::config_get(state)),
        "ip_allowlist_set" => {
            let config = arg(&args, "config")?;
            super::ip_allow::config_set(state, config).and_then(to_json)
        }

        // ==================== admin_tokens（多管理员附加令牌，Phase 3 T12b） ====================
        "admin_tokens_list" => to_json(super::admin_tokens::list(state)),
        "admin_token_create" => {
            let label = arg(&args, "label")?;
            super::admin_tokens::create(state, label).and_then(to_json)
        }
        "admin_token_revoke" => {
            let id = arg(&args, "id")?;
            super::admin_tokens::revoke(state, id).and_then(to_json)
        }

        // 未注册命令 → 404
        _ => Err(format!("{UNKNOWN_PREFIX}{name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试用 AdminState：AppState 字段直构（数据目录指向临时路径，不触碰真实数据）
    fn test_admin() -> AdminState {
        let dir = std::env::temp_dir().join(format!("aiwork_admin_bridge_{}", std::process::id()));
        let state = Arc::new(AppState {
            data_dir: dir,
            jwt_refresh_lock: Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: Arc::new(std::sync::Mutex::new(())),
            events: std::sync::Arc::new(std::sync::Mutex::new(None)),
        });
        AdminState {
            state,
            guard: Arc::new(checkin_cmd::CheckinGuard(tokio::sync::Mutex::new(()))),
            events: tokio::sync::broadcast::channel(16).0,
            token: "test-token".to_string(),
        }
    }

    /// 未注册命令 → dispatch 返回「未知命令: 」前缀错误（handler 映射为 404）
    #[test]
    fn unknown_command_branch() {
        let admin = test_admin();
        let err = dispatch(&admin, "no_such_command", json!({})).unwrap_err();
        assert!(err.starts_with(UNKNOWN_PREFIX), "实际错误: {err}");
        assert_eq!(err, "未知命令: no_such_command");
    }

    /// 参数工具：必填缺失报错、可选 null/缺失归一 None
    #[test]
    fn arg_and_opt_arg_semantics() {
        let args = json!({"a": "x", "n": null, "list": [1, 2]});
        assert_eq!(arg::<String>(&args, "a").unwrap(), "x");
        assert!(arg::<String>(&args, "missing").is_err());
        assert_eq!(opt_arg::<String>(&args, "a").unwrap(), Some("x".into()));
        assert_eq!(opt_arg::<String>(&args, "n").unwrap(), None);
        assert_eq!(opt_arg::<String>(&args, "missing").unwrap(), None);
        assert_eq!(opt_arg::<Vec<i32>>(&args, "list").unwrap(), Some(vec![1, 2]));
    }
}
