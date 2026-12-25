//! F-47 进程管理增强：三级关闭策略
//!
//! 参考社区实现（oss-ecosystem-research §5.3 rotate.rs）的三级关闭思路：
//! 1. **优雅关闭**：taskkill（不带 /F）向主窗口发送 WM_CLOSE，等待最长 3s，
//!    让 Electron 尽量正常落盘（避免强杀导致 leveldb/vscdb 文件锁与数据损坏）；
//!    实测 Electron 收到 WM_CLOSE 后通常 1s 内退出，3s 足够且不拖慢切换体验；
//! 2. **强杀进程树**：taskkill /T /F，等待最长 2s；
//! 3. **人工介入**：仍存活则返回 Err，由前端 toast 提示用户手动关闭。
//!
//! 匹配策略：仅按主程序映像名精确匹配（tasklist/taskkill 的 IMAGENAME），
//! crashpad-helper 等子进程不会独立命中；树杀阶段随主进程一并清理。
//! 所有子进程均以 CREATE_NO_WINDOW（0x08000000）拉起，不闪烁控制台窗口。

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 检查任一映像名是否仍在运行（tasklist 精确匹配 IMAGENAME）
pub fn images_running(images: &[&str]) -> Vec<String> {
    let mut alive = Vec::new();
    for img in images {
        let running = Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {img}"), "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                s.to_lowercase().contains(&img.to_lowercase())
            })
            .unwrap_or(false);
        if running {
            alive.push(img.to_string());
        }
    }
    alive
}

fn run_taskkill(args: &[&str]) {
    let _ = Command::new("taskkill")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

/// 三级关闭指定映像名的进程。
/// 返回 Ok(()) 表示全部退出；返回 Err 提示人工介入。
pub fn graceful_kill_images(images: &[&str]) -> Result<(), String> {
    let alive = images_running(images);
    if alive.is_empty() {
        return Ok(());
    }

    // ---- 第一级：优雅关闭（WM_CLOSE），最长等待 3s ----
    for img in &alive {
        // taskkill 不带 /F：向有窗口的进程发送关闭消息
        run_taskkill(&["/IM", img]);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if images_running(images).is_empty() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // ---- 第二级：强杀进程树（/T /F），最长等待 2s ----
    for img in &alive {
        run_taskkill(&["/T", "/F", "/IM", img]);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if images_running(images).is_empty() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // ---- 第三级：人工介入 ----
    let still = images_running(images).join("、");
    Err(format!(
        "进程 {still} 未能自动关闭（优雅关闭与强制结束均失败），请手动关闭后重试"
    ))
}

/// 按应用类别返回候选映像名（与 env.rs 的安装探测保持一致）。
pub fn images_for_app(app_kind: &str) -> Vec<&'static str> {
    match app_kind {
        // Trae（双应用合并后唯一客户端）
        "Trae" => vec!["Trae CN.exe"],
        // 豆包桌面版（Chromium 壳，主进程即 Doubao.exe）
        "Doubao" => vec!["Doubao.exe"],
        // WorkBuddy 桌面版（批次3 会话备份/恢复前置关闭）。
        // issue #310（2026-12-25 实测 5.13.2）：主进程改名 WorkBuddy-app.exe
        //（stub 启动器 + versions\<版本>\ 布局），旧名恒 miss 杀不掉——新旧并存
        "WorkBuddy" => vec!["WorkBuddy.exe", "WorkBuddy-app.exe"],
        // WorkBuddy AI 国际版客户端（buddy-ai 抓包代理注入前置关闭；仅 AI 形态映像，
        // 不含国内 WorkBuddy.exe——两客户端可并存，注入国际版不得误杀国内实例）。
        // #310：5.12.5 起主进程改名 WorkBuddyAI-app.exe，同批追加
        "WorkBuddy AI" => vec!["WorkBuddyAI.exe", "WorkBuddy AI.exe", "WorkBuddyAI-app.exe"],
        // CodeBuddy 桌面版（安装形态含 CN 后缀，与 trae-switch-bridge.ps1 ProcNames 对齐；
        // 此前缺失导致 Rust 侧 graceful_kill_app 杀不掉 CodeBuddy，与桥行为不一致存竞态）。
        // issue #290（2026-12-22 品牌改名）：新 exe 名防御性追加（官方暂未改 exe 名，
        // 改名落地后关闭链路直接生效）
        "CodeBuddy" => vec![
            "CodeBuddy.exe",
            "CodeBuddy CN.exe",
            "WorkBuddy Code CN.exe",
        ],
        // 审查修复（M6，2026-10-16 双客户端并存实测）：CodeBuddy AI 国际客户端
        // 抓包注入前置关闭只认国际映像 CodeBuddy.exe——kind "CodeBuddy" 的映像表
        // 含国内 "CodeBuddy CN.exe"，并存时注入国际版会连带误杀国内实例
        //（对齐上方 "WorkBuddy AI" 收窄先例）。#290：国际新映像名 "WorkBuddy Code.exe"
        // 追加（不含 CN 变体，CN 端归上方 "CodeBuddy" 映像表）
        "CodeBuddy AI" => vec!["CodeBuddy.exe", "WorkBuddy Code.exe"],
        // Qoder CN IDE（F-80 M4 环境重置前置关闭，防清理后被回写）；
        // 0.4.3+ 拆分形态真 IDE 独立进程 Qoder CN IDE.exe（见 qoder/common.rs ide_exe_candidates）
        "Qoder CN" => vec!["Qoder CN.exe", "Qoder CN Launcher.exe", "Qoder CN IDE.exe"],
        _ => vec![],
    }
}

/// 便捷入口：按应用类别三级关闭
/// macOS 适配预留（2026-10-03）：Qoder 环境重置（commands/qoder/env_reset.rs）
/// 经本入口关停 "Qoder CN"。三级关闭在 macOS 的等价实现：
/// ① 优雅关闭 = AppleScript `tell application "<app>" to quit`（落盘语义等价 WM_CLOSE）；
/// ② 强杀 = `pkill -f <映像名>` / SIGKILL；③ 等待退出 = 轮询 pgrep。
/// 映像名表 images_for_app 在 macOS 需去 .exe 后缀形态（"Qoder CN.exe" → "Qoder CN"），
/// 建议函数内 cfg 分支返回各自后缀约定，调用方零改动
pub fn graceful_kill_app(app_kind: &str) -> Result<(), String> {
    let images = images_for_app(app_kind);
    if images.is_empty() {
        return Err(format!("未知的应用类别: {app_kind}"));
    }
    graceful_kill_images(&images)
}
