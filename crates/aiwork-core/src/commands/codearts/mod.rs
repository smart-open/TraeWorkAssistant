//! CodeArts（华为云码道，国内站）命令域（自 main 分支 src-tauri/src/commands/codearts 平移）：
//! `#[tauri::command]` 壳删除，`State<AppState>` → `&AppState`，桌面事件推送改
//! `state.emit_event`（经 server 桥到 SSE）；热重载改 `reload_pools_after_change`。
//! 桌面专属伴生件（schtasks 定时任务注册/startup_auto_checkin）不移植——
//! 服务端统一走应用内 scheduler（codearts-checkin 等任务）。
//!
//! 全部命令 serde 参数 snake_case，与前端 src/lib/tauri.ts 对齐。
//! 模块路径 `commands::codearts::*` 保持命令名扁平（re-export 不改命令路径）。

pub mod accounts;
pub mod checkin;
pub mod common;
pub mod credits;
pub mod oauth;
pub mod usage;

pub use accounts::*;
pub use checkin::*;
pub use common::*;
pub use credits::*;
pub use oauth::*;
pub use usage::*;
