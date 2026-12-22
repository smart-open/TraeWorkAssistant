use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::auth;
use super::routes;
use super::wb_catalog;
use super::ApiSharedState;

/// API 服务器句柄：用于优雅停止
pub struct ApiServerHandle {
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<JoinHandle<()>>,
}

impl ApiServerHandle {
    /// 发送 shutdown 信号并等待优雅退出（最多 3s，每 50ms 轮询一次），
    /// 超时才 abort（P2 修复9：原实现 send 后立即 abort，优雅停机被自身取消，
    /// 在途请求被硬断）
    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.join_handle.take() {
            if !wait_task_finished(&h, std::time::Duration::from_secs(3)) {
                h.abort();
            }
        }
    }

    /// 异步优雅停止（审查 P2-10）：语义与 stop 一致（发信号 → 等优雅退出 →
    /// 超时 abort），但等待改 tokio::time::timeout + await——供 Tauri 命令链
    /// （commands/api_server.rs do_stop）在 tokio worker 内调用，不再以
    /// thread::sleep 轮询阻塞 worker 线程。Drop / 应用退出路径仍用同步版 stop
    /// （无异步上下文可用）。
    pub async fn stop_async(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(mut h) = self.join_handle.take() {
            // JoinHandle: Unpin，可借用等待（&mut h）；超时后句柄仍可 abort
            if tokio::time::timeout(std::time::Duration::from_secs(3), &mut h)
                .await
                .is_err()
            {
                h.abort();
            }
        }
    }
}

/// 轮询任务是否已结束（每 50ms 一次，最多 max）；P2 修复9 优雅停机用
fn wait_task_finished(h: &JoinHandle<()>, max: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + max;
    loop {
        if h.is_finished() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

impl Drop for ApiServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 启动 axum HTTP 服务器
///
/// 使用 Tauri 内置 tokio runtime，不新建 runtime。
/// 监听地址（审查 P1-2）：取 gateway_settings.host，默认 127.0.0.1 环回——个人助手
/// 场景默认不对外暴露；用户显式配置非环回地址（0.0.0.0 / 局域网 IP）时强制校验
/// 鉴权（存在启用 Key 且未显式关闭鉴权），否则拒绝启动并返回明确中文错误
/// （经启动命令链 api_server.rs do_start 的 `?` 透传前端展示）。
pub async fn start_api_server(
    port: u16,
    state: Arc<ApiSharedState>,
) -> Result<ApiServerHandle, String> {
    let host = super::gateway_settings::load(&state.data_dir).host;
    // 注入实际绑定 host（物理同源，2026-10-12 审查 M3）：auth 的 /health 环回
    // 豁免改读 state.listen_host 而非重读配置——改配置未重启时不再出现
    // 「配置值 vs 实际监听值」分离导致的 fail-open 误判
    *state
        .listen_host
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = host.clone();
    ensure_bind_auth_policy(&host, &super::api_keys::load(&state.data_dir))?;
    let bind_host = state
        .listen_host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let addr = format!("{bind_host}:{port}");
    let listener = TcpListener::bind(&addr).await.map_err(|e| {
        // 审查 G1：绑定失败错误带监听地址与局域网访问指引（前端展示）
        format!(
            "当前监听地址 {host}:{port} 绑定失败: {e}；\
             如需局域网访问，请在 API 服务设置中修改监听地址并启用 API Key"
        )
    })?;

    let app = build_router(state.clone());
    spawn_wb_health_probe(state.clone());
    spawn_persistence_flusher(state.clone());
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = shutdown_rx.await;
    });

    let join_handle = tokio::spawn(async move {
        if let Err(e) = server.await {
            eprintln!("API server error: {}", e);
        }
    });

    Ok(ApiServerHandle {
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
    })
}

/// 持久化 flusher（网关性能批次 C/E）：每 2s 排空用量脏队列与 api_keys 计数脏副本。
/// 持 Weak 引用：服务停止、共享状态被释放后线程自动退出（重启服务重建新线程），
/// 避免重启循环泄漏线程。stop / 应用退出时另有一次性 flush_pending_writes 兜底。
fn spawn_persistence_flusher(state: Arc<ApiSharedState>) {
    let weak = Arc::downgrade(&state);
    drop(state);
    let _ = std::thread::Builder::new()
        .name("api-persist-flush".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let Some(state) = weak.upgrade() else {
                return; // ApiSharedState 已释放（服务停止且运行时句柄移除）
            };
            state.flush_usage_dirty();
            crate::api_server::api_keys::flush_dirty(&state.data_dir);
        });
}

/// 环回监听地址判定（审查 G3 复用：启动门禁 + api_keys_save 保存守卫同一份判定）。
/// fail-closed 白名单语义：仅精确匹配以下字面量，未识别的地址一律按非环回处理——
/// 宁可误拒（多走一次鉴权校验），不可误放（局域网裸奔）。含 IPv6 环回等价写法
/// "0:0:0:0:0:0:0:1" 与 IPv4 映射环回 "::ffff:127.0.0.1"（审查 G8）。
pub(crate) fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim(),
        "127.0.0.1" | "::1" | "localhost" | "0:0:0:0:0:0:0:1" | "::ffff:127.0.0.1"
    )
}

/// 非环回绑定的鉴权门禁（审查 P1-2；纯函数，可单测）：
/// - 环回地址（127.0.0.1 / ::1 / localhost 等价写法）→ 放行（本机监听无暴露面）
/// - 非环回地址（0.0.0.0 / 局域网 IP，局域网内任何设备可达）→ 必须**存在启用 Key
///   且未显式关闭鉴权**，否则拒绝启动并给出明确中文提示（前端展示）
fn ensure_bind_auth_policy(
    host: &str,
    keys: &super::api_keys::ApiKeysFile,
) -> Result<(), String> {
    let loopback = is_loopback_host(host);
    if loopback {
        return Ok(());
    }
    if keys.auth_disabled {
        return Err(format!(
            "当前监听地址 {host} 为非环回地址（局域网内任何设备均可访问），\
             不允许在「显式关闭鉴权」状态下对外监听；\
             如需局域网访问，请在 API 服务设置中修改监听地址并启用 API Key，\
             或将监听地址改回 127.0.0.1"
        ));
    }
    if !keys.has_enabled() {
        return Err(format!(
            "当前监听地址 {host} 为非环回地址（局域网内任何设备均可访问），\
             必须先创建并启用至少一个 API Key 才能对外监听；\
             如需局域网访问，请在 API 服务设置中修改监听地址并启用 API Key，\
             或将监听地址改回 127.0.0.1"
        ));
    }
    Ok(())
}

fn build_router(state: Arc<ApiSharedState>) -> Router {
    Router::new()
        .route("/health", get(routes::health))
        .route("/healthz", get(routes::healthz))
        .route("/status", get(routes::status))
        .route("/v1/models", get(routes::models))
        .route("/v1/chat/completions", post(routes::chat_completions))
        .route("/v1/completions", post(routes::completions))
        .route("/v1/embeddings", post(routes::embeddings))
        .route("/v1/messages", post(routes::messages))
        .route("/v1/responses", post(routes::responses_api))
        // T5.4/F-63 生图双端点投影
        .route("/v1/images/generations", post(routes::images_generations))
        .route("/v1/images/edits", post(routes::images_edits))
        // issue #21：axum 对 `Bytes` 提取器默认限制 2MiB，超限请求在进 handler 前
        // 就被 413 纯文本拒绝（handler 内检查不可达）；显式放开到
        // routes::max_body_bytes()，与 handler 内检查阈值保持一致（issue #138 P1：
        // 环境变量 AIWORK_MAX_BODY_BYTES 可覆盖，区间 [256KiB, 64MiB]；
        // issue #181：默认回调 32MiB，agent CLI 大包不再被 413 误判为超上下文窗口）
        .layer(DefaultBodyLimit::max(routes::max_body_bytes()))
        .layer(from_fn_with_state(state.clone(), auth::bearer_auth))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== P1-2：非环回绑定鉴权门禁 ====================

    fn keys_with(entries: Vec<super::super::api_keys::ApiKeyEntry>, auth_disabled: bool) -> super::super::api_keys::ApiKeysFile {
        super::super::api_keys::ApiKeysFile { keys: entries, auth_disabled }
    }

    fn key_entry(enabled: bool) -> super::super::api_keys::ApiKeyEntry {
        serde_json::from_value(serde_json::json!({
            "id": "k1", "name": "k1", "key": "ck-test", "enabled": enabled,
        }))
        .unwrap()
    }

    #[test]
    fn bind_policy_loopback_always_allowed() {
        // 环回地址：无 Key / 显式关闭鉴权均放行（本机监听无暴露面）
        for host in ["127.0.0.1", "::1", "localhost", " 127.0.0.1 "] {
            assert!(ensure_bind_auth_policy(host, &keys_with(vec![], true)).is_ok());
            assert!(ensure_bind_auth_policy(host, &keys_with(vec![], false)).is_ok());
            assert!(ensure_bind_auth_policy(host, &keys_with(vec![key_entry(true)], false)).is_ok());
        }
    }

    #[test]
    fn bind_policy_non_loopback_requires_auth() {
        // 0.0.0.0 / 局域网 IP：显式关闭鉴权 → 拒绝
        let e = ensure_bind_auth_policy("0.0.0.0", &keys_with(vec![key_entry(true)], true))
            .expect_err("auth_disabled 应拒绝");
        assert!(e.contains("显式关闭鉴权"));
        // 无任何启用 Key → 拒绝
        let e = ensure_bind_auth_policy("192.168.1.10", &keys_with(vec![], false))
            .expect_err("无启用 Key 应拒绝");
        assert!(e.contains("API Key"));
        let e = ensure_bind_auth_policy("0.0.0.0", &keys_with(vec![key_entry(false)], false))
            .expect_err("仅禁用 Key 应拒绝");
        assert!(e.contains("API Key"));
        // 启用 Key 存在且未关闭鉴权 → 放行
        assert!(ensure_bind_auth_policy("0.0.0.0", &keys_with(vec![key_entry(true)], false)).is_ok());
    }

    // ==================== P2 修复9：优雅停机轮询 ====================

    #[test]
    fn wait_task_finished_detects_completion_and_timeout() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        // 已完成任务：立即判定结束
        let done = rt.spawn(async {});
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(wait_task_finished(&done, std::time::Duration::from_secs(1)));
        // 长任务：达到 max 轮询上限判定未结束（不再立即 abort）
        let slow = rt.spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let started = std::time::Instant::now();
        assert!(!wait_task_finished(&slow, std::time::Duration::from_millis(150)));
        assert!(started.elapsed() >= std::time::Duration::from_millis(150));
        slow.abort();
    }
}

/// WB 上游健康检测线程（F-34 ④/§2.2 频控维度）：每 5min + 0-60s 抖动对 CN 主域名
/// 发一次轻量 GET（模型目录路径）。无凭证探测——任何 HTTP 响应（含 401）都证明
/// 服务在线，仅连接失败/超时判不可达；结果写 state.wb_probe_* 供 /status 透出。
/// G8 审查修复：同循环对 buddy-ai 国际上游（BILLING_BASE_GLOBAL，workbuddy.ai）
/// 同口径再探一次，结果写 state.buddy_ai_probe_* 供 /status buddy_ai 块透出——
/// 国际档开关独立于 CN，CN 可达 ≠ Intl 可达，双上游各自画像。
/// 频控红线：单次单请求、不重试、不批量，探活流量可忽略。
/// 持 Weak 引用（审查 P1-2）：服务停止、共享状态被释放后线程自动退出
/// （重启服务重建新线程），避免重启循环泄漏线程。
fn spawn_wb_health_probe(state: Arc<ApiSharedState>) {
    use std::sync::atomic::Ordering;
    // 与 spawn_persistence_flusher 同构：持 Weak 引用，服务停止、共享状态被释放后
    // 线程自动退出（重启服务重建新线程），避免反复启动/停止累积线程与整份共享状态。
    let weak = Arc::downgrade(&state);
    drop(state);
    std::thread::spawn(move || {
        // 首次目录替换与后续探测一样，强引用仅在块内临时 upgrade、块结束即释放；
        // 不得把强引用绑定到闭包存活域——否则服务停止、共享状态释放后本线程
        // 仍持有整份 ApiSharedState，永不退出（泄漏线程 + 两个账号池）
        // T5.1/F-37：启动即做一次上游目录动态替换（best effort，失败不影响启动——
        // 本地静态兜底目录保持不动）；取任一健康 WB 账号的凭证拉取
        {
            let Some(state) = weak.upgrade() else {
                return;
            };
            // 启动目录替换整块包 catch_unwind（与池巡检线程 commands/api_server.rs
            // 的 panic 防护对称）：pick_excluding_constrained/fetch_and_replace 深层
            // panic 会让探针线程静默死亡，wb_probe_*/buddy_ai_probe_* 永久停更且无
            // 日志；捕获后提取 payload 记日志，继续探针循环。服务停止 return 退出
            // 路径不动（upgrade/return 在包裹外），强引用仍随外层块结束释放
            let startup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let picked = state.wb_pool.pick_excluding_constrained(
                    &std::collections::HashSet::new(),
                    None,
                    None,
                );
                if let Some(p) = picked {
                    match wb_catalog::fetch_and_replace(
                        &state.data_dir,
                        &p.uid,
                        &p.jwt,
                        &p.domain,
                        &p.enterprise_id,
                        p.global_region,
                    ) {
                        Ok(n) => {
                            crate::fs_utils::app_log(
                                &state.data_dir,
                                &format!("WB 模型目录动态替换成功: {} 个模型", n),
                            );
                        }
                        Err(e) => {
                            crate::fs_utils::app_log(
                                &state.data_dir,
                                &format!("WB 模型目录动态替换失败（保持静态兜底）: {}", e),
                            );
                        }
                    }
                }
                // buddy-ai（国际版）目录动态抓取（2026-10-15）：GET /v3/config（R-5 锚点，
                // UA 自带 CLI 段下发全量），取 buddy-ai 池任一账号 Bearer 直连——不依赖
                // 客户端/抓包代理。同款 best effort：失败保持内置静态表；池未启用跳过
                if state.buddy_ai_enabled.load(Ordering::Relaxed) {
                    if let Some(p) = state.buddy_ai_pool.pick_excluding_constrained(
                        &std::collections::HashSet::new(),
                        None,
                        None,
                    ) {
                        match wb_catalog::buddy_ai_fetch_and_replace(
                            &state.data_dir,
                            &p.uid,
                            &p.jwt,
                        ) {
                            Ok(n) => {
                                crate::fs_utils::app_log(
                                    &state.data_dir,
                                    &format!("BuddyAI Intl 模型目录动态替换成功: {} 个模型", n),
                                );
                            }
                            Err(e) => {
                                crate::fs_utils::app_log(
                                    &state.data_dir,
                                    &format!("BuddyAI Intl 模型目录动态替换失败（保持静态兜底）: {}", e),
                                );
                            }
                        }
                    }
                }
            }));
            if let Err(payload) = startup {
                // panic payload 提取对齐池巡检线程既有模式（&str/String 两形态，
                // 其余 panic 值记占位符）
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "<non-string panic payload>".to_string());
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!("WB 探针启动目录替换 panic（已捕获，继续探针循环）: {msg}"),
                );
            }
        }
        // PR #279 审查补齐：CN chat 主链路已迁 www.workbuddy.cn（官方桌面端
        // 端点），探活目标同步跟随——探针只描述「chat 同源服务面」可达性，
        // 打旧域会与真实请求面脱节（旧域在线≠新域可用，反之亦然）。
        // 分区 B 审查 Low-3：引用 CN_CHAT_HOST_AUTHORITY 常量拼接（同
        // BUDDY_AI_PROBE_URL 引常量模式），防下次迁域漏改第三处字面量。
        // concat! 不接受常量路径，用 let 拼接
        let probe_url = format!(
            "https://{}/console/enterprises/personal/models",
            crate::tasks::wb_common::CN_CHAT_HOST_AUTHORITY
        );
        // G8 审查修复：buddy-ai 国际上游探针目标（无凭证根路径 GET，同款「有
        // HTTP 响应 = 在线」口径；引用 wb_common 常量避免双写漂移）
        const BUDDY_AI_PROBE_URL: &str = crate::tasks::wb_common::BILLING_BASE_GLOBAL;
        loop {
            // 5min 基础间隔 + 0-60s 抖动（多实例同时启动时错峰；零新增依赖，纳秒派生）
            let jitter = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64 % 60)
                .unwrap_or(0);
            std::thread::sleep(std::time::Duration::from_secs(300 + jitter));
            // 服务停止后（共享状态释放）退出线程，避免泄漏
            let Some(state) = weak.upgrade() else {
                return;
            };
            let agent = ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(10))
                .build();
            // 无凭证探活判定（CN/Intl 共用）：任何 HTTP 响应（含 401）= 服务在线。
            // UA 沿用原 CN 探针口径——部分 WAF 对缺 UA 连接直接重置（Err）会被
            // 误判不可达，保留 WB_UA 与既有判定行为零差异
            let probe_ok = |url: &str| {
                match agent
                    .get(url)
                    .set("User-Agent", super::wb_upstream::WB_UA)
                    .call()
                {
                    Ok(_) => true,
                    Err(ureq::Error::Status(_, _)) => true,
                    Err(_) => false,
                }
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let ok = probe_ok(&probe_url);
            state.wb_probe_ts_ms.store(now, Ordering::Relaxed);
            state.wb_probe_ok.store(if ok { 1 } else { 0 }, Ordering::Relaxed);
            if !ok {
                // 失败明示（§2.2 接口稳定性）：记日志不静默
                eprintln!("[wb-probe] 上游健康检测失败: {probe_url}");
            }
            // G8：Intl 上游独立探测（同频控节奏串行第二请求，探活流量仍可忽略）；
            // 未启用 buddy-ai 池也照探——开关随时可热开，探针只描述上游可达性。
            // 审查复审修复：探测前重采样时间戳——CN 探针 HTTP 超时（10s）会让
            // 沿用的 now 最多回溯 10s，/status 时间戳展示失真
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let intl_ok = probe_ok(BUDDY_AI_PROBE_URL);
            state.buddy_ai_probe_ts_ms.store(now, Ordering::Relaxed);
            state
                .buddy_ai_probe_ok
                .store(if intl_ok { 1 } else { 0 }, Ordering::Relaxed);
            if !intl_ok {
                eprintln!("[buddy-ai-probe] 国际上游健康检测失败: {BUDDY_AI_PROBE_URL}");
            }
            // 轮末释放本轮强引用（下一轮睡眠期间不持有）
        }
    });
}
