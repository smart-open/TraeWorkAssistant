//! CN 区 Turing 设备令牌（`X-Device-Token`）获取（issue #312 批）。
//!
//! ## 背景（workbuddy-to-dsh Discussions #42，2026-12-20 实证；issue #312 同症状）
//!
//! 官方 WorkBuddy 5.13.2 起聊天/模型请求携带约 1.1~1.3KB 的 `x-device-token`：
//! 由客户端自带 `native/turing-sdk` 原生模块采集设备信息 → XXTEA 加密 →
//! `tdid.m.qq.com/tmf` 服务端签发（`v3:` 前缀），约 5 分钟轮换，本地无持久化、
//! 不可离线伪造。**不带该头的 CN 请求会被上游「先放行一次、随后吊销整条会话」**
//! （`401/12153 invalid_grant: refresh token revoked`），并可能连带官方桌面端
//! 被踢下线——旧注释「CN 绝不发 X-Device-Token」的实证前提（5.8.3 形态）已过期。
//!
//! ## 实现策略（对齐 workbuddy-to-dsh v1.27.0 桥接方案）
//!
//! - 原生模块（`turing_sdk.node` + `TuringShieldSDK.dll`）从**本机已安装的
//!   WorkBuddy 客户端**读取（不随包分发闭源二进制），经短生命周期 Node 子进程
//!   调用（N-API 只能由 Node 加载，Rust 无法直连）；子进程崩溃/超时不拖垮网关。
//! - **成功才附带**：SDK 缺失/加载失败/超时一律回落「不附带该头」的既有形态
//!   （零行为回归，不存在伪造 token 的风控面）。
//! - 令牌**仅驻内存**：不落盘、不进日志（日志只记长度与状态转换）；默认 4 分钟
//!   主动刷新（低于官方 5min 有效期留裕量），失败沿用 5min 有效期内旧值并按
//!   60s 退避重试；结构性失败（无客户端/无 node/SDK 挂死）按 1h 退避。
//! - **variant 守卫**：SDK 的 `turing-sdk-variant.json` 必须为 `domestic`
//!   （本机国际版 bundle 实证为 `overseas`，oversea 令牌配 CN 端点属风控面）；
//!   文件缺失/不可解析放行（兼容旧版 SDK），明确非 domestic 一律 fail-closed。
//! - 逃生门：`AIWORK_WB_DEVICE_TOKEN=off`（或 0/false/no）整体关闭；
//!   `AIWORK_WB_TURING_SDK_DIR` 显式指定 SDK 目录（值也可以是安装根）；
//!   非标准布局下可用 `AIWORK_WB_TURING_CHANNEL_ID` /
//!   `AIWORK_WB_TURING_PRODUCT_VERSION` 显式提供 SDK configure 参数
//!   （不提供则按 bundle 解析，解析失败回落官方默认值）；
//!   `AIWORK_WB_NODE_PATH` 显式指定 Node 运行时（指向不存在/非文件路径时
//!   静默回落 PATH 解析的 "node"）。
//! - UA 的 `CLI/<v>` 段（issue #312 P1-2）同样从客户端 bundle 解析
//!   （`cli/package.json`，顶层 `version` 可能是 `0.0.0` 占位、真值在
//!   `publishConfig.customPackage.version`），解析失败回落编译期常量。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// 主动刷新周期：令牌龄达到该值即触发取数刷新（早于官方 5min 有效期留裕量）。
/// 必须严格小于 TOKEN_MAX_AGE_SECS——否则快路径失效后回落路径永远拿不到
/// 旧值（缓存龄已 ≥ 刷新阈值 > 沿用上限），单测锁定该不变量
const REFRESH_INTERVAL_SECS: u64 = 240;
/// 刷新失败后旧令牌最长沿用时长（超过则宁可缺头不附带陈旧令牌）：以官方签发
/// 约 5min 有效期为上界——回落只沿用有效期内的旧值，绝不附带过期令牌
///（issue #312；600→240 的中间态曾使沿用回落整条不可达，审查修复）
const TOKEN_MAX_AGE_SECS: u64 = 300;
/// 单次取令牌超时（与子进程内看门狗一致）
const FETCH_TIMEOUT_MS: u64 = 15_000;
/// 瞬态失败退避
const FAIL_BACKOFF_SECS: u64 = 60;
/// 结构性失败（无客户端 / 无 node）退避
const STRUCTURAL_RETRY_SECS: u64 = 3600;
/// 失败日志防刷屏：同类失败至少间隔
const FAIL_LOG_MIN_INTERVAL_SECS: u64 = 1800;

const DEFAULT_CHANNEL_ID: i64 = 109144;
/// product.json 解析不到时的 productVersion 兜底（与官方 5.13 形态对齐的保守值，
/// 仅用于 SDK configure 参数，不影响请求头）
const FALLBACK_PRODUCT_VERSION: &str = "5.9.3";

/// 取令牌子进程允许继承的环境变量白名单（不含 NODE_OPTIONS / 任意业务密钥）；
/// turing_sdk.node 加载 TuringShieldSDK.dll 与 WinHTTP 需要 SystemRoot 等
const WORKER_ENV_ALLOW: &[&str] = &[
    "PATH",
    "SystemRoot",
    "ComSpec",
    "TEMP",
    "TMP",
    "LOCALAPPDATA",
    "APPDATA",
    "USERPROFILE",
    "SystemDrive",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "HOMEDRIVE",
    "HOMEPATH",
    "PATHEXT",
    "windir",
    "OS",
];

/// 取令牌子进程脚本（CJS，与 workbuddy-to-dsh turing-device-worker 同款协议）：
/// stdout 仅输出一行 JSON `{"ok":true,"token":"v3:…"}`；退出码 0 成功 /
/// 1 SDK 不可用 / 2 取令牌失败 / 3 看门狗超时。任何情况下 token 不进 stderr。
const WORKER_SCRIPT: &str = r#"(function(){
const fs=require('fs'),path=require('path');
const s=(process.env.TURING_SDK_DIR||'').trim();
const t=Number.parseInt(process.env.TURING_TIMEOUT_MS||'',10)||15000;
let done=false,wd=null;
function fin(c,o){if(done)return;done=true;if(wd)clearTimeout(wd);try{process.stdout.write(JSON.stringify(o)+'\n',function(){process.exit(c);});}catch(e){process.exit(c);}}
wd=setTimeout(function(){fin(3,{ok:false,reason:'timeout'});},t);
try{
 const entry=fs.existsSync(path.join(s,'index.cjs'))?s:path.join(s,'build','Release','turing_sdk.node');
 const sdk=require(entry);
 const sup=(typeof sdk.isSupported==='function')?sdk.isSupported():true;
 if(!sup){fin(1,{ok:false,reason:'unsupported'});return;}
 const ch=Number.parseInt(process.env.TURING_CHANNEL_ID||'109144',10);
 const pv=process.env.TURING_PRODUCT_VERSION||'5.9.3';
 const pn=process.env.TURING_PRODUCT_NAME||'WorkBuddy';
 sdk.configure(ch,pn,pv,false);
 Promise.resolve(sdk.fetchDeviceToken({usingCachedMessage:true,includesOutdatedMessage:true,includesDeviceInfo:true,timeoutMs:Math.max(1000,t-2000)}))
  .then(function(v){const raw=(typeof v==='string')?v:(v&&(v.token||v.deviceToken))||'';const tok=String(raw).trim();if(!tok){fin(2,{ok:false,reason:'empty'});return;}fin(0,{ok:true,token:tok});})
  .catch(function(e){fin(2,{ok:false,reason:'fetch-failed',message:String(e&&e.message||e).slice(0,300)});});
}catch(e){fin(1,{ok:false,reason:'load-failed',message:String(e&&e.message||e).slice(0,300)});}
})();
"#;

/// 令牌缓存：快路径读锁直返（绝不阻塞请求热路径），取数成功后写锁更新
static TOKEN_CACHE: RwLock<Option<(String, Instant)>> = RwLock::new(None);
/// 取数锁：同一时刻至多一个线程执行子进程取数（含 15s 看门狗窗口）；
/// try_lock 失败 = 他方正在刷新 → 沿用旧值/缺头，不排队不阻塞
static FETCH_LOCK: Mutex<()> = Mutex::new(());
/// 失败退避与日志防刷屏状态（仅在持 FETCH_LOCK 期间访问）
static FAIL_STATE: Mutex<FailState> = Mutex::new(FailState {
    last_fail: None,
    last_fail_logged: None,
    last_result_was_fail: true,
});

struct FailState {
    /// 最近一次失败：(时刻, 是否结构性失败)
    last_fail: Option<(Instant, bool)>,
    /// 最近一次失败落日志时刻（防刷屏）
    last_fail_logged: Option<Instant>,
    /// 上次取数结果（true=失败）：仅状态翻转时落日志——成功日志若每次都落，
    /// 5min 刷新周期 = 288 条/天刷屏 app.log（审查修复 R11）
    last_result_was_fail: bool,
}

/// 当前可用设备令牌（CN 区 chat 头附带用）。测试构建恒 None（头形态断言保持
/// 确定性）；关闭开关打开、SDK 不可用、退避期内均回落 None（= 不附带，既有形态）。
///
/// 并发语义（审查修复 R1）：快路径新鲜令牌走读锁零阻塞直返；令牌过期时抢取数锁
/// 执行子进程取数（最长约 19s：15s 看门狗 + 2×2s 汇合窗口）——他方刷新中
/// try_lock 失败的并发请求**不阻塞**、不重复 spawn，沿用 ≤5min 有效期内旧值
///（无旧值则缺头）。这保证取数窗口内其余请求不会被拖出取数时长的 TTFB 尖刺。
pub(crate) fn current_token() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    if device_token_disabled() {
        return None;
    }
    // 快路径：缓存新鲜（读锁，零阻塞）
    if let Some(tok) = cached_token(REFRESH_INTERVAL_SECS) {
        return Some(tok);
    }
    // 取数路径：抢取数锁；他方刷新中 → 沿用 ≤5min 有效期内旧值（缺头不裸奔的前提是有旧值）
    let fetch_guard = match FETCH_LOCK.try_lock() {
        Ok(g) => Some(g),
        // 锁中毒恢复后继续取数（与本文件其余锁的容毒口径一致）：把 PoisonError
        // 误判为「他方刷新中」会导致此后恒缺头、永不重试（审查修复）
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    let Some(_fetch_guard) = fetch_guard else {
        return cached_token(TOKEN_MAX_AGE_SECS);
    };
    // 持锁双检：他方刚刷新落缓存则直接复用
    if let Some(tok) = cached_token(REFRESH_INTERVAL_SECS) {
        return Some(tok);
    }
    let mut fail = FAIL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    // 退避期内：不重试（结构性失败退避更长）
    if let Some((at, structural)) = fail.last_fail {
        let backoff = if structural { STRUCTURAL_RETRY_SECS } else { FAIL_BACKOFF_SECS };
        if at.elapsed() < Duration::from_secs(backoff) {
            return cached_token(TOKEN_MAX_AGE_SECS);
        }
    }
    match fetch_fresh() {
        Ok(tok) => {
            *TOKEN_CACHE.write().unwrap_or_else(|e| e.into_inner()) =
                Some((tok.clone(), Instant::now()));
            fail.last_fail = None;
            // 防刷屏：仅「失败 → 恢复成功」的翻转落一条
            if fail.last_result_was_fail {
                fail.last_result_was_fail = false;
                log_state(true, tok.len(), None);
            }
            Some(tok)
        }
        Err((msg, structural)) => {
            fail.last_fail = Some((Instant::now(), structural));
            // 防刷屏：进入失败态立即落一条；持续失败至少间隔 FAIL_LOG_MIN_INTERVAL_SECS
            let should_log = fail.last_result_was_fail
                || fail
                    .last_fail_logged
                    .map(|t| t.elapsed() >= Duration::from_secs(FAIL_LOG_MIN_INTERVAL_SECS))
                    .unwrap_or(true);
            if should_log {
                fail.last_fail_logged = Some(Instant::now());
                log_state(false, 0, Some(&msg));
            }
            fail.last_result_was_fail = true;
            cached_token(TOKEN_MAX_AGE_SECS)
        }
    }
}

/// 缓存中取 `max_age` 内的令牌；无缓存或已超龄 → None（不附带陈旧头）
fn cached_token(max_age_secs: u64) -> Option<String> {
    let cache = TOKEN_CACHE.read().unwrap_or_else(|e| e.into_inner());
    let (tok, at) = cache.as_ref()?;
    (at.elapsed() < Duration::from_secs(max_age_secs)).then(|| tok.clone())
}

fn device_token_disabled() -> bool {
    matches!(
        std::env::var("AIWORK_WB_DEVICE_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// 结构化失败：(消息, 是否结构性)。结构性失败（无客户端/无 node/SDK 不支持）
/// 按 1h 退避；瞬态失败（超时/取令牌失败）按 60s 退避并沿用旧值。
type FetchErr = (String, bool);

fn fetch_fresh() -> Result<String, FetchErr> {
    let sdk_dir = locate_sdk_dir().ok_or((
        "未找到本机 WorkBuddy turing-sdk（客户端未安装或非默认布局）".to_string(),
        true,
    ))?;
    // 显式覆盖优先（扁平 SDK 目录布局下 resources_dir_of 会错位，审查修复）：
    // AIWORK_WB_TURING_CHANNEL_ID / AIWORK_WB_TURING_PRODUCT_VERSION 允许用户
    // 在非标准布局时显式提供 SDK configure 参数，不提供则按 bundle 解析/兜底
    let product_version = std::env::var("AIWORK_WB_TURING_PRODUCT_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| product_version_of(&sdk_dir));
    let channel_id = std::env::var("AIWORK_WB_TURING_CHANNEL_ID")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or_else(|| channel_id_of(&sdk_dir));
    spawn_token_fetch(&sdk_dir, &product_version, channel_id)
}

/// node 可执行文件：`AIWORK_WB_NODE_PATH` 显式指定优先（指向不存在/非文件的
/// 路径时静默回落 PATH 的 "node"），否则交由 PATH 解析
fn node_exe() -> String {
    if let Ok(p) = std::env::var("AIWORK_WB_NODE_PATH") {
        let p = p.trim().to_string();
        if !p.is_empty() && Path::new(&p).is_file() {
            return p;
        }
    }
    "node".to_string()
}

/// 管道 drain 上限（字节）：正常令牌 ~1.1~1.3KB，留足余量（含 SDK 向 stdout
/// 打杂讯的形态）同时防异常输出占满内存；达到上限即停止读取，截断发生在
/// JSON 行中间会导致该次取数判瞬态失败重试（可接受）
const PIPE_DRAIN_MAX_BYTES: u64 = 128 * 1024;
/// 子进程退出后汇合 reader 线程的最长等待（防孙进程继承句柄导致 EOF 永不到达）
const PIPE_JOIN_TIMEOUT_SECS: u64 = 2;

/// 后台排空子进程管道（审查修复：原实现在子进程存活期间完全不读 stdout/stderr，
/// 管道写满即死锁；超时后 read_to_string 等 EOF 也可能因孙进程继承句柄而无界阻塞）。
/// 已知权衡：若 SDK 派生的孙进程继承管道写端且长期存活，drain 线程会在
/// read_to_end 上滞留（仅超时路径可触发、内存有 take 上界）；不引入 Job Object
/// 收容，避免为极低频场景扩大依赖面
fn drain_pipe<R: Read + Send + 'static>(r: R, tx: std::sync::mpsc::Sender<String>) {
    let mut buf = Vec::new();
    let _ = r.take(PIPE_DRAIN_MAX_BYTES).read_to_end(&mut buf);
    let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
}

fn recv_pipe(tx: &std::sync::mpsc::Receiver<String>, deadline: Instant) -> String {
    let wait = deadline.saturating_duration_since(Instant::now());
    tx.recv_timeout(wait).unwrap_or_default()
}

/// 定位同安装目录下的官方 Electron 主进程（`WorkBuddy-app.exe` / `WorkBuddy.exe`）：
/// 用 `ELECTRON_RUN_AS_NODE=1` 以 Node 模式跑官方 Electron，既能避开对系统 PATH node 的
/// 依赖（GUI 子系统二进制本身不分配控制台），又能保证 Node 运行时版本与官方 SDK 宿主一致。
fn electron_exe_for_sdk(sdk_dir: &Path) -> Option<PathBuf> {
    let res = resources_dir_of(sdk_dir)?;
    let ver_dir = res.parent()?;
    for name in ["WorkBuddy-app.exe", "WorkBuddy.exe"] {
        let p = ver_dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn spawn_token_fetch(sdk_dir: &Path, product_version: &str, channel_id: i64) -> Result<String, FetchErr> {
    // 显式 AIWORK_WB_NODE_PATH 优先；未指定时优先用官方客户端 Electron 宿主，回落 PATH node
    let explicit_node = std::env::var("AIWORK_WB_NODE_PATH")
        .ok()
        .map(|p| PathBuf::from(p.trim()))
        .filter(|p| p.is_file());
    let (runtime_exe, is_electron) = if let Some(p) = explicit_node {
        (p, false)
    } else if let Some(p) = electron_exe_for_sdk(sdk_dir) {
        (p, true)
    } else {
        (PathBuf::from(node_exe()), false)
    };
    let mut cmd = std::process::Command::new(&runtime_exe);
    cmd.arg("-e").arg(WORKER_SCRIPT);
    // 固定 CWD 到受信任的客户端 SDK 目录（Windows DLL 搜索顺序中 CWD 优先于 PATH，
    // 避免从网关进程继承的任意工作目录加载同名 TuringShieldSDK.dll）
    cmd.current_dir(sdk_dir);
    // CREATE_NO_WINDOW（0x08000000）：GUI 宿主内拉起 console 子系统 node.exe 若不显式声明，
    // 每 4 分钟令牌过期重取都会弹出黑色控制台窗口（全项目此前唯独此处漏加该标志）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    // 环境白名单（不含 NODE_OPTIONS / 业务密钥）
    cmd.env_clear();
    for k in WORKER_ENV_ALLOW {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    if is_electron {
        cmd.env("ELECTRON_RUN_AS_NODE", "1");
        cmd.env("ELECTRON_NO_ATTACH_CONSOLE", "1");
    }
    // 不写入系统钥匙串，避免代理侧 SDK 调用改动桌面端凭据存储
    cmd.env("TURING_KEYCHAIN_STORAGE", "0");
    cmd.env("TURING_SDK_DIR", sdk_dir.as_os_str());
    cmd.env("TURING_CHANNEL_ID", channel_id.to_string());
    cmd.env("TURING_PRODUCT_NAME", "WorkBuddy");
    cmd.env("TURING_PRODUCT_VERSION", product_version);
    cmd.env("TURING_TIMEOUT_MS", FETCH_TIMEOUT_MS.to_string());
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| (format!("Node 子进程启动失败（PATH 无 node？）: {e}"), true))?;
    // 立即起线程排空两条管道：子进程被 try_wait 轮询期间即可持续写出，不因缓冲满而挂死
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || drain_pipe(out, out_tx));
    }
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || drain_pipe(err, err_tx));
    }
    // 父进程看门狗：到点杀子进程（原生模块永不返回时不拖垮网关）
    let start = Instant::now();
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if start.elapsed() >= Duration::from_millis(FETCH_TIMEOUT_MS) {
                    // 收尾前再查一次：子进程可能恰在边界自然退出——此时 kill 落空、
                    // wait 拿到真实退出码；无条件置 timed_out 会把瞬态失败 JSON
                    // 错归结构性 1h 退避（审查修复）
                    match child.try_wait() {
                        Ok(Some(status)) => exit_code = status.code(),
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            timed_out = true;
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err((format!("Node 子进程等待失败: {e}"), true));
            }
        }
    }
    // stdout/stderr 各自独立的汇合窗口：共用同一截止时刻会让后汇合的一条被
    // 前一条用满窗口后立即超时丢失（审查修复）
    let stdout = recv_pipe(&out_rx, Instant::now() + Duration::from_secs(PIPE_JOIN_TIMEOUT_SECS));
    let stderr = recv_pipe(&err_rx, Instant::now() + Duration::from_secs(PIPE_JOIN_TIMEOUT_SECS));
    parse_worker_output(&stdout, &stderr, timed_out, exit_code)
}

/// 子进程输出解析（纯函数便于单测）：stdout 逐行找 worker JSON；无合法 JSON 且
/// 退出码非零（原生 DLL 崩溃/OOM）归结构性失败，附净化后的 stderr 便于诊断
fn parse_worker_output(
    stdout: &str,
    stderr: &str,
    timed_out: bool,
    exit_code: Option<i32>,
) -> Result<String, FetchErr> {
    let mut last_err_msg = if timed_out {
        "看门狗超时（15s 无响应，已杀子进程）".to_string()
    } else {
        "子进程未输出令牌".to_string()
    };
    let mut last_reason = String::new();
    let mut parsed_any = false;
    // 逐行找 `{"ok":true,...,"token":...}`（防御 stderr 混入无碍——只读 stdout）
    for line in stdout.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        parsed_any = true;
        if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
            let tok = v.get("token").and_then(serde_json::Value::as_str).unwrap_or("").trim();
            if is_plausible_token(tok) {
                return Ok(tok.to_string());
            }
            last_err_msg = "子进程返回空/异常形态令牌".to_string();
        } else {
            last_reason = v.get("reason").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
            last_err_msg = format!(
                "turing-sdk 取令牌失败（{}）",
                v.get("message").and_then(serde_json::Value::as_str).unwrap_or(
                    if last_reason.is_empty() { "unknown" } else { &last_reason }
                )
            );
        }
    }
    let stderr_hint = {
        let s = stderr.trim();
        if s.is_empty() {
            String::new()
        } else {
            format!("；stderr: {}", crate::fs_utils::sanitize_upstream_body_for_log(s))
        }
    };
    if !parsed_any && !timed_out && exit_code.is_some_and(|c| c != 0) {
        return Err((
            format!("Node 子进程异常退出（code={}）{}", exit_code.unwrap_or(-1), stderr_hint),
            true,
        ));
    }
    if !parsed_any && !stderr_hint.is_empty() {
        last_err_msg.push_str(&stderr_hint);
    }
    // 结构性分类按 worker 协议的 reason 字段（审查修复 R3，不用 message 子串——
    // load-failed 的 message 是错误文本本身）：load-failed/unsupported 归结构性；
    // 父进程超时（SDK 挂死）归结构性；SDK 内部超时/fetch-failed/empty 属瞬态
    Err((last_err_msg, worker_failure_structural(timed_out, &last_reason)))
}

/// 失败是否结构性（纯函数便于单测）：结构性按 1h 退避，瞬态按 60s 退避
fn worker_failure_structural(timed_out: bool, reason: &str) -> bool {
    timed_out || matches!(reason, "load-failed" | "unsupported")
}

/// 令牌形态 sanity：`v3:` 前缀、长度合理、仅 ASCII 可打印字符（防 HTTP 头注入）
fn is_plausible_token(tok: &str) -> bool {
    // 真机 v3 令牌随软件清单体量在 ~1.2KB–30KB 间波动，上限对齐社区 64KiB 口径
    tok.starts_with("v3:")
        && (100..=65_536).contains(&tok.len())
        && tok.chars().all(|c| c.is_ascii_graphic())
}

// ── 客户端 bundle 定位 ──────────────────────────────────────────────

/// turing-sdk 目录定位：显式覆盖 → 本机已安装客户端 bundle 内枚举。
/// 兼容 5.13+ 版本化布局（`versions\<ver>\resources\app.asar.unpacked\native\turing-sdk`）
/// 与旧根目录布局（`<root>\resources\...`）。所有命中均须通过 variant 守卫
///（[`sdk_variant_allows`]）：CN 端点只接受 domestic（审查修复 R2）。
fn locate_sdk_dir() -> Option<PathBuf> {
    // 显式覆盖：值可以是 SDK 目录本身，也可以是安装根（同样过 variant 守卫——
    // oversea 令牌配 CN 端点 channelId/product 不匹配，属风控面，不因显式指定放行）
    if let Ok(d) = std::env::var("AIWORK_WB_TURING_SDK_DIR") {
        let p = PathBuf::from(d.trim());
        if !p.as_os_str().is_empty() {
            // 显式覆盖同样要求原生 .node 存在（与自动发现统一口径，防指向残缺目录
            // 后每 60s 反复 load-failed）
            if sdk_binding_present(&p) && sdk_variant_allows(&p) {
                return Some(p);
            }
            let nested =
                p.join("resources").join("app.asar.unpacked").join("native").join("turing-sdk");
            if sdk_binding_present(&nested) && sdk_variant_allows(&nested) {
                return Some(nested);
            }
        }
    }
    // 复用 wb_upstream 的 CN 客户端 exe 全候选链（settings 自定义路径 → 默认路径
    // → 注册表卸载键，审查修复 R12：不得只扫默认路径），从 exe 所在目录向上逐层
    // 找 resources\app.asar.unpacked\native\turing-sdk。
    // 遍历全部候选：本机可并存 WorkBuddy/WorkBuddyCN 双安装根，不得只试首个命中
    for exe in crate::api_server::wb_upstream::exe_candidates_all(false) {
        let exe = PathBuf::from(exe);
        let mut dir = exe.parent().map(Path::to_path_buf);
        for _ in 0..3 {
            let Some(d) = dir else { break };
            let cand = d
                .join("resources")
                .join("app.asar.unpacked")
                .join("native")
                .join("turing-sdk");
            if sdk_binding_present(&cand) && sdk_variant_allows(&cand) {
                return Some(cand);
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    None
}

/// variant 守卫（审查修复 R2）：CN 端点只接受 domestic variant——本机国际版
/// bundle 实证 `{"variant":"overseas"}`，oversea SDK 的 tmf 端点/产品族与 CN 不匹配。
/// variant 文件缺失或不可解析 → 放行（兼容无 variant 文件的旧版 SDK）；明确标注
/// 非 domestic → 拒（fail-closed，宁缺头不附带跨 variant 令牌）
/// 原生绑定存在性：部分国内分发包只有 `build/Release/turing_sdk.node` 而无 `index.cjs`
/// 垫片，二者满足其一即可直接加载
fn sdk_binding_present(sdk_dir: &Path) -> bool {
    sdk_dir.join("build/Release/turing_sdk.node").is_file()
}

fn sdk_variant_allows(sdk_dir: &Path) -> bool {
    for rel in ["turing-sdk-variant.json", "build/Release/turing-sdk-variant.json"] {
        let s = std::fs::read_to_string(sdk_dir.join(rel)).ok();
        if !variant_allows(s.as_deref()) {
            return false;
        }
    }
    true
}

/// variant 判定（纯函数便于单测）
fn variant_allows(json: Option<&str>) -> bool {
    match json {
        None => true,
        Some(s) => serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .and_then(|v| v.get("variant").and_then(serde_json::Value::as_str).map(str::to_string))
            .map(|v| v == "domestic")
            .unwrap_or(true),
    }
}

/// SDK 目录向上三层 = 客户端 `resources` 目录
fn resources_dir_of(sdk_dir: &Path) -> Option<PathBuf> {
    sdk_dir.ancestors().nth(3).map(Path::to_path_buf)
}

/// productVersion（SDK configure 参数）：`install-manifest.json` 的 `appVersion`
/// → bundle 主进程 PE 版本（legacy 安装无 manifest，审查修复 R4）→ 常量兜底
fn product_version_of(sdk_dir: &Path) -> String {
    let Some(res) = resources_dir_of(sdk_dir) else {
        return FALLBACK_PRODUCT_VERSION.to_string();
    };
    if let Ok(s) = std::fs::read_to_string(res.join("install-manifest.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
            if let Some(ver) = v.get("appVersion").and_then(serde_json::Value::as_str) {
                let ver = ver.trim();
                if !ver.is_empty() {
                    return ver.to_string();
                }
            }
        }
    }
    // legacy 根目录布局无 install-manifest.json：主进程与 resources 同级
    for name in ["WorkBuddy-app.exe", "WorkBuddy.exe"] {
        let Some(exe) = res.parent().map(|d| d.join(name)) else {
            break;
        };
        if exe.is_file() {
            if let Some(v) = crate::pe_version::product_or_file_version(&exe.to_string_lossy()) {
                if !v.is_empty() {
                    return v;
                }
            }
        }
    }
    FALLBACK_PRODUCT_VERSION.to_string()
}

/// channelId（SDK configure 参数）：客户端 `cli/product.json` 的
/// `turingSdk.channelId` → 官方默认 109144
fn channel_id_of(sdk_dir: &Path) -> i64 {
    if let Some(res) = resources_dir_of(sdk_dir) {
        let pj = res.join("app.asar.unpacked").join("cli").join("product.json");
        if let Ok(s) = std::fs::read_to_string(&pj) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                if let Some(id) = v.pointer("/turingSdk/channelId").and_then(serde_json::Value::as_i64)
                {
                    return id;
                }
            }
        }
    }
    DEFAULT_CHANNEL_ID
}

// ── UA CLI 版本解析（issue #312 P1-2） ──────────────────────────────

/// 客户端内置 agent CLI 版本（UA 第三段 `CLI/<v>`）：bundle 内
/// `cli/package.json`。顶层 `version` 可能是 `0.0.0` 占位符，真值在
/// `publishConfig.customPackage.version`（官方怪癖，dsh-workbuddy-bridge 同款处理）。
/// 测试构建恒 None（回落编译期常量，头形态断言保持确定性）。
pub(crate) fn resolve_cli_version() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let sdk_dir = locate_sdk_dir()?;
    let res = resources_dir_of(&sdk_dir)?;
    let pkg = res.join("app.asar.unpacked").join("cli").join("package.json");
    let s = std::fs::read_to_string(pkg).ok()?;
    parse_cli_version(&s)
}

/// 从 cli/package.json 文本解析 CLI 版本（纯函数便于单测）：
/// 顶层有效非占位 `version` 优先，否则 `publishConfig.customPackage.version`；
/// 均无效 → None（调用方回落编译期常量，不编造值）
pub(crate) fn parse_cli_version(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let top = v.get("version").and_then(serde_json::Value::as_str).unwrap_or("");
    if top != "0.0.0" && valid_cli_version(top) {
        return Some(top.to_string());
    }
    let custom = v
        .pointer("/publishConfig/customPackage/version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if valid_cli_version(custom) {
        return Some(custom.to_string());
    }
    None
}

/// CLI 版本形态校验：`N.N.N` 或 `N.N.N-pre.x`；拒绝空白/CR/LF（防 UA 头注入）
pub(crate) fn valid_cli_version(s: &str) -> bool {
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let core = s.split('-').next().unwrap_or(s);
    let segs: Vec<&str> = core.split('.').collect();
    segs.len() == 3
        && segs.iter().all(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit()))
}

// ── 日志（仅状态转换，绝不落 token 内容） ────────────────────────────

fn log_state(ok: bool, token_len: usize, err: Option<&str>) {
    let Some(dir) = crate::api_server::wb_upstream::fp_data_dir() else {
        return;
    };
    let msg = if ok {
        format!("wb 设备令牌：获取成功（len={token_len}，4min 缓存到期自动刷新，仅内存）")
    } else {
        format!(
            "wb 设备令牌：不可用（{}）——CN chat 不附带 x-device-token（回落既有形态），稍后自动重试",
            crate::fs_utils::sanitize_upstream_body_for_log(err.unwrap_or("未知原因"))
        )
    };
    crate::fs_utils::app_log(dir, &msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_version_prefers_top_level_valid() {
        assert_eq!(parse_cli_version(r#"{"name":"@genie/agent-cli","version":"2.185.0"}"#).as_deref(), Some("2.185.0"));
        // 顶层 0.0.0 占位 → 回落 publishConfig.customPackage.version
        assert_eq!(
            parse_cli_version(r#"{"version":"0.0.0","publishConfig":{"customPackage":{"version":"2.185.0"}}}"#).as_deref(),
            Some("2.185.0")
        );
        // 占位且无自定义包 → None（不编造）
        assert_eq!(parse_cli_version(r#"{"version":"0.0.0"}"#), None);
        // 顶层无效形态 → 尝试自定义包
        assert_eq!(
            parse_cli_version(r#"{"version":"abc","publishConfig":{"customPackage":{"version":"2.137.1-rc.1"}}}"#).as_deref(),
            Some("2.137.1-rc.1")
        );
        assert_eq!(parse_cli_version("not json"), None);
    }

    #[test]
    fn valid_cli_version_rejects_injection() {
        assert!(valid_cli_version("2.185.0"));
        assert!(valid_cli_version("2.137.1-rc.1"));
        assert!(!valid_cli_version("2.185.0 evil"));
        assert!(!valid_cli_version("2.185.0\r\nX"));
        assert!(!valid_cli_version(""));
        assert!(!valid_cli_version("2.185"));
        assert!(!valid_cli_version("a.b.c"));
    }

    #[test]
    fn token_sanity_gate() {
        let tok = format!("v3:{}", "a".repeat(1100));
        assert!(is_plausible_token(&tok));
        assert!(!is_plausible_token("v3:short"));
        assert!(!is_plausible_token(&format!("v3:{} extra", "a".repeat(1100))));
        assert!(is_plausible_token(&format!("v3:{}", "a".repeat(25_000))));
        assert!(!is_plausible_token(&format!("v3:{}", "a".repeat(70_000))));
        // 非 ASCII 可见字符不得进入 HTTP 头值
        assert!(!is_plausible_token(&format!("v3:{}é", "a".repeat(1100))));
    }

    #[test]
    fn parse_worker_output_covers_normal_and_crash() {
        let good = format!("v3:{}", "a".repeat(1100));
        let ok_line = format!(r#"{{"ok":true,"token":"{good}"}}"#);
        assert_eq!(
            parse_worker_output(&format!("junk\n{ok_line}\n"), "warn", false, Some(0)).as_deref(),
            Ok(good.as_str())
        );
        // 原生 DLL 崩溃：无 JSON + 非零退出码 → 结构性（1h 退避），stderr 单行净化后留痕
        let (msg, structural) = parse_worker_output("", "boom\nline2", false, Some(-1073741819)).unwrap_err();
        assert!(structural);
        assert!(msg.contains("code=-1073741819"));
        assert!(msg.contains("boom line2"), "stderr 折叠为单行：{msg}");
        // 有合法失败 JSON 时按 reason 分类，不被退出码覆盖
        let (_, structural) = parse_worker_output(
            r#"{"ok":false,"reason":"fetch-failed","message":"net"}"#,
            "",
            false,
            Some(2),
        )
        .unwrap_err();
        assert!(!structural);
        // 父进程看门狗超时 → 结构性
        let (_, structural) = parse_worker_output("", "", true, None).unwrap_err();
        assert!(structural);
    }

    #[test]
    fn worker_script_shape() {
        // 子进程脚本自检：CJS 包装（require 可用）、只在 stdout 出一行 JSON、看门狗可清理
        assert!(WORKER_SCRIPT.contains("require(entry)"));
        assert!(WORKER_SCRIPT.contains("fetchDeviceToken"));
        assert!(WORKER_SCRIPT.contains("clearTimeout(wd)"));
        assert!(WORKER_SCRIPT.contains("TURING_PRODUCT_NAME"));
        assert!(WORKER_SCRIPT.starts_with("(function()"));
        assert!(WORKER_SCRIPT.trim_end().ends_with("})();"));
    }

    #[test]
    fn variant_guard_blocks_overseas() {
        // 审查修复 R2：明确标注非 domestic → 拒；文件缺失/不可解析/缺字段 → 放行
        //（兼容无 variant 文件的旧版 SDK）；本机两版实证值
        assert!(variant_allows(Some(r#"{"variant":"domestic"}"#)));
        assert!(!variant_allows(Some(r#"{"variant":"overseas"}"#)));
        assert!(variant_allows(None));
        assert!(variant_allows(Some("not json")));
        assert!(variant_allows(Some(r#"{"other":1}"#)));
    }

    #[test]
    fn worker_failure_structural_classification() {
        // 审查修复 R3：按 worker 协议 reason 分类，不依赖 message 子串
        assert!(worker_failure_structural(true, ""));
        assert!(worker_failure_structural(false, "load-failed"));
        assert!(worker_failure_structural(false, "unsupported"));
        assert!(!worker_failure_structural(false, "fetch-failed"));
        assert!(!worker_failure_structural(false, "empty"));
        assert!(!worker_failure_structural(false, "timeout"));
        assert!(!worker_failure_structural(false, ""));
    }

    #[test]
    fn token_age_invariant() {
        // 刷新触发阈值必须严格早于沿用上限：否则快路径失效后回落
        // cached_token(TOKEN_MAX_AGE_SECS) 恒 None（缓存龄已 ≥ 刷新阈值），
        // 「刷新窗口沿用旧值」整条保护失效（审查修复，600→240 中间态的回归）
        assert!(REFRESH_INTERVAL_SECS < TOKEN_MAX_AGE_SECS);
        // 沿用上限不得超过官方签发有效期（约 5min 轮换）——过期令牌不附带
        assert!(TOKEN_MAX_AGE_SECS <= 300);
    }
}
