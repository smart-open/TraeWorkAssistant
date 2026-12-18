//! 后台任务域（Python → Rust 重写）：原 src-python 运行时脚本的 Rust 实现。
//!
//! 布局：
//! - `wb_common`：WorkBuddy 公共请求层（双源凭证/统一请求头/区域路由/token 刷新/本地 quota 兜底）
//! - `wb_credits`：M5 积分三件套查询（F-20/F-22）
//! - `wb_checkin`：WorkBuddy 签到/成长中心/token 续期（F-15/F-16/F-55/F-09/F-17）
//! - `trae_checkin`：Trae 多账号签到单轮执行（status/claim/错误分类/冷却/积分三层兜底）
//! - `doubao_quota`：豆包会员额度查询（单账号 + 批量巡检）
//! - `doubao_session`：豆包会话续期巡检（DPAPI+AES-GCM 诊断 / 两段式探活 / 槽位预检）
//! - `doubao_chats`：豆包 Cookies 登录态检测 / Local Storage leveldb uid 探测 / IM API 对话导出
//! - `ui_click`：WorkBuddy UI 坐标点击兜底（F-18，windows-sys user32）
//!
//! CLI 任务模式（D2）：schtasks 计划任务直调主 exe，`--task-run <name>` 执行后退出，
//! 不启动 Tauri（分支在 Builder 之前，天然绕开单实例插件）。任务名随批次扩展：
//! P1 `doubao-quota`；P2 `wb-checkin`/`wb-renew`/`checkin`；P3 `doubao-renew`。

pub mod codearts_catalog;
pub mod codearts_checkin;
pub mod codearts_common;
pub mod codearts_credits;
pub mod codearts_diag;
pub mod codearts_oauth;
pub mod codearts_refresh;
pub mod codearts_sign;
pub mod codearts_usage;
pub mod doubao_chats;
pub mod doubao_checkin;
pub mod doubao_probe;
pub mod doubao_quota;
pub mod doubao_session;
pub mod qoder_catalog;
pub mod qoder_checkin;
pub mod qoder_common;
pub mod qoder_credits;
pub mod qoder_device;
pub mod qoder_oauth;
pub mod qoder_refresh;
pub mod qoder_sign;
pub mod qoder_upstream;
pub mod random_checkin;
pub mod scheduler;
pub mod trae_checkin;
pub mod ui_click;
pub mod buddy_ai_checkin;
pub mod wb_checkin;
pub mod wb_common;
pub mod wb_credits;

use std::net::ToSocketAddrs;

use crate::state::AppState;

/// 瞬时网络错误判定（issue #209）：仅连接期故障（DNS 解析失败 11001/11002、
/// 连接超时/拒连 10060/10061、主机不可达 10064）值得重试——连接未建立、请求未
/// 到达服务器，POST 重试无副作用；HTTP 4xx/5xx（Error::Status）与 ureq 自身
/// 超时（文案不含 os error 码）不在此列，避免重复提交。
pub fn is_transient_net_err(msg: &str) -> bool {
    ["11001", "11002", "10060", "10061", "10064"]
        .iter()
        .any(|c| msg.contains(&format!("os error {c}")))
}

/// 网络错误文案归一化（issue #209）：DNS 失败多为本机安全软件（如火绒）网络
/// 防护或代理/VPN（TUN/fake-ip）拦截应用进程解析所致，附可操作提示后流入
/// 用户可见错误（事件/摘要/通知）。「No ip address」为 ureq 对解析返回空集的
/// 报错（无 os error 后缀），同属 DNS 类故障一并归入。
pub fn friendly_net_err(msg: &str) -> String {
    if ["11001", "11002"]
        .iter()
        .any(|c| msg.contains(&format!("os error {c}")))
        || msg.contains("No ip address")
    {
        format!("{msg}（本地 DNS 解析失败：常由安全软件网络防护或代理/VPN 拦截引起，请检查后重试）")
    } else if is_transient_net_err(msg) {
        format!("{msg}（连接不可达：请检查网络/代理/VPN 后重试）")
    } else {
        msg.to_string()
    }
}

/// DNS 解析（带瞬时失败重试，issue #209）：行为等价 StdResolver（to_socket_addrs），
/// getaddrinfo 被安全软件/代理链瞬时拦截（os error 11001/11002）时自动重试 2 次
///（200ms/1s 退避），避免单次解析失败让整轮签到报错。
fn resolve_with_retry(netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
    const MAX_EXTRA: usize = 2;
    let mut attempt = 0;
    loop {
        match netloc.to_socket_addrs().map(|it| it.collect()) {
            Ok(v) => return Ok(v),
            Err(e) if attempt < MAX_EXTRA && is_transient_net_err(&e.to_string()) => {
                std::thread::sleep(std::time::Duration::from_millis(if attempt == 0 {
                    200
                } else {
                    1000
                }));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// 构建 ureq agent（统一出口）。
/// 直连语义：ureq 默认不读系统/环境代理（对齐 python OPENER 绕代理约定），
/// 本地 MITM 代理死端口不会劫持本域出网请求；单请求可再用 `.timeout()` 覆盖。
pub fn http_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .resolver(resolve_with_retry)
        .build()
}

/// 代理 URL 日志脱敏（docker 审查 M2）：`http://user:pass@host[:port]` 形态的
/// 内嵌凭证不落 stderr/docker logs——保留 scheme:// 与最后一个 '@' 之后的
/// host[:port]；无 '@' 原样返回。
pub fn sanitize_proxy_url_for_log(url: &str) -> String {
    match url.rfind('@') {
        Some(pos) => {
            // scheme 取首个 "://"（且须在凭证 '@' 之前，密码可能含 '@'/'://'）
            let scheme = url
                .find("://")
                .filter(|&i| i < pos)
                .map(|i| &url[..i + 3])
                .unwrap_or("");
            format!("{scheme}{}", &url[pos + 1..])
        }
        None => url.to_string(),
    }
}

/// 单账号独立出口代理（P4 防风控）：proxy_url 配置成功则按同参数构建带代理的
/// agent；URL 非法/为空回退直连（与 http_agent 同配置）。每账号独立 agent
/// 避免连接池复用把不同出口的 TCP/会话指纹串到一起。
pub fn http_agent_with_proxy(timeout_secs: u64, proxy_url: Option<&str>) -> ureq::Agent {
    let proxy = proxy_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| match ureq::Proxy::new(s) {
            Ok(p) => Some(p),
            // 纯函数无 data_dir/app logger 上下文，沿用本模块 eprintln! 先例；
            // 审查修复（M2）：URL 经 sanitize 后输出，内嵌 user:pass 不泄进日志
            Err(e) => {
                eprintln!(
                    "单账号代理 URL 解析失败（已回退直连）: {} — {e}",
                    sanitize_proxy_url_for_log(s)
                );
                None
            }
        });
    match proxy {
        Some(p) => ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .resolver(resolve_with_retry)
            .proxy(p)
            .build(),
        None => http_agent(timeout_secs),
    }
}

/// 解析 `--task-run <name>` CLI 参数（`--task-run` 为首个参数时进入任务模式）。
pub fn parse_task_mode(args: &[String]) -> Option<String> {
    if args.len() >= 2 && args[1] == "--task-run" {
        return args.get(2).cloned().filter(|s| !s.is_empty());
    }
    None
}

/// Qoder 会话流水合并保留窗天数（审查 F12）：统一读 settings.qoder_sessions_compact_days
/// （非法/缺失回退默认值，越界 clamp 1..=90），调度器与应用内/CLI 手工触发同源，
/// 防两入口口径漂移
pub(crate) fn qoder_sessions_compact_days(state: &AppState) -> i64 {
    state
        .settings()
        .qoder_sessions_compact_days
        .trim()
        .parse::<i64>()
        .unwrap_or(crate::store::docs::QODER_SESSIONS_COMPACT_AFTER_DAYS)
        .clamp(1, 90)
}

/// 豆包保活前置检查（issue #147）：返回 Some(跳过原因) 时不应拉起客户端。
/// ① 账号池为空 → 无可续期的豆包会话；② 六级发现找不到豆包客户端
///（Windows Doubao.exe / macOS Doubao.app）→ 启动注定失败（避免每日失败日志与当日首败通知）
pub fn doubao_keepalive_skip_reason(state: &AppState) -> Option<String> {
    if crate::commands::doubao::load_pool(state).accounts.is_empty() {
        return Some("无豆包账号".into());
    }
    let args = crate::switcher::RunArgs {
        action: crate::switcher::Action::KeepAlive,
        target_app: crate::switcher::TargetApp::Doubao,
        user_id: None,
        proxy_port: None,
        include_indexeddb: false,
        expected_current_uid: String::new(),
        machine_id_override: None,
        device_id_override: None,
        data_dir: state.data_dir.clone(),
    };
    let mut sess = crate::switcher::Session::new(&args);
    if crate::switcher::locate::find_exe(&mut sess).is_none() {
        return Some("未找到豆包客户端".into());
    }
    None
}

/// issue #255：应用内「自动签到」开关关闭时，CLI 计划任务（schtasks 直调）
/// 同步幂等空转——与调度器 enabled() 同源判定，关开关后已注册的系统级计划任务
/// 到点只落一条 skipped JSON（退出码 0），不发任何签到/状态查询请求。
/// 跳过落 app_log：schtasks stdout 无捕获（审查补），日志是用户确认
/// 「关开关真的不签了」的唯一痕迹；每平台每日至多触发频次一条，量可忽略
fn cli_checkin_disabled(state: &AppState, task: &str) -> serde_json::Value {
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!("计划任务 {task} 跳过：未开启自动签到"),
    );
    cli_checkin_disabled_payload()
}

/// 纯 payload 构造（cli_checkin_disabled 的可测内核，无 IO）
fn cli_checkin_disabled_payload() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "skipped": "未开启自动签到，本轮跳过",
        "skipped_disabled": true
    })
}

/// CLI 任务分发：执行后返回进程退出码。
/// stdout 末行 JSON（对齐原 python 脚本输出约定，便于排查与双轨对照）；
/// 成功输出任务结果，失败输出 {"ok":false,"error":...}。
/// 签到类任务的 start/account 进度事件逐行打印（NDJSON 同款），
/// 末尾 done 事件由统一出口打印，避免重复。
pub fn run_cli_task(name: &str, state: &AppState) -> i32 {
    // SQLite 启动迁移（与 GUI main.rs setup 同款幂等语义）：CLI 分支先于 Tauri
    // setup 退出，若不在此补齐，升级后首次启动 GUI 前触发的计划任务会对着
    // store::db() 刚建的空库运行——账号/池/设置全为默认，任务静默空转，
    // 且窗口内写入的数据会被 GUI 首启迁移整表覆盖。
    if let Some(summary) = crate::store::migrate::migrate_on_startup(&state.data_dir) {
        crate::fs_utils::app_log(&state.data_dir, &summary);
    }
    /// 打印除 done 外的 NDJSON 进度事件（done 由 run_cli_task 统一收尾输出）
    fn print_progress(ev: &serde_json::Value) {
        if ev.get("type").and_then(serde_json::Value::as_str) != Some("done") {
            println!("{}", serde_json::to_string(ev).unwrap_or_default());
        }
    }
    let result = match name {
        "doubao-quota" => doubao_quota::run_batch(state),
        // 豆包每日签到（需求③：schtasks 直调 + 应用内调度器共用；空池跳过）。
        // 轮次互斥（对齐 wb-checkin/wb-growth 分发处 skipped_busy 惯例）：锁名独立于
        // run_batch 内部轮次锁（"doubao"/"checkin-round"）与按日落库锁
        //（"doubao_checkin"/"record_day_at"），不同名互斥体互不阻塞、无自锁死
        "doubao-checkin" => {
            // issue #255：开关关闭时 CLI 计划任务空转（与调度器 enabled() 同源）
            if !state.settings().doubao_checkin_enabled {
                let v = cli_checkin_disabled(state, "doubao-checkin");
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            // 随机签到模式（审查修复）：schtasks 直调同样只跑到期子集——此前全量
            // 执行会在 GUI 关闭时段按固定时刻整池连签，静默击穿随机化。花名册空
            // fail-open 保持全量（轮次自身 skipped_empty_pool 豁免）；读取/序列化
            // 失败落 app_log 留痕（审查修复：静默 fail-open 无回查线索）
            let roster: Vec<String> = {
                match serde_json::to_value(crate::commands::doubao::load_pool(state)) {
                    Ok(pool) => pool
                        .get("accounts")
                        .and_then(serde_json::Value::as_array)
                        .map(|a| {
                            a.iter()
                                .map(|x| x.get("user_id").and_then(serde_json::Value::as_str).unwrap_or("").to_string())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default(),
                    Err(e) => {
                        // fail-open 有意取舍（读失败退化全量连签），但须留痕：
                        // 退化全量连签正是随机化要防的场景，无日志则无回查线索
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            &format!("[CLI doubao-checkin] 豆包池序列化失败，随机规划退化全量: {e}"),
                        );
                        Vec::new()
                    }
                }
            };
            let mut uids_filter: Option<Vec<String>> = None;
            let mut skip: Option<serde_json::Value> = None;
            if let Some(plan) = crate::tasks::random_checkin::cli_random_plan(
                state,
                "doubao-checkin",
                crate::tasks::random_checkin::PLAT_DOUBAO,
                &roster,
            ) {
                if plan.due.is_empty() {
                    skip = Some(crate::tasks::random_checkin::skip_payload("豆包", &plan, plan.pending_cooldown));
                } else {
                    uids_filter = Some(plan.due);
                }
            }
            match skip {
                Some(s) => Ok(s),
                None => match crate::tasks::qoder_common::CrossProcLock::try_acquire_ns(
                    &state.data_dir,
                    "doubao_checkin_batch",
                    "round",
                    0,
                ) {
                    (Some(_round), _) => doubao_checkin::run_batch(state, None, uids_filter),
                    (None, _) => Ok(serde_json::json!({
                        "ok": true,
                        "skipped": "其他进程正在执行签到，本轮跳过",
                        "skipped_busy": true
                    })),
                },
            }
        }
        // WorkBuddy 每日签到（schtasks 直调；--json-stream --skip-checked 同款参数）。
        // issue #134 方案4：抢完整轮次锁与 GUI 进程互斥——CLI 是独立进程，GUI 进程内
        // 的 tokio 轮次锁对它无效，必须靠跨进程命名互斥体；GUI 正在跑（UI/调度器/
        // 启动补签/托盘）时幂等跳过，避免双进程并发落盘踩踏
        "wb-checkin" => {
            // issue #255：开关关闭时 CLI 计划任务空转（与调度器 enabled() 同源）
            if !crate::commands::workbuddy::wb_auto_checkin_enabled(state) {
                let v = cli_checkin_disabled(state, "wb-checkin");
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            // 随机签到模式（审查修复）：schtasks 直调同样只跑到期子集（口径同
            // scheduler wb-checkin 分支）；花名册空 fail-open 保持全量（轮次自身
            // skipped_empty_pool 豁免），池读取失败落 app_log 留痕
            let mut opts = wb_checkin::CheckinOpts::daily();
            let mut skip: Option<serde_json::Value> = None;
            let pool = match crate::store::docs::wb_pool_load_checked(&crate::store::db(&state.data_dir)) {
                Ok(p) => p,
                Err(e) => {
                    // fail-open 有意取舍（读失败全量连签保持「宁多勿漏」），但须留痕：
                    // 退化全量连签正是随机化要防的场景，无日志则无回查线索
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!("[CLI wb-checkin] WorkBuddy 池读取失败，随机规划退化全量: {e}"),
                    );
                    Default::default()
                }
            };
            let roster: Vec<String> = pool
                .get("accounts")
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| x.get("id").and_then(serde_json::Value::as_str).unwrap_or("").to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(plan) = crate::tasks::random_checkin::cli_random_plan(
                state,
                "wb-checkin",
                crate::tasks::random_checkin::PLAT_WB,
                &roster,
            ) {
                if plan.due.is_empty() {
                    skip = Some(crate::tasks::random_checkin::skip_payload("WorkBuddy", &plan, plan.pending_cooldown));
                } else {
                    opts.uids = plan.due;
                }
            }
            match skip {
                Some(s) => Ok(s),
                None => match crate::commands::workbuddy::try_acquire_wb_round("CLI 签到", &state.data_dir) {
                    Ok(_round) => Ok(wb_checkin::run_checkin_round(
                        state,
                        &opts,
                        &mut print_progress,
                    )),
                    Err(why) => Ok(serde_json::json!({ "ok": true, "skipped": why, "skipped_busy": true })),
                },
            }
        }
        // WorkBuddy 每周兜底续期（对齐 python --renew-only，lazy 24h）
        "wb-renew" => Ok(wb_checkin::run_renew_only(state, 24)),
        // WorkBuddy 每日成长（任务配置页；调度器/CLI 共用，成长三开关驱动）。
        // issue #134 方案4：抢完整轮次锁同 wb-checkin
        "wb-growth" => {
            let s = crate::commands::workbuddy::load_settings(state);
            let flags = wb_checkin::GrowthOpts {
                travel: s.growth_travel,
                lottery: s.growth_lottery,
                tasks: s.growth_tasks,
            };
            match crate::commands::workbuddy::try_acquire_wb_round("CLI 成长", &state.data_dir) {
                Ok(_round) => {
                    wb_checkin::run_growth_round(state, &flags, &[], &mut print_progress);
                    Ok(serde_json::json!({ "ok": true }))
                }
                Err(why) => Ok(serde_json::json!({ "ok": true, "skipped": why, "skipped_busy": true })),
            }
        }
        // Qoder 每日签到（F-80；schtasks 直调 + 应用内调度器共用；10:15 单次覆盖双活动）
        "qoder-checkin" => {
            // issue #255：开关关闭时 CLI 计划任务空转（与调度器 enabled() 同源）
            if !crate::commands::qoder::load_settings(state).auto_checkin {
                let v = cli_checkin_disabled(state, "qoder-checkin");
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            // 随机签到模式（审查修复）：schtasks 直调同样只跑到期子集（口径同
            // scheduler qoder-checkin 分支）；花名册空 fail-open 保持全量（轮次自身
            // skipped_empty_pool 豁免），池读取失败落 app_log 留痕
            let mut opts = qoder_checkin::QoderCheckinOpts::daily();
            let mut skip: Option<serde_json::Value> = None;
            let pool = match crate::store::docs::qoder_pool_load_checked(&crate::store::db(&state.data_dir)) {
                Ok(p) => p,
                Err(e) => {
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!("[CLI qoder-checkin] Qoder 池读取失败，随机规划退化全量: {e}"),
                    );
                    Default::default()
                }
            };
            let roster: Vec<String> = pool
                .get("accounts")
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| x.get("id").and_then(serde_json::Value::as_str).unwrap_or("").to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(plan) = crate::tasks::random_checkin::cli_random_plan(
                state,
                "qoder-checkin",
                crate::tasks::random_checkin::PLAT_QODER,
                &roster,
            ) {
                if plan.due.is_empty() {
                    skip = Some(crate::tasks::random_checkin::skip_payload("Qoder", &plan, plan.pending_cooldown));
                } else {
                    opts.uids = plan.due;
                }
            }
            if skip.is_some() {
                Ok(skip.unwrap())
            } else {
                let done = qoder_checkin::run_checkin_round(state, &opts, None, &mut print_progress);
            // 审查 M-1：存在失败账号时返 Err（schtasks 退出码可见 + 通知渠道）。
            // 口径对齐调度器（scheduler.rs 同款）：empty_campaigns（无签到任务）
            // 2026-11-21 起归类 skip、不计失败，任务签到直接跳过；CLI 进程本身
            // 无 30min 冷却重试链，重试由次日调度覆盖
            let failed = done.get("failed").and_then(serde_json::Value::as_i64).unwrap_or(0);
            // 永久性认证失败与调度器口径对齐（scheduler.rs 同款）：重试注定失败，
            // 不计入 Err（否则失效账号让 schtasks 每日执行结果恒为失败）
            let failed_permanent = done
                .get("failed_permanent")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            // 风控信任未建立（issue #190）与调度器口径对齐：BLOCKED 恢复需用户
            // 操作（切换账号 + 客户端建信任），计入 Err 只会造成次日误报
            let failed_blocked = done
                .get("failed_blocked")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            if failed - failed_permanent - failed_blocked > 0 {
                let ok = done.get("ok").and_then(serde_json::Value::as_i64).unwrap_or(0);
                let already = done.get("already").and_then(serde_json::Value::as_i64).unwrap_or(0);
                Err(format!(
                    "Qoder 签到：{ok} 成功 / {already} 已领 / {failed} 失败（稍后自动重试）"
                ))
            } else {
                Ok(done)
            }
            }
        }
        // Qoder 积分快照（调度器/CLI 共用；空池自然空转）。runtime=None：CLI
        // 独立进程无网关运行态，仅落 doc 快照不做内存池拨新
        "qoder-credits-snapshot" => qoder_credits::run_snapshot_task(state, None),
        // Qoder 凭证 6h 兜底刷新（调度器/CLI 共用；空池空转）
        "qoder-refresh" => qoder_refresh::run_task(state),
        // Qoder 模型目录每日同步（调度器/CLI 共用；空池/无凭证空转，p3-3 收尾）
        "qoder-catalog-sync" => qoder_catalog::run_task(state),
        // CodeArts 每日签到（schtasks 直调 + 应用内调度器共用）
        "codearts-checkin" => {
            // issue #255：开关关闭时 CLI 计划任务空转（与调度器 enabled() 同源）
            if !crate::commands::codearts::load_settings(state).auto_checkin {
                let v = cli_checkin_disabled(state, "codearts-checkin");
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            // 随机签到模式（审查修复）：schtasks 直调同样只跑到期子集（口径同
            // scheduler codearts-checkin 分支）；花名册空 fail-open 保持全量（轮次自身
            // skipped_empty_pool 豁免），池读取失败落 app_log 留痕
            let mut opts = codearts_checkin::CodeartsCheckinOpts::daily();
            let mut skip: Option<serde_json::Value> = None;
            let pool = match crate::store::docs::codearts_pool_load_checked(&crate::store::db(&state.data_dir)) {
                Ok(p) => p,
                Err(e) => {
                    crate::fs_utils::app_log(
                        &state.data_dir,
                        &format!("[CLI codearts-checkin] CodeArts 池读取失败，随机规划退化全量: {e}"),
                    );
                    Default::default()
                }
            };
            let roster: Vec<String> = pool
                .get("accounts")
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| x.get("id").and_then(serde_json::Value::as_str).unwrap_or("").to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(plan) = crate::tasks::random_checkin::cli_random_plan(
                state,
                "codearts-checkin",
                crate::tasks::random_checkin::PLAT_CODEARTS,
                &roster,
            ) {
                if plan.due.is_empty() {
                    skip = Some(crate::tasks::random_checkin::skip_payload("CodeArts", &plan, plan.pending_cooldown));
                } else {
                    opts.user_ids = Some(plan.due);
                }
            }
            if let Some(s) = skip {
                Ok(s)
            } else {
                let done = codearts_checkin::run_checkin_round(state, &opts, &mut print_progress);
                let fail = done.get("failed").and_then(serde_json::Value::as_i64).unwrap_or(0);
                let fail_perm = done.get("failed_permanent").and_then(serde_json::Value::as_i64).unwrap_or(0);
                let fail_empty = done.get("failed_empty_campaigns").and_then(serde_json::Value::as_i64).unwrap_or(0);
                if fail - fail_perm - fail_empty > 0 {
                    Err(format!("CodeArts 签到：{fail} 个账号失败"))
                } else {
                    Ok(done)
                }
            }
        }
        // CodeArts 积分快照（调度器/CLI 共用；CLI 独立进程无网关运行态传 None）
        "codearts-credits-snapshot" => codearts_credits::run_snapshot_task(state, None),
        // CodeArts 官方用量数据同步（调度器/CLI 共用；空池空转，全失败返 Err）
        "codearts-usage-sync" => codearts_usage::run_usage_sync_task(state),
        // CodeArts 诊断：抓真实端点原始响应到 data/codearts_diag.json（仅排查用）
        "codearts-diag" => Ok(serde_json::json!({ "exit": codearts_diag::run(state) })),
        // CodeArts 模型目录每日同步（调度器/CLI 共用；空池/无凭证空转）
        "codearts-catalog-sync" => codearts_catalog::run_task(state),
        // CodeArts OAuth 凭证 6h 兜底刷新（调度器/CLI 共用；跨进程锁防 refresh_token 争抢）
        "codearts-refresh" => codearts_refresh::run_task(state),
        // Buddy 国际版积分数据同步 / 凭证兜底续期 / 模型目录同步（调度器/CLI 共用；
        // runtime=None：CLI 独立进程无网关运行态，仅落库不做运行池拨新）
        "buddy-ai-credits-sync" => crate::commands::workbuddy::buddy_ai_credits_sync_impl(state, None)
            .map(|v| serde_json::json!({ "ok": true, "accounts": v.len() })),
        "buddy-ai-renew" => crate::commands::workbuddy::buddy_ai_renew_task(state),
        "buddy-ai-catalog-sync" => crate::commands::workbuddy::buddy_ai_catalog_sync_impl(state)
            .map(|n| serde_json::json!({ "ok": true, "models": n })),
        // Buddy 国际版每日活跃打卡（T4 审查修复：调度器有 buddy-ai-checkin 分支，
        // run_cli_task 却无对应分发——`--task-run buddy-ai-checkin` 落入未知任务
        // 报错退出）。口径对齐 scheduler.rs 同名分支：抢轮次锁与 UI 路径互斥
        // （skipped_busy 幂等跳过）；存在失败账号返 Err（退出码可见，NDJSON 事件
        // 已逐行打印失败明细）。不设 permanent 剔除：buddy-ai 凭证 401 可经续期/
        // 401 自愈轮换新值重试成功（T7 归一语义），CLI 无冷却重试链、次日调度覆盖
        "buddy-ai-checkin" => {
            // issue #255：开关关闭时 CLI 计划任务空转（与调度器 enabled() 同源）
            if !crate::commands::workbuddy::buddy_ai_checkin_enabled(state) {
                let v = cli_checkin_disabled(state, "buddy-ai-checkin");
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            // 随机签到模式（审查修复）：schtasks 直调同样只跑到期子集（口径同
            // scheduler buddy-ai-checkin 分支）。花名册与轮次内部一致：仅凭证账号；
            // 花名册空 fail-open 保持全量（轮次自身 skipped_empty_pool 豁免）
            let mut uids_filter: Option<Vec<String>> = None;
            let mut skip: Option<serde_json::Value> = None;
            {
                let store = crate::tasks::wb_common::buddy_ai_token_store_load(&state.data_dir);
                let tokens = store
                    .get("tokens")
                    .and_then(serde_json::Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let roster: Vec<String> = crate::commands::workbuddy::buddy_pool_roster(state)
                    .into_iter()
                    .filter(|(id, _, _, _)| {
                        tokens
                            .get(id)
                            .and_then(|r| r.get("access_token"))
                            .and_then(serde_json::Value::as_str)
                            .map(|t| !t.is_empty())
                            .unwrap_or(false)
                    })
                    .map(|(id, _, _, _)| id)
                    .filter(|id| !id.is_empty())
                    .collect();
                if let Some(plan) = crate::tasks::random_checkin::cli_random_plan(
                    state,
                    "buddy-ai-checkin",
                    crate::tasks::random_checkin::PLAT_BUDDY_AI,
                    &roster,
                ) {
                    if plan.due.is_empty() {
                        skip = Some(crate::tasks::random_checkin::skip_payload("Buddy 国际版", &plan, plan.pending_cooldown));
                    } else {
                        uids_filter = Some(plan.due);
                    }
                }
            }
            match skip {
                Some(s) => Ok(s),
                None => match crate::commands::workbuddy::try_acquire_buddy_ai_round() {
                    Ok(_round) => {
                        // runtime=None：CLI 独立进程无网关运行态，打卡到账仅落持久池；
                        // uids_filter：随机模式只跑到期子集，None=随机未开全量
                        let done = buddy_ai_checkin::run_checkin_round(state, None, uids_filter, &mut print_progress);
                    let ok = done.get("ok").and_then(serde_json::Value::as_i64).unwrap_or(0);
                    let already = done
                        .get("already")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    let failed = done
                        .get("failed")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    if failed > 0 {
                        Err(format!(
                            "buddy-ai 打卡：{ok} 成功 / {already} 已完成 / {failed} 失败"
                        ))
                    } else {
                        Ok(done)
                    }
                    }
                    Err(_) => Ok(serde_json::json!({
                        "ok": true,
                        "skipped": "已有 buddy-ai 打卡任务在执行中，本轮跳过",
                        "skipped_busy": true
                    })),
                },
            }
        }
        // Trae JWT 定时续期（issue #27；调度器/CLI 共用批量惰性刷新）
        "trae-renew" => crate::commands::accounts::renew_due_accounts_impl(state),
        // Trae 每日签到：vault 解密全量账号跑单轮
        //（修复 python 直读 checkin_accounts.json 占位文件导致全部「未配置 jwt」的隐性失效）。
        // "trae-checkin" 为调度器任务键别名（对齐上游 98d6c44f：此前仅旧名 "checkin" 可达，
        // --task-run trae-checkin 落入未知任务报错退出，与调度器键名不一致）
        "checkin" | "trae-checkin" => {
            // issue #255：开关关闭时 CLI 计划任务空转（与调度器 enabled() 同源）
            if !state.settings().trae_checkin_enabled {
                let v = cli_checkin_disabled(state, "trae-checkin");
                println!("{}", serde_json::to_string(&v).unwrap_or_default());
                return 0;
            }
            let accounts = crate::vault::load_accounts(state);
            let retry = state.settings().retry.max(0) as u32;
            // 随机签到模式（审查修复）：schtasks 直调同样只跑到期子集（口径同
            // scheduler trae-checkin 分支）；uid 全空 fail-open 保持全量
            let mut round_accounts = accounts.accounts.clone();
            let mut skip: Option<serde_json::Value> = None;
            {
                let uids: Vec<String> = accounts
                    .accounts
                    .iter()
                    .map(|a| a.user_id.clone().unwrap_or_default())
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(plan) = crate::tasks::random_checkin::cli_random_plan(
                    state,
                    "trae-checkin",
                    crate::tasks::random_checkin::PLAT_TRAE,
                    &uids,
                ) {
                    if plan.due.is_empty() {
                        skip = Some(crate::tasks::random_checkin::skip_payload("Trae", &plan, plan.pending_cooldown));
                    } else {
                        let due: std::collections::HashSet<&str> =
                            plan.due.iter().map(|s| s.as_str()).collect();
                        // 空 uid 账号剔除留痕（审查修复，对齐调度器 log_empty_uid_defect
                        // 口径）：CLI 触发时段（GUI 关闭）恰是唯一排障窗口。只统计空
                        // uid——retain 剔除的未到期账号是随机模式常态，混入计数会以
                        // 每次触发频率误报「空 uid 缺陷」
                        let empty_uid = round_accounts
                            .iter()
                            .filter(|a| a.user_id.as_deref().map(str::is_empty).unwrap_or(true))
                            .count();
                        round_accounts.retain(|a| {
                            a.user_id.as_deref().map(|u| due.contains(u)).unwrap_or(false)
                        });
                        if empty_uid > 0 {
                            crate::fs_utils::app_log(
                                &state.data_dir,
                                &format!("[CLI] trae-checkin 随机模式剔除 {empty_uid} 个空 uid 账号（无法参与到期筛选）"),
                            );
                        }
                    }
                }
            }
            match skip {
                Some(s) => Ok(s),
                None => Ok(trae_checkin::run_round(state, &round_accounts, retry, &mut print_progress)),
            }
        }
        // 豆包会话续期巡检（诊断 + 网络续期；schtasks 每日任务走 PS 桥 KeepAlive，此为手动巡检入口）
        "doubao-renew" => doubao_session::run(state, false, None),
        // TRAE 本地登录态捕获（原 device_proxy.py --capture-local 兜底迁移）：
        // MITM 抓不到鉴权头时，解密 TRAE 本地 Cookies + 扫描 leveldb 提取 Cloud-IDE-JWT 写回
        "trae-capture-local" => crate::device_proxy::local_capture::capture_from_local(state),
        // 豆包会话保活（schtasks 直调主 exe；原 PS 桥 KeepAlive 已 Rust 化）：
        // 进度 NDJSON 打印到 stdout（任务日志可查），终态 {"ok":bool}
        "doubao-keepalive" => {
            // 前置检查（issue #147）：无账号/客户端缺失时静默跳过，不拉起客户端；
            // 键名与调度器分支同口径（skipped_empty_pool，3.8.5 审查 M-D 对齐 #15）
            if let Some(reason) = doubao_keepalive_skip_reason(state) {
                Ok(serde_json::json!({ "ok": true, "skipped_empty_pool": reason }))
            } else {
                let sink = crate::switcher::CliSink::new(&state.data_dir);
                crate::switcher::run_action(
                    crate::switcher::RunArgs {
                        action: crate::switcher::Action::KeepAlive,
                        target_app: crate::switcher::TargetApp::Doubao,
                        user_id: None,
                        proxy_port: None,
                        include_indexeddb: false,
                        expected_current_uid: String::new(),
                        machine_id_override: None,
                        device_id_override: None,
                        data_dir: state.data_dir.clone(),
                    },
                    &sink,
                )
                .map(|_| serde_json::json!({ "ok": true }))
            }
        }
        // 刷新全部账号剩余积分：按积分包 CycleStartTime 归日口径重算 credits_daily
        // 快照（今日 earned + API 可见历史修正），无需启动 GUI。
        // runtime=None：CLI 独立进程，不存在网关运行态
        "refresh-credits" => {
            crate::commands::accounts::refresh_remaining_credits_impl(state, None)
                .map(|n| serde_json::json!({ "refreshed": n, "snapshot": "credits_daily.json" }))
        }
        // WorkBuddy 积分与 Token 数据同步（调度器 wb-credits-snapshot 同款；runtime=None：
        // CLI 独立进程无网关运行态，仅落库不做运行池三键拨新，对齐 qoder-credits-snapshot）。
        // 此前缺臂，--task-run 落入未知任务报错退出（调度器键名均有 CLI 触达口径先例）
        "wb-credits-snapshot" => {
            crate::commands::workbuddy::wb_credits_snapshot_task(state, None).and_then(|parsed| {
                // token 统计沿用结果级缓存（fresh=false，对齐调度器同名分支口径）
                let token_files =
                    crate::commands::workbuddy_stats::workbuddy_token_stats_impl(state, false)
                        .get("files_scanned")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                let usage =
                    match crate::commands::workbuddy::workbuddy_usage_official_all_impl(state, true) {
                        Ok(_) => "已刷新",
                        Err(_) => "跳过（无可用凭证或拉取失败）",
                    };
                Ok(serde_json::json!({
                    "ok": true,
                    "accounts": parsed.get("accounts").and_then(serde_json::Value::as_array).map(|a| a.len()).unwrap_or(0),
                    "token_files": token_files,
                    "usage": usage,
                }))
            })
        }
        // Trae 积分数据同步：与 `--task-run refresh-credits` 同款（runtime=None）；
        // 调度器键名 trae-credits-snapshot 此前无 CLI 臂
        "trae-credits-snapshot" => {
            crate::commands::accounts::refresh_remaining_credits_impl(state, None)
                .map(|n| serde_json::json!({ "ok": true, "refreshed": n }))
        }
        // Trae 模型列表同步：官网配置接口（batch_get_detail_param，不消耗积分）；
        // 无账号时静默跳过不计失败（对齐调度器同名分支）
        "trae-models-sync" => {
            let accounts = crate::vault::load_accounts(state);
            if accounts.accounts.is_empty() {
                Ok(serde_json::json!({ "ok": true, "skipped": "无 Trae 账号" }))
            } else {
                crate::api_server::models_sync::fetch_official(&state.data_dir, accounts)
                    .map(|list| serde_json::json!({ "ok": true, "models": list.len() }))
            }
        }
        // WorkBuddy 上游模型目录同步：wb_upstream_accounts 取一次共用（判空跳过 +
        // impl 首账号）；无凭证账号静默跳过不计失败（对齐调度器同名分支）
        "wb-catalog-sync" => {
            let accounts = crate::commands::workbuddy::wb_upstream_accounts(state);
            if accounts.is_empty() {
                Ok(serde_json::json!({ "ok": true, "skipped": "无可用 WB 账号凭证" }))
            } else {
                crate::commands::api_server::wb_catalog_sync_impl(&state.data_dir, &accounts)
                    .map(|n| serde_json::json!({ "ok": true, "models": n }))
            }
        }
        // Trae 消耗明细同步（issue #61；调度器/CLI 共用；无账号跳过，全部账号拉取失败返 Err）
        "trae-usage-sync" => {
            let accounts = crate::vault::load_accounts(state);
            if accounts.accounts.is_empty() {
                Ok(serde_json::json!({ "ok": true, "skipped": "无 Trae 账号" }))
            } else {
                crate::commands::usage_history::usage_history_fetch_impl(state, true)
                    .map(|r| serde_json::json!({ "ok": true, "accounts": r.accounts.len() }))
            }
        }
        // Qoder 会话流水定时合并（调度器/CLI 共用；纯本地 SQLite 无网络，幂等）。
        // 不注册 schtasks——本地任务无「应用未启动也要跑」诉求，CLI 入口仅供手工触发/排查。
        // 保留天数与调度器同源：读 settings.qoder_sessions_compact_days（审查 F12），
        // 硬编码默认值会让「用户改了保留窗」后 CLI 手工触发按旧 3 天合并
        "qoder-sessions-compact" => {
            let days = qoder_sessions_compact_days(state);
            crate::store::docs::qoder_sessions_compact(&crate::store::db(&state.data_dir), days)
                .map(|(merged, deleted)| {
                    serde_json::json!({ "ok": true, "merged": merged, "deleted": deleted, "days": days })
                })
        }
        other => {
            eprintln!("未知任务: {other}");
            println!("{}", serde_json::json!({"ok": false, "error": format!("未知任务: {other}")}));
            return 1;
        }
    };
    match result {
        Ok(v) => {
            println!("{}", serde_json::to_string(&v).unwrap_or_default());
            // 审查修复 2026-12-01（L-1）：diag 任务把真实退出码装在 {"exit": n} 里
            // 透传（诊断未开=1、无账号/落盘失败≠0）——统一收尾此前恒返 0，
            // `--task-run codearts-diag` 的调用方无法感知失败
            if let Some(exit) = v.get("exit").and_then(serde_json::Value::as_i64) {
                return exit.clamp(0, 255) as i32;
            }
            0
        }
        Err(e) => {
            println!("{}", serde_json::json!({"ok": false, "error": e}));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_proxy_url_for_log;

    #[test]
    fn proxy_log_sanitizer_strips_credentials() {
        // 基本形态：user:pass 内嵌凭证不回显
        assert_eq!(
            sanitize_proxy_url_for_log("http://alice:s3cret@proxy.example.com:8080"),
            "http://proxy.example.com:8080"
        );
        // 密码含 '@'：取最后一个 '@' 之后
        assert_eq!(
            sanitize_proxy_url_for_log("http://alice:p@ss@proxy.example.com"),
            "http://proxy.example.com"
        );
        // 无凭证原样返回
        assert_eq!(
            sanitize_proxy_url_for_log("socks5://proxy.example.com:1080"),
            "socks5://proxy.example.com:1080"
        );
        // 无 scheme 仅凭证段
        assert_eq!(
            sanitize_proxy_url_for_log("user:pass@10.0.0.1"),
            "10.0.0.1"
        );
    }

    /// issue #255：CLI 计划任务关开关跳过负载——ok=true（schtasks 退出码 0 不误报
    /// 计划任务失败）+ skipped_disabled 显式标记（区分 busy/随机/空池跳过，排查可见）
    #[test]
    fn cli_checkin_disabled_payload_shape() {
        let v = super::cli_checkin_disabled_payload();
        assert_eq!(v.get("ok").and_then(serde_json::Value::as_bool), Some(true));
        assert_eq!(
            v.get("skipped_disabled").and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            v.get("skipped").and_then(serde_json::Value::as_str),
            Some("未开启自动签到，本轮跳过")
        );
    }
}
