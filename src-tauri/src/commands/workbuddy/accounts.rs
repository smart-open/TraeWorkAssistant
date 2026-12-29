//! WorkBuddy 账号域（原 workbuddy.rs 机械拆分）：M1 环境检测、账号池 CRUD（F-04）、
//! M3 凭证续期（F-09）、API 网关 WB 上游取号（T2.1）、账号库导入导出（F-46 扩展）。
//! 函数逻辑零改动，仅将跨子模块引用项提升为 `pub(super)`。

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::fs_utils;
use crate::state::AppState;

use super::cli::{load_cli_rotate_state, save_cli_rotate_state};
use super::common::{
    account_id_of, as_str, as_ts_seconds, auth_file_path_of, extract_access_token_with_hint,
    is_running, load_pool, save_pool, snapshot_json_path, upsert_token_store, wb_data_dir,
    wb_renew_locks, WorkBuddyAccount, WbPool,
};

// ── 数据结构 ────────────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
pub struct WorkBuddyAccountView {
    pub id: String,
    pub uid: String,
    pub nickname: String,
    pub phone_masked: String,
    pub edition_type: String,
    pub access_token_expires_at: Option<i64>,
    pub refresh_token_expires_at: Option<i64>,
    pub auth_saved_at: Option<i64>,
    pub needs_relogin: bool,
    pub relogin_reason: String,
    pub group_id: String,
    pub note: String,
    /// 账号级独立出口代理（P4 防风控；None/空 = 直连）
    pub proxy_url: Option<String>,
    pub credits_balance: Option<f64>,
    pub credits_fetched_at: Option<String>,
    /// 在线 = 本机 auth 文件当前生效账号（F-54 双态）
    pub is_current: bool,
    /// 有工具侧凭证副本或 auth 文件匹配
    pub has_credential: bool,
    /// 已录快照（PS 桥 profiles_workbuddy/<id>/）
    pub has_snapshot: bool,
    /// F2-2 已录 CodeBuddy 快照（profiles_codebuddy/<id>/）——双端登录态分端展示
    pub has_snapshot_codebuddy: bool,
    /// 双端快照保存时间（ms）与最近一次切换未确认登录时间（ms）
    pub snapshot_saved_at_workbuddy_ms: Option<i64>,
    pub snapshot_saved_at_codebuddy_ms: Option<i64>,
    pub snapshot_verify_failed_workbuddy_ms: Option<i64>,
    pub snapshot_verify_failed_codebuddy_ms: Option<i64>,
    pub snapshot_verify_timeout_workbuddy_ms: Option<i64>,
    pub snapshot_verify_timeout_codebuddy_ms: Option<i64>,
    /// 快照不可用（身份不符 / 槽内没有登录态）：读取时派生，不需要写盘。
    /// 身份不符 = 槽位 meta.uid 与账号 uid 不一致（被别的账号覆盖）；
    /// CodeBuddy 另查 vscdb 是否含 `planning-genie.*accessToken*` 登录键（登出态快照）。
    pub snapshot_invalid_workbuddy: bool,
    pub snapshot_invalid_codebuddy: bool,
    /// F2-2 WorkBuddy 端当前账号（桥 profiles_workbuddy/current_account.txt 标记）
    pub is_current_workbuddy: bool,
    /// F2-2 CodeBuddy 端当前账号（桥 profiles_codebuddy/current_account.txt 标记）
    pub is_current_codebuddy: bool,
    /// 共享标签 tag id 列表（account_tags 表联表填充，不改账号持久化结构，D3）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

#[derive(Serialize, Clone)]
pub struct WorkBuddyEnvCheck {
    pub installed: bool,
    pub running: bool,
    pub version: Option<String>,
    pub exe: Option<String>,
    /// 实际读取的 auth 文件路径（人工覆盖优先，见 auth_file_path_of）
    pub auth_file_path: String,
    pub auth_file_exists: bool,
    pub data_dir_exists: bool,
    /// account-snapshot.json 当前登录 uid（可读时）
    pub snapshot_uid: Option<String>,
    pub snapshot_nickname: Option<String>,
    pub snapshot_edition: Option<String>,
}

/// auth 文件扫描结果（F-04 导入预览；凭证字段不回传前端）
#[derive(Serialize, Clone)]
pub struct WorkBuddyScanResult {
    pub id: String,
    pub uid: String,
    pub nickname: String,
    pub edition_type: String,
    pub has_access_token: bool,
    pub has_refresh_token: bool,
    pub access_token_expires_at: Option<i64>,
    /// 已在池中（同 token → 同 id）
    pub exists: bool,
    /// 同一账号（同 uid）已在池中：客户端换发 token 后 id 会变，但按账号身份（uid）判定已在池；
    /// 前端可后续据此展示，导入确认后走原位更新，不会重复入池
    pub already_in_pool: bool,
}

// ── M1 环境检测（workbuddy_env_check）──────────────────────────────────────

/// 登录快照字段取值：现版本客户端把身份嵌在 `primary` 下
/// （`{"primary":{"uid","nickname","type","savedAt"}}`），旧实现只读顶层
/// `uid`/`nickname` → 恒为 None（概览页「登录账号」兜底失效、切换确认信号①失效）。
/// 解析与切换确认共用 `switcher::authfile::snapshot_field`，避免两处键序漂移。
fn snap_field(snap: &serde_json::Value, key: &str, legacy: &[&str]) -> Option<String> {
    crate::switcher::authfile::snapshot_field(snap, key, legacy)
}

#[tauri::command(async)]
pub fn workbuddy_env_check(state: State<AppState>) -> WorkBuddyEnvCheck {
    // 复用 F-01 app_locate 四级探测（env.rs 内部实现走注册表/默认路径/进程反查）
    let locate = crate::commands::env::app_locate_inner(&state, "workbuddy");
    let auth_path = auth_file_path_of(&state);
    let snap = fs_utils::read_json::<serde_json::Value>(&snapshot_json_path());
    let has_snap = snap.is_object();
    WorkBuddyEnvCheck {
        installed: locate.exe.is_some(),
        running: is_running(),
        version: locate.version,
        exe: locate.exe,
        auth_file_path: auth_path.display().to_string(),
        auth_file_exists: auth_path.exists(),
        data_dir_exists: wb_data_dir().exists(),
        snapshot_uid: if has_snap { snap_field(&snap, "uid", &["uid", "accountId"]) } else { None },
        snapshot_nickname: if has_snap {
            snap_field(&snap, "nickname", &["nickname", "displayName", "name"])
        } else {
            None
        },
        snapshot_edition: if has_snap { as_str(fs_utils::dig(&snap, &["editionType", "edition"])) } else { None },
    }
}

/// 打开 auth 文件所在目录（资源管理器；人工覆盖路径优先）。目录不存在时报错提示。
#[tauri::command(async)]
pub fn workbuddy_open_auth_dir(state: State<AppState>) -> Result<(), String> {
    let path = auth_file_path_of(&state);
    let dir = path
        .parent()
        .map(|d| d.to_path_buf())
        .ok_or_else(|| format!("无法解析 auth 目录：{}", path.display()))?;
    if !dir.is_dir() {
        return Err(format!("目录不存在：{}", dir.display()));
    }
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map_err(|e| format!("打开目录失败: {e}"))?;
    Ok(())
}

// ── 账号池（F-04）──────────────────────────────────────────────────────────

#[tauri::command]
pub fn workbuddy_accounts_list(state: State<AppState>) -> Result<Vec<WorkBuddyAccountView>, String> {
    accounts_list_inner(&state)
}

/// CodeBuddy 快照槽是否缺登录令牌：vscdb 的 ItemTable 里应有
/// `secret://…coding-copilot…accessToken…` 键（实测键名为
/// `planning-genie.new.accessTokencn`）。无 vscdb（老快照/未建槽）或查询失败 → false，
/// 不做判断，避免误标；这就是「客户端登出后把现场写进槽位」留下的坏快照形态。
fn cb_slot_missing_login(slot_dir: &std::path::Path) -> bool {
    let db = slot_dir.join("vscdb").join("state.vscdb");
    if !db.is_file() {
        return false;
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return false;
    };
    let has: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ItemTable \
             WHERE key LIKE 'secret://%coding-copilot%' AND key LIKE '%accessToken%'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(1);
    has == 0
}

/// CodeBuddy 槽位「快照异常」判定（2026-11-10 加固）：以**内容级身份**（槽内
/// vscdb genie.userId，confirm 期望链同源的权威答案）分派——
/// - 内容身份 = 账号本人：登录态本体正确，meta.uid 历史污染（WorkBuddy auth uid
///   误写入 CB 槽位 meta，本机实测 4/6 账号中招）不判异常，仅缺登录令牌（登出态
///   残留）仍判异常；
/// - 内容身份是别的账号（A 的现场写进 A' 槽位）：切回去必登错账号，无论 meta 是否
///   一致都判异常（10-30 写守卫上线前保存的槽位可能存在 meta 恰好一致的漏报形态）；
/// - 内容身份读不到（无 vscdb/storage.json / genie 空）：维持原口径——槽位身份
///   不符（meta.uid ≠ 账号 uid）或缺令牌。
fn cb_slot_invalid(dir: &std::path::Path, id: &str, account_uid: &str) -> bool {
    let slot = dir.join(id);
    match crate::switcher::authfile::cb_slot_content_uid(&slot) {
        Some(uid) if uid == account_uid => cb_slot_missing_login(&slot),
        Some(_) => true,
        None => {
            crate::switcher::authfile::read_slot_uid(dir, id)
                .map(|u| u != account_uid)
                .unwrap_or(false)
                || cb_slot_missing_login(&slot)
        }
    }
}

fn accounts_list_inner(state: &AppState) -> Result<Vec<WorkBuddyAccountView>, String> {
    let pool = load_pool(state);
    // 在线判定：auth 文件 uid 与账号一致（客户端当前生效登录）
    let auth_uid = {
        let raw = fs_utils::read_json::<serde_json::Value>(&auth_file_path_of(state));
        if raw.is_object() { as_str(fs_utils::dig(&raw, &["uid"])) } else { None }
    };
    // live 登录信号优先（仅客户端运行时）：WorkBuddy 切换后不再回写共享 auth 文件
    //（本机实测 auth mtime 停在 10/23，而 skeleton 快照随每次登录/切换重写），
    // 继续只看 auth 文件会让「在客户端里手动切账号」后在线徽标停在旧账号。
    // 客户端未运行时不采用快照：它是上次会话残留，而助手刚恢复的登录态以 auth 文件为准。
    let live_uid = if is_running() {
        snap_field(
            &fs_utils::read_json::<serde_json::Value>(&snapshot_json_path()),
            "uid",
            &["uid", "accountId"],
        )
    } else {
        None
    };
    let current_uid = live_uid.or_else(|| auth_uid.clone());
    let snap_path = state.data_dir.join("data").join("profiles_workbuddy");
    // F2-2：CodeBuddy 快照目录 + 双端"当前账号"标记（桥按端写入 <profiles>/current_account.txt）
    let snap_cb_path = state.data_dir.join("data").join("profiles_codebuddy");
    let cur_wb = read_current_account_marker(&snap_path);
    let cur_cb = read_current_account_marker(&snap_cb_path);
    // F2-5（实测 2026-09-15）：CodeBuddy 端「当前账号」以 live 登录信号为准——
    // genie.userId（客户端随登录/切换改写，池内按 uid 反查账号 id）。桥标记只反映
    // 上次切换目标：客户端内手动重登、切换后客户端未接受恢复（守卫跳过回写）时均失真，
    // 徽标会指向未登录的账号。genie 不可读（客户端未装/storage.json 缺失）回退桥标记。
    // WorkBuddy 端同理：客户端运行时用 skeleton 快照的 primary.uid（live），未运行才回退
    // auth 文件 uid（恢复后的登录态由它承载；快照此时是上次会话残留）。
    let cb_live_id = codebuddy_live_uid()
        .and_then(|uid| {
            pool.accounts.iter().find(|a| a.uid == uid).map(|a| a.id.clone())
        })
        .or(cur_cb.clone());
    let store: serde_json::Value = crate::tasks::wb_common::load_token_store(state);
    let store_tokens = store.get("tokens").cloned().unwrap_or(serde_json::Value::Null);
    let tag_map = crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));

    let views = pool
        .accounts
        .iter()
        .map(|a| {
            let has_cred = store_tokens.get(&a.id).is_some()
                || auth_uid.as_deref() == Some(a.uid.as_str());
            let has_snapshot = snap_path.join(&a.id).is_dir()
                || snap_path.join(format!("{}.bak", a.id)).is_dir();
            let has_snapshot_cb = snap_cb_path.join(&a.id).is_dir()
                || snap_cb_path.join(format!("{}.bak", a.id)).is_dir();
            let meta = |dir: &std::path::Path, id: &str| {
                let (s, f, t) = crate::switcher::authfile::read_slot_snapshot_meta(dir, id);
                if s.is_none() && f.is_none() && t.is_none() {
                    crate::switcher::authfile::read_slot_snapshot_meta(
                        dir,
                        &format!("{id}.bak"),
                    )
                } else {
                    (s, f, t)
                }
            };
            let (snap_saved, snap_failed, snap_timeout) = meta(&snap_path, &a.id);
            let (snap_cb_saved, snap_cb_failed, snap_cb_timeout) = meta(&snap_cb_path, &a.id);
            // 快照可用性自检（2026-10-30）：槽位 meta.uid 与账号 uid 不一致 = 快照被别的
            // 账号污染（实测 CodeBuddy 侧客户端回退后把 A 的登录态写进 A' 槽位）；
            // CodeBuddy 快照还要确认 vscdb 里确实有登录令牌（登出态快照切回来必失败）。
            let mismatch = |dir: &std::path::Path| {
                crate::switcher::authfile::read_slot_uid(dir, &a.id)
                    .map(|u| u != a.uid)
                    .unwrap_or(false)
            };
            let snap_invalid = mismatch(&snap_path);
            let snap_cb_invalid = cb_slot_invalid(&snap_cb_path, &a.id, &a.uid);
            WorkBuddyAccountView {
                id: a.id.clone(),
                uid: a.uid.clone(),
                nickname: a.nickname.clone(),
                phone_masked: a.phone_masked.clone(),
                edition_type: a.edition_type.clone(),
                access_token_expires_at: a.access_token_expires_at,
                refresh_token_expires_at: a.refresh_token_expires_at,
                auth_saved_at: a.auth_saved_at,
                needs_relogin: a.needs_relogin,
                relogin_reason: a.relogin_reason.clone(),
                group_id: a.group_id.clone(),
                note: a.note.clone(),
                proxy_url: a.proxy_url.clone(),
                credits_balance: a.credits_balance,
                credits_fetched_at: a.credits_fetched_at.clone(),
                is_current: current_uid.is_some() && current_uid == Some(a.uid.clone()),
                has_credential: has_cred,
                has_snapshot: has_snapshot,
                has_snapshot_codebuddy: has_snapshot_cb,
                snapshot_saved_at_workbuddy_ms: snap_saved,
                snapshot_saved_at_codebuddy_ms: snap_cb_saved,
                snapshot_verify_failed_workbuddy_ms: snap_failed,
                snapshot_verify_failed_codebuddy_ms: snap_cb_failed,
                snapshot_verify_timeout_workbuddy_ms: snap_timeout,
                snapshot_verify_timeout_codebuddy_ms: snap_cb_timeout,
                snapshot_invalid_workbuddy: snap_invalid,
                snapshot_invalid_codebuddy: snap_cb_invalid,
                is_current_workbuddy: cur_wb.as_deref() == Some(a.id.as_str()),
                is_current_codebuddy: cb_live_id.as_deref() == Some(a.id.as_str()),
                tags: tag_map.get(&a.id).cloned().unwrap_or_default(),
            }
        })
        .collect();
    Ok(views)
}

#[tauri::command]
pub fn workbuddy_account_save(
    state: State<AppState>,
    user_id: String,
    name: Option<String>,
    note: Option<String>,
    // P4 防风控：账号级独立出口代理。None = 不变；Some("") = 清空回直连；
    // Some(url) = 设置（仅接受 http(s)://，非法 URL 会让 http_agent_with_proxy 静默回退直连，故入口先拦）
    proxy_url: Option<String>,
) -> Result<(), String> {
    // 池读-改-写互斥（wb_pool_lock）：防与其他写点并发时旧副本整文档覆盖丢改动
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(&state);
    let acct = pool
        .accounts
        .iter_mut()
        .find(|a| a.id == user_id)
        .ok_or_else(|| format!("账号不存在: {user_id}"))?;
    if let Some(n) = name {
        acct.nickname = n;
    }
    if let Some(n) = note {
        acct.note = n;
    }
    if let Some(p) = proxy_url {
        let p = p.trim().to_string();
        if p.is_empty() {
            acct.proxy_url = None;
        } else {
            if !(p.starts_with("http://") || p.starts_with("https://")) {
                return Err("代理地址需以 http:// 或 https:// 开头（如 http://127.0.0.1:7890）".to_string());
            }
            acct.proxy_url = Some(p);
        }
    }
    save_pool(&state, &pool)
}

#[tauri::command]
pub fn workbuddy_account_remove(state: State<AppState>, user_id: String, delete_snapshot: Option<bool>) -> Result<(), String> {
    // 审查 P1：id 将作为 profiles_workbuddy/<id> 目录名参与 remove_dir_all，
    // 先过字符集白名单，杜绝 `..`/绝对路径注入导致的目录逃逸删除
    fs_utils::ensure_uid_safe(&user_id)?;
    // 池读-改-写互斥（wb_pool_lock）：仅罩住池段，后续快照/CLI 状态清理不涉池
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(&state);
    let before = pool.accounts.len();
    pool.accounts.retain(|a| a.id != user_id);
    if pool.accounts.len() == before {
        return Err(format!("账号不存在: {user_id}"));
    }
    save_pool(&state, &pool)?;
    // 共享标签绑定清理（审查修复，同 Qoder/Trae 删除路径；成员变化同时影响
    // org 展开索引——账号 group_id 与 account_tags 双维度）
    if let Err(e) = crate::store::docs::account_tags_remove_account(&crate::store::db(&state.data_dir), &user_id) {
        fs_utils::app_log(&state.data_dir, &format!("workbuddy 账号 {user_id} 标签绑定清理失败: {e}"));
    }
    crate::api_server::org_index::invalidate(&state.data_dir);
    // P3-L：回收该账号的每账号刷新锁表项（对齐 qoder account_remove；
    // 并发持有者的 Arc 由引用计数自然释放，语义不变）
    crate::tasks::wb_common::refresh_lock_remove(&user_id);
    if delete_snapshot.unwrap_or(false) {
        // F2-2：双端快照槽对称清理——只清 WorkBuddy 会留下 CodeBuddy 孤儿槽，
        // 且账号列表徽标虽随池删除消失，孤儿目录持续占用磁盘。
        let slot = state.data_dir.join("data").join("profiles_workbuddy").join(&user_id);
        if slot.is_dir() {
            let _ = std::fs::remove_dir_all(&slot);
        }
        let slot_cb = state.data_dir.join("data").join("profiles_codebuddy").join(&user_id);
        if slot_cb.is_dir() {
            let _ = std::fs::remove_dir_all(&slot_cb);
        }
    }
    // 被删账号是 CodeBuddy CLI 当前号 → 清理轮换状态残留（active_account_id），
    // 避免轮换日志参考失真（下次轮换 current 判定按 settings.json 自愈）
    let mut st = load_cli_rotate_state(&state);
    if st.active_account_id.as_deref() == Some(user_id.as_str()) {
        st.active_account_id = None;
        let _ = save_cli_rotate_state(&state, &st);
    }
    Ok(())
}

/// issue #198 可观测：$wbEncrypted 解密未全清时落 app_log（密钥/凭证零输出，仅计数与原因）
fn log_atrest_if_imperfect(state: &AppState, atrest: &crate::workbuddy_atrest::DecryptStats) {
    if atrest.all_clear() {
        return;
    }
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "auth 文件 $wbEncrypted 解密未全清: 成功{} 失败{} asym不支持{} 最近原因: {}",
            atrest.decrypted,
            atrest.failed,
            atrest.unsupported_asym,
            atrest.last_error.as_deref().unwrap_or("-")
        ),
    );
}

/// 扫描本机 auth 文件（F-04 导入预览；不写盘）
#[tauri::command(async)]
pub fn workbuddy_scan_auth_file(state: State<AppState>) -> Result<Option<WorkBuddyScanResult>, String> {
    let path = auth_file_path_of(&state);
    if !path.exists() {
        return Ok(None);
    }
    let mut raw = fs_utils::read_json::<serde_json::Value>(&path);
    if !raw.is_object() {
        return Err("auth 文件格式无法识别（JSON 解析失败）".into());
    }
    // issue #198：客户端升级后敏感字段为 $wbEncrypted 加密包裹——先原位解密
    //（旧明文格式零改动空操作）；uid 明文不受影响，解密失败不阻断后续分类报错
    let atrest = crate::workbuddy_atrest::decrypt_auth_file_fields(&mut raw);
    log_atrest_if_imperfect(&state, &atrest);
    // token 键对齐 tasks 侧 creds_of 超集（wb_common.rs）：含通用 `token`；
    // 失败分类报错（issue #58）：null/空串 → 未登录提示，键不存在 → 结构变更 + 键名诊断
    let access = extract_access_token_with_hint(&raw, atrest.last_error.as_deref())?;
    let id = account_id_of(&access);
    let uid = as_str(fs_utils::dig(&raw, &["uid"])).unwrap_or_default();
    let pool = load_pool(&state);
    let exists = pool.accounts.iter().any(|a| a.id == id);
    let already_in_pool = !uid.is_empty() && pool.accounts.iter().any(|a| a.uid == uid);
    Ok(Some(WorkBuddyScanResult {
        id,
        uid,
        nickname: as_str(fs_utils::dig(&raw, &["nickname", "displayName", "name"])).unwrap_or_default(),
        edition_type: as_str(fs_utils::dig(&raw, &["editionType", "edition"])).unwrap_or_default(),
        has_access_token: true,
        has_refresh_token: as_str(fs_utils::dig(&raw, &["refreshToken", "refresh_token"])).is_some(),
        // expires 键对齐 creds_of 超集：as_ts_seconds 自动识别毫秒级（>1e12 折算秒）
        access_token_expires_at: as_ts_seconds(fs_utils::dig(
            &raw,
            &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"],
        )),
        exists,
        already_in_pool,
    }))
}

/// 池内账号幂等匹配（账号身份以 uid 为准）：uid 非空时按 uid 匹配，或按 id（token 派生）兜底匹配，
/// 保证「同 uid 换 token」与「同 token（auth 文件缺 uid / uid 漂移）」都不会产生重复条目。
/// pub(super)：OAuth 自动入池（oauth.rs）复用同一匹配语义，避免同 uid 重复入池。
pub(super) fn find_uid_or_id<'a>(pool: &'a mut WbPool, uid: &str, id: &str) -> Option<&'a mut WorkBuddyAccount> {
    pool.accounts
        .iter_mut()
        .find(|a| (!uid.is_empty() && a.uid == uid) || (!id.is_empty() && a.id == id))
}

/// F2-2：读桥按端写入的当前账号标记（<profiles_workbuddy|profiles_codebuddy>/current_account.txt）。
/// 文件不存在/空 → None（该端从未切换过）。
/// 注意剥 BOM：桥（Windows PowerShell 5.1）Set-Content -Encoding UTF8 写出带 BOM，
/// 而 U+FEFF 不属于 Rust trim() 的空白字符，不剥则标记永远匹配失败。
fn read_current_account_marker(dir: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(dir.join("current_account.txt")).ok()?;
    let t = s.trim().trim_start_matches('\u{feff}').trim().to_string();
    if t.is_empty() { None } else { Some(t) }
}

/// F-74：读指定端的当前账号标记（桥按端写入的 `profiles_<app>/current_account.txt`）。
/// 与 `is_current_workbuddy` / `is_current_codebuddy` 徽标同源；文件不存在 → None。
pub fn current_account_marker(state: &AppState, app: &str) -> Option<String> {
    let dir = match app {
        // 国际版：WorkBuddy AI / CodeBuddy AI 独立槽目录（CodeBuddyAI 修复：
        // 两客户端为独立安装，登录态/快照互不混用）
        "WorkBuddyAI" => "profiles_workbuddy_ai",
        "CodeBuddyAI" => "profiles_codebuddy_ai",
        "CodeBuddy" => "profiles_codebuddy",
        _ => "profiles_workbuddy",
    };
    read_current_account_marker(&state.data_dir.join("data").join(dir))
}

/// F1-3（switch.rs 防误覆盖守卫用）：读共享 auth 文件当前 uid → 账号池中反查账号 id。
/// 返回的 id 与桥的 current_account.txt 同命名空间，供 -ExpectedCurrentUid 比对；
/// None = 未登录 / 池中无此账号（调用方 fail-open 传空串，不阻断切换）。
/// 注意：auth 文件是两端共同的"最近写入者"信号——WorkBuddy（auth 驱动）准确；
/// CodeBuddy（vscdb 驱动）被 WorkBuddy 覆盖时反查失败 → None，守卫按既定语义跳过回写。
pub fn pool_account_id_by_auth_uid(state: &AppState) -> Option<String> {
    let raw = fs_utils::read_json::<serde_json::Value>(&auth_file_path_of(state));
    if !raw.is_object() {
        return None;
    }
    let uid = as_str(fs_utils::dig(&raw, &["uid"]))?;
    if uid.is_empty() {
        return None;
    }
    let pool = load_pool(state);
    pool.accounts.iter().find(|a| a.uid == uid).map(|a| a.id.clone())
}

/// 池内按真实账号 uid（auth/genie 体系 uuid）反查账号 id（wb-<hash>）。
/// F2-5（switch.rs 保存/切换守卫用）：把客户端 live 登录 uid 映射到账号池 id。
pub fn pool_account_id_by_uid(state: &AppState, uid: &str) -> Option<String> {
    let uid = uid.trim();
    if uid.is_empty() {
        return None;
    }
    load_pool(state)
        .accounts
        .into_iter()
        .find(|a| a.uid == uid)
        .map(|a| a.id)
}

/// CodeBuddy 客户端 live 登录 uid：`%APPDATA%\CodeBuddy CN\User\globalStorage\storage.json`
/// 的 `genie.userId`。F2-5：这是 CodeBuddy 当前登录的**真源信号**——共享 auth 文件属
/// WorkBuddy（会被其覆盖），不能作为 CodeBuddy 的登录证据；genie.userId 由客户端随
/// 登录/切换改写（实测：恢复某账号快照启动后该值变为该账号 uid）。
/// None = 文件不存在/未登录/解析失败（调用方 fail-open）。
pub fn codebuddy_live_uid() -> Option<String> {
    cb_live_uid_inner("CodeBuddy CN")
}

/// 国际版 CodeBuddy AI 客户端 live uid（%APPDATA%\CodeBuddy\User\globalStorage\
/// storage.json genie.userId；2026-10-16 本机实测两客户端 roaming 目录隔离）
pub fn codebuddy_ai_live_uid() -> Option<String> {
    cb_live_uid_inner("CodeBuddy")
}

fn cb_live_uid_inner(roaming_dir: &str) -> Option<String> {
    let appdata = std::env::var("APPDATA").ok()?;
    let p = std::path::PathBuf::from(appdata)
        .join(roaming_dir)
        .join("User")
        .join("globalStorage")
        .join("storage.json");
    let raw = fs_utils::read_json::<serde_json::Value>(&p);
    let uid = as_str(fs_utils::dig(&raw, &["genie.userId"]))?;
    (!uid.is_empty()).then_some(uid.to_string())
}

/// auth 文件导入的池合并输入（从 auth 文件解析出的可覆盖字段集合）
struct AuthMerge {
    /// 本次 token 派生 id（wb-<sha256 前 12 位>）；命中已有条目时不采用，保留旧 id
    id: String,
    uid: String,
    nickname: String,
    edition_type: String,
    access_token_expires_at: Option<i64>,
    refresh_token_expires_at: Option<i64>,
}

/// auth 文件入池合并（纯逻辑，便于单测）：按 uid（优先）/ id（兜底）匹配已有条目 →
/// 原位更新（uid/昵称/版本/过期时间/auth_saved_at 以新值覆盖）并**保留原 id**，返回该 id；
/// 未命中 → 新增（沿用现有 id 生成规则），返回新 id。
/// 保留原 id 的取舍：id 派生自 token，客户端换发 token 后重导入会派生新 id，若改用新 id
/// 会使已有快照（profiles_workbuddy/<id>/）、分组与外部引用悬空，故沿用旧 id 作为账号身份。
fn merge_auth_entry(pool: &mut WbPool, m: AuthMerge) -> String {
    if let Some(a) = find_uid_or_id(pool, &m.uid, &m.id) {
        // 重复导入（同 token，或同账号换发 token）= 原位更新，不产生重复条目
        if !m.uid.is_empty() {
            a.uid = m.uid;
        }
        a.nickname = m.nickname;
        if !m.edition_type.is_empty() {
            a.edition_type = m.edition_type;
        }
        a.access_token_expires_at = m.access_token_expires_at;
        a.refresh_token_expires_at = m.refresh_token_expires_at;
        a.auth_saved_at = Some(chrono::Utc::now().timestamp());
        a.needs_relogin = false;
        a.id.clone()
    } else {
        let id = m.id.clone();
        pool.accounts.push(WorkBuddyAccount {
            id: id.clone(),
            uid: m.uid,
            nickname: m.nickname,
            edition_type: m.edition_type,
            access_token_expires_at: m.access_token_expires_at,
            refresh_token_expires_at: m.refresh_token_expires_at,
            auth_saved_at: Some(chrono::Utc::now().timestamp()),
            ..Default::default()
        });
        id
    }
}

/// 国际凭证判定（§4.7 兼容窗口，区域双重保险之二）：CN 池导入入口拒绝国际账号。
/// 真源 = token rec 的 domain 字段（is_global_region）；auth 文件无 domain 时以
/// JWT iss 含 workbuddy.ai 兜底（国际 OAuth 为 Keycloak 风格，iss 指向国际域）。
/// 二者皆缺 → 放行（fail-open，不误伤国内凭证导入）。
/// pub(crate)：buddy-ai 导入入口反向门控（审查 #13）复用同一判据镜像隔离
pub(crate) fn is_intl_credential(domain: Option<&str>, access_token: Option<&str>) -> bool {
    if let Some(d) = domain {
        if crate::tasks::wb_common::is_global_region(d) {
            return true;
        }
    }
    if let Some(t) = access_token {
        let intl_iss = super::oauth::jwt_claims(t)
            .and_then(|c| c.get("iss").and_then(|v| v.as_str()).map(str::to_string))
            .map_or(false, |iss| iss.contains("workbuddy.ai"));
        if intl_iss {
            return true;
        }
    }
    false
}

/// auth 文件导入入池（F-04）：写账号池 + 工具侧凭证副本（掩码入池、凭证不外泄）。
/// 按 uid 幂等：重复导入（同 token 或同账号换 token）原位更新并保留原 id，不产生重复条目。
#[tauri::command(async)]
pub fn workbuddy_account_import_auth(state: State<AppState>, name: Option<String>) -> Result<WorkBuddyAccountView, String> {
    let path = auth_file_path_of(&state);
    if !path.exists() {
        return Err("未找到 auth 文件，请先在 WorkBuddy 客户端登录".into());
    }
    let mut raw = fs_utils::read_json::<serde_json::Value>(&path);
    // issue #198：$wbEncrypted 字段级加密原位解密（与 scan 同口径，旧明文空操作）
    let atrest = crate::workbuddy_atrest::decrypt_auth_file_fields(&mut raw);
    log_atrest_if_imperfect(&state, &atrest);
    // token 键对齐 creds_of 超集 + 失败分类报错（issue #58，与 scan 同口径）
    let access = extract_access_token_with_hint(&raw, atrest.last_error.as_deref())?;
    // §4.7 兼容窗口：CN 池不收国际凭证——auth 文件来自国际版客户端时直接拒绝，
    // 国际账号统一走 BuddyAi 页导入（buddy-ai 独立池），防混居复发（迁移仅一次性兜底）
    let auth_domain = as_str(fs_utils::dig(&raw, &["domain"]));
    if is_intl_credential(auth_domain.as_deref(), Some(&access)) {
        return Err("该凭证属国际版账号（workbuddy.ai），请走 BuddyAi 页导入（buddy-ai 独立池）".into());
    }
    let refresh = as_str(fs_utils::dig(&raw, &["refreshToken", "refresh_token"]));
    let id = account_id_of(&access);
    let uid = as_str(fs_utils::dig(&raw, &["uid"])).unwrap_or_default();
    let nickname = name
        .clone()
        .or_else(|| as_str(fs_utils::dig(&raw, &["nickname", "displayName", "name"])))
        .unwrap_or_else(|| uid.chars().take(8).collect());

    // 池读-改-写互斥（wb_pool_lock）：仅罩住池段；凭证副本落库（token store 锁）在锁外
    let target_id = {
        let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut pool = load_pool(&state);
        let target_id = merge_auth_entry(
            &mut pool,
            AuthMerge {
                id,
                uid: uid.clone(),
                nickname,
                edition_type: as_str(fs_utils::dig(&raw, &["editionType", "edition"])).unwrap_or_default(),
                // expires 键对齐 creds_of 超集（与 scan 同口径）
                access_token_expires_at: as_ts_seconds(fs_utils::dig(
                    &raw,
                    &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"],
                )),
                refresh_token_expires_at: as_ts_seconds(fs_utils::dig(&raw, &["refreshExpiresAt", "refresh_expires_at"])),
            },
        );
        save_pool(&state, &pool)?;
        target_id
    };

    // 工具侧凭证副本（F-10 双源化）：写回保留的原 id 名下（换 token 重导入时与池条目对齐，
    // 避免 pool 用旧 id / token store 用新 id 导致凭证与账号脱钩）
    let creds = serde_json::json!({
        "access_token": access,
        "refresh_token": refresh,
        // 审查 P2：到期时间兼容整数毫秒/秒与 RFC3339 字符串（as_ts_seconds 归一为秒，再折算毫秒存储）
        "expires_at_ms": as_ts_seconds(fs_utils::dig(
            &raw,
            &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"],
        ))
        .map(|s| s * 1000),
        "refresh_expires_at_ms": as_ts_seconds(fs_utils::dig(
            &raw,
            &["refreshExpiresAtMs", "refresh_expires_at_ms", "refreshExpiresAt", "refresh_expires_at"],
        ))
        .map(|s| s * 1000),
        "last_refresh_ms": ts_ms_loose(fs_utils::dig(&raw, &["lastRefreshTime", "last_refresh_time"])),
        "uid": uid,
        "domain": as_str(fs_utils::dig(&raw, &["domain"])),
    });
    upsert_token_store(&state, &target_id, &creds)?;

    // 返回合并视图（简化：直接重查）
    let views = accounts_list_inner(&state)?;
    views
        .into_iter()
        .find(|v| v.id == target_id)
        .ok_or_else(|| "导入后回读失败".into())
}

fn ts_ms_loose(v: Option<&serde_json::Value>) -> Option<i64> {
    let v = v?;
    if let Some(n) = v.as_i64() {
        return Some(if n > 0 && n < 100_000_000_000 { n * 1000 } else { n });
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if let Ok(n) = t.parse::<i64>() {
            return Some(if n > 0 && n < 100_000_000_000 { n * 1000 } else { n });
        }
        return chrono::DateTime::parse_from_rfc3339(t)
            .ok()
            .map(|d| d.timestamp_millis());
    }
    None
}

/// 从 auth 文件（已解密）明文 `expiresAt` / `lastRefreshTime` 提取毫秒时间戳（免探针预检用）
fn plain_auth_exp_and_last_ref(raw: &serde_json::Value) -> (Option<i64>, Option<i64>) {
    let exp_ms = as_ts_seconds(fs_utils::dig(
        raw,
        &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"],
    ))
    .map(|s| s * 1000);
    let last_ref = ts_ms_loose(fs_utils::dig(raw, &["lastRefreshTime", "last_refresh_time"]));
    (exp_ms, last_ref)
}

fn store_rec_exp_ms(rec: &serde_json::Value) -> Option<i64> {
    as_ts_seconds(fs_utils::dig(
        rec,
        &["expires_at_ms", "expiresAtMs", "expiresAt", "access_token_expires_at"],
    ))
    .map(|s| s * 1000)
}

fn store_rec_last_ref_ms(rec: &serde_json::Value) -> Option<i64> {
    rec.get("last_refresh_ms")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
}

/// 免解密预检：源 auth 的到期/刷新时间是否比 token store 记录更新。
/// 用途：切换后/定时预检先读明文时间戳，只有确有更新才触发 $wbEncrypted 探针解密，
/// 避免每次切号无意义解密旧快照并把旧 RT 回写覆盖新 RT（2026-12-29 橡皮2 事故根因）。
fn precheck_auth_newer(
    store_rec: &serde_json::Value,
    exp_ms: Option<i64>,
    last_ref_ms: Option<i64>,
) -> bool {
    let store_at = as_str(fs_utils::dig(store_rec, &["access_token", "accessToken"]))
        .unwrap_or_default();
    if store_at.is_empty() {
        return true;
    }
    let se = store_rec_exp_ms(store_rec);
    if let (Some(e), Some(s)) = (exp_ms, se) {
        if e + 60_000 < s {
            return false;
        }
    }
    let exp_newer = match (exp_ms, se) {
        (Some(e), Some(s)) => e > s,
        (Some(_), None) => true,
        _ => false,
    };
    let lref_newer = match (last_ref_ms, store_rec_last_ref_ms(store_rec)) {
        (Some(l), Some(s)) => l > s + 1_000,
        _ => false,
    };
    exp_newer || lref_newer || (exp_ms.is_none() && se.is_none())
}

/// 已解密后的采纳判定（纯函数）：
/// - access 与 refresh 与 store 完全相同 → 不重复写、不清红标（防死快照把 needs_relogin 洗掉）；
/// - 到期时间回退超过 60s 或已知刷新代次（lastRefreshTime）更老 → 拒绝旧盖新；
/// - store 尚无凭证 → 允许补齐。
fn should_adopt_tokens(
    store_rec: &serde_json::Value,
    access: &str,
    refresh: &str,
    exp_ms: Option<i64>,
    last_ref_ms: Option<i64>,
) -> bool {
    let old_at = as_str(fs_utils::dig(store_rec, &["access_token", "accessToken"])).unwrap_or_default();
    let old_rt = as_str(fs_utils::dig(store_rec, &["refresh_token", "refreshToken"])).unwrap_or_default();
    if old_at == access && old_rt == refresh {
        return false;
    }
    if old_at.is_empty() {
        return true;
    }
    if let (Some(e), Some(s)) = (exp_ms, store_rec_exp_ms(store_rec)) {
        if e + 60_000 < s {
            return false;
        }
    }
    if let (Some(l), Some(s)) = (last_ref_ms, store_rec_last_ref_ms(store_rec)) {
        if l + 1_000 < s {
            return false;
        }
    }
    true
}

struct AuthTokenFields {
    uid: String,
    access: String,
    refresh: String,
    exp_sec: Option<i64>,
    rexp_sec: Option<i64>,
    last_ref_ms: Option<i64>,
    domain: Option<String>,
}

fn auth_token_fields(
    raw: &serde_json::Value,
    decrypt_hint: Option<&str>,
) -> Result<AuthTokenFields, String> {
    let uid = as_str(fs_utils::dig(raw, &["uid"]))
        .unwrap_or_default()
        .trim()
        .to_string();
    if uid.is_empty() {
        return Err("auth 文件缺少 uid".into());
    }
    let access = extract_access_token_with_hint(raw, decrypt_hint)?;
    let refresh = as_str(fs_utils::dig(raw, &["refreshToken", "refresh_token"]))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "auth 文件 refreshToken 缺失或解密失败——拒绝只回写 AT 而保留库内旧 RT（防跨代次拼装凭证）"
                .to_string()
        })?;
    let exp_sec = as_ts_seconds(fs_utils::dig(
        raw,
        &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"],
    ))
    .or_else(|| {
        super::oauth::jwt_claims(&access)
            .and_then(|c| c.get("exp").and_then(|v| v.as_i64()))
    });
    let rexp_sec = as_ts_seconds(fs_utils::dig(
        raw,
        &["refreshExpiresAtMs", "refresh_expires_at_ms", "refreshExpiresAt", "refresh_expires_at"],
    ))
    .or_else(|| {
        super::oauth::jwt_claims(&refresh)
            .and_then(|c| c.get("exp").and_then(|v| v.as_i64()))
    });
    let last_ref_ms = ts_ms_loose(fs_utils::dig(raw, &["lastRefreshTime", "last_refresh_time"]));
    Ok(AuthTokenFields {
        uid,
        access,
        refresh,
        exp_sec,
        rexp_sec,
        last_ref_ms,
        domain: as_str(fs_utils::dig(raw, &["domain"])).filter(|s| !s.trim().is_empty()),
    })
}

/// 按池键反查账号 uid（切换/恢复后按槽位 user_id 锁定本次同步的 expected_uid）
pub(crate) fn pool_account_uid_by_id(state: &AppState, id: &str) -> Option<String> {
    let uid = load_pool(state)
        .accounts
        .into_iter()
        .find(|a| a.id == id)
        .map(|a| a.uid)
        .unwrap_or_default();
    if uid.trim().is_empty() { None } else { Some(uid) }
}

fn reload_wb_gateway_if_running(app: Option<&AppHandle>, state: &AppState) {
    let Some(app) = app else { return };
    if let Some(runtime_state) =
        app.try_state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>()
    {
        crate::commands::api_server::reload_pools_if_running(state, &runtime_state);
    }
}

fn sync_token_store_from_auth_path(
    state: &AppState,
    path: &std::path::Path,
    expected_uid: Option<&str>,
    source_label: &str,
    allow_clear_red_when_unchanged: bool,
) -> Result<(String, bool), String> {
    if !path.exists() {
        return Err(format!("{source_label}文件不存在（客户端当前未登录）"));
    }
    let mut raw = fs_utils::read_json::<serde_json::Value>(&path);
    if !raw.is_object() {
        return Err(format!("{source_label}内容不是合法 JSON 对象"));
    }
    let atrest = crate::workbuddy_atrest::decrypt_auth_file_fields(&mut raw);
    log_atrest_if_imperfect(state, &atrest);
    let f_hint = atrest.last_error.clone();
    // adopt 内部先做单调判定，再重新取字段（带解密 hint 报错）；为避免二次提取，
    // 这里把 hint 传入提取——直接用包装后的内联实现：
    sync_decrypted_with_hint(state, &raw, expected_uid, source_label, allow_clear_red_when_unchanged, f_hint.as_deref())
}

fn sync_decrypted_with_hint(
    state: &AppState,
    raw: &serde_json::Value,
    expected_uid: Option<&str>,
    source_label: &str,
    allow_clear_red_when_unchanged: bool,
    decrypt_hint: Option<&str>,
) -> Result<(String, bool), String> {
    let uid = as_str(fs_utils::dig(raw, &["uid"])).unwrap_or_default();
    if uid.trim().is_empty() {
        return Err(format!("{source_label}缺少 uid"));
    }
    if let Some(expected) = expected_uid.map(str::trim).filter(|s| !s.is_empty()) {
        if uid != expected {
            return Err(format!(
                "{source_label} uid={uid} 与本次目标账号 uid={expected} 不一致，跳过回写（避免把别的账号凭证写进该账号）"
            ));
        }
    }
    let acct = {
        let pool = load_pool(state);
        pool.accounts.iter().find(|a| a.uid == uid).cloned()
    };
    let Some(acct) = acct else {
        return Err(format!("{source_label} uid {uid} 不在账号池内"));
    };
    let refresh_lock = crate::tasks::wb_common::refresh_lock_for(&acct.id);
    let _refresh_guard = refresh_lock.lock().unwrap_or_else(|e| e.into_inner());

    let f = auth_token_fields(raw, decrypt_hint)?;
    let exp_ms = f.exp_sec.map(|s| s * 1000);
    if let Some(exp) = f.exp_sec {
        if exp <= chrono::Utc::now().timestamp() {
            return Err(format!("{source_label} access token 已过期（expiresAt={exp}），拒绝回写"));
        }
    }
    let creds = serde_json::json!({
        "access_token": f.access,
        "refresh_token": f.refresh,
        "expires_at_ms": exp_ms,
        "refresh_expires_at_ms": f.rexp_sec.map(|s| s * 1000),
        "last_refresh_ms": f.last_ref_ms,
        "uid": f.uid,
        "domain": f.domain,
    });
    // 在表锁临界区内基于最新记录做单调判定并落库，杜绝并发刷新落库后被本回写旧盖新
    let adopt = super::common::upsert_token_store_if(
        state,
        &acct.id,
        &creds,
        |latest| should_adopt_tokens(latest, &f.access, &f.refresh, exp_ms, f.last_ref_ms),
    )?;
    if adopt {
        crate::tasks::wb_common::clear_wb_401(&acct.id);
    }
    let cur_store_rec = crate::tasks::wb_common::load_token_store(state)
        .get("tokens")
        .and_then(|t| t.get(&acct.id))
        .cloned()
        .unwrap_or(serde_json::json!({}));

    let mut red_cleared = false;
    {
        let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut pool = load_pool(state);
        let mut pool_dirty = false;
        if let Some(a) = pool.accounts.iter_mut().find(|a| a.id == acct.id) {
            if adopt {
                if let Some(exp) = f.exp_sec {
                    a.access_token_expires_at = Some(a.access_token_expires_at.map_or(exp, |old| old.max(exp)));
                }
                if let Some(rexp) = f.rexp_sec {
                    a.refresh_token_expires_at = Some(a.refresh_token_expires_at.map_or(rexp, |old| old.max(rexp)));
                }
                a.auth_saved_at = Some(chrono::Utc::now().timestamp());
                pool_dirty = true;
            }
            let tokens_identical = {
                let old_at = as_str(fs_utils::dig(&cur_store_rec, &["access_token", "accessToken"]))
                    .unwrap_or_default();
                let old_rt = as_str(fs_utils::dig(&cur_store_rec, &["refresh_token", "refreshToken"]))
                    .unwrap_or_default();
                old_at == f.access && old_rt == f.refresh
            };
            // 被单调防倒退拒绝的旧源绝不清红标；仅「新源已采纳」或「源与库内完全一致」可清
            if adopt || (allow_clear_red_when_unchanged && tokens_identical) {
                if a.needs_relogin || !a.relogin_reason.is_empty() {
                    a.needs_relogin = false;
                    a.relogin_reason.clear();
                    red_cleared = true;
                    pool_dirty = true;
                }
            }
        }
        if pool_dirty {
            save_pool(state, &pool)?;
        }
    }
    if adopt {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "[wb-token-sync] 已从{source_label}采纳新凭证: {}（{}），新 RT fp={}，expires_at_ms={}，lastRefreshTime={:?}",
                acct.id,
                acct.nickname,
                crate::tasks::wb_common::rt_fp12(&f.refresh),
                exp_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                f.last_ref_ms,
            ),
        );
    } else if !red_cleared {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "[wb-token-sync] {source_label}凭证不比 token store 新（或与库内一致），跳过旧盖新: {}（{}）",
                acct.id, acct.nickname
            ),
        );
    }
    Ok((acct.id, adopt || red_cleared))
}

pub(crate) fn sync_token_store_from_live_auth_ex(
    state: &AppState,
    app: Option<&AppHandle>,
    expected_uid: Option<&str>,
    allow_clear_red_when_unchanged: bool,
) -> Result<(String, bool), String> {
    let path = auth_file_path_of(state);
    let (id, changed) = sync_token_store_from_auth_path(
        state,
        &path,
        expected_uid,
        "live auth 文件",
        allow_clear_red_when_unchanged,
    )?;
    if changed {
        reload_wb_gateway_if_running(app, state);
    }
    Ok((id, changed))
}

/// 免解密预检版同步：明文时间戳显示源不比 store 新时不触发解密探针，直接跳过。
/// 切走前捕获 live 现场、切后追平均走此入口；`expected_uid` 为 None 时按文件内 uid 匹配池账号。
pub(crate) fn sync_wb_live_auth_if_newer(
    state: &AppState,
    app: Option<&AppHandle>,
    expected_uid: Option<&str>,
) -> Result<Option<bool>, String> {
    let path = auth_file_path_of(state);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs_utils::read_json::<serde_json::Value>(&path);
    let uid = as_str(fs_utils::dig(&raw, &["uid"])).unwrap_or_default();
    if uid.is_empty() {
        return Ok(None);
    }
    if let Some(expected) = expected_uid.map(str::trim).filter(|s| !s.is_empty()) {
        if uid != expected {
            return Ok(None);
        }
    }
    let acct = {
        let pool = load_pool(state);
        pool.accounts.iter().find(|a| a.uid == uid).cloned()
    };
    let Some(acct) = acct else { return Ok(None) };
    let store_rec = crate::tasks::wb_common::load_token_store(state)
        .get("tokens")
        .and_then(|t| t.get(&acct.id))
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let (exp_ms, last_ref) = plain_auth_exp_and_last_ref(&raw);
    if !precheck_auth_newer(&store_rec, exp_ms, last_ref) {
        return Ok(Some(false));
    }
    let (_id, changed) = sync_token_store_from_live_auth_ex(state, app, Some(&acct.uid), false)?;
    Ok(Some(changed))
}

/// 启动自愈：对「快照 auth 比 token store 新」的池账号（典型：切走回写进了快照但漏同步 token store），
/// 解密快照 auth 并把新一代 AT/RT 采纳回 token store、清除误置的 needs_relogin、热重载网关池。
/// 预检用明文 expiresAt/lastRefreshTime，只对确有更新的账号跑一次解密，不触网不轮换。
pub(crate) fn reconcile_wb_token_store_from_snapshots(
    state: &AppState,
    app: Option<&AppHandle>,
) -> usize {
    let pool = load_pool(state);
    let mut healed_ids: Vec<String> = Vec::new();
    for acct in &pool.accounts {
        if acct.id.trim().is_empty() || acct.uid.trim().is_empty() {
            continue;
        }
        let slot_auth = state
            .data_dir
            .join("data")
            .join("profiles_workbuddy")
            .join(&acct.id)
            .join("auth")
            .join("workbuddy-desktop.info");
        if !slot_auth.is_file() {
            continue;
        }
        let mut raw = fs_utils::read_json::<serde_json::Value>(&slot_auth);
        if !raw.is_object() {
            continue;
        }
        let file_uid = as_str(fs_utils::dig(&raw, &["uid"])).unwrap_or_default();
        if file_uid != acct.uid {
            continue;
        }
        let store_rec = crate::tasks::wb_common::load_token_store(state)
            .get("tokens")
            .and_then(|t| t.get(&acct.id))
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let (exp_ms, last_ref) = plain_auth_exp_and_last_ref(&raw);
        if !precheck_auth_newer(&store_rec, exp_ms, last_ref) {
            continue;
        }
        let atrest = crate::workbuddy_atrest::decrypt_auth_file_fields(&mut raw);
        log_atrest_if_imperfect(state, &atrest);
        let hint = atrest.last_error.as_deref();
        match sync_decrypted_with_hint(
            state,
            &raw,
            Some(&acct.uid),
            "快照 auth 文件（启动自愈）",
            false,
            hint,
        ) {
            Ok((_id, changed)) if changed => healed_ids.push(acct.id.clone()),
            Ok(_) => {}
            Err(e) => {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("[wb-token-sync] 启动快照自愈跳过 {}（{}）: {e}", acct.id, acct.nickname),
                );
            }
        }
    }
    if !healed_ids.is_empty() {
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "[wb-token-sync] 启动自愈完成：从较新快照补齐 {} 个账号凭证并清除误标红标: {}",
                healed_ids.len(),
                healed_ids.join(", ")
            ),
        );
        reload_wb_gateway_if_running(app, state);
    }
    healed_ids.len()
}

/// 切号/恢复后延迟追平监听：客户端启动后常在 30~120s 才真正完成令牌刷新并回写 live auth，
/// 而切后同步在刷新前就执行（采纳的只是恢复进去的旧快照）。此线程每 10s 读一次明文时间戳
///（不解密、无开销），一旦发现 live auth 的 lastRefreshTime/expiresAt 超过切完时的基线且 uid
/// 仍为本次目标，立即采纳进 token store 并热重载网关池。最长监听 180s，成功采纳一次即退出。
pub(crate) fn spawn_wb_post_switch_token_watch(
    state: &AppState,
    app: &AppHandle,
    expected_uid: Option<String>,
) {
    let path = auth_file_path_of(state);
    let base_raw = fs_utils::read_json::<serde_json::Value>(&path);
    let (base_exp, base_lref) = plain_auth_exp_and_last_ref(&base_raw);
    let state_c = state.clone();
    let app_c = app.clone();
    std::thread::spawn(move || {
        for _ in 0..18 {
            std::thread::sleep(std::time::Duration::from_secs(10));
            let raw = fs_utils::read_json::<serde_json::Value>(&path);
            if !raw.is_object() {
                continue;
            }
            let uid = as_str(fs_utils::dig(&raw, &["uid"])).unwrap_or_default();
            if let Some(exp_uid) = expected_uid.as_deref().filter(|s| !s.is_empty()) {
                if uid != exp_uid {
                    continue;
                }
            }
            let (exp_ms, lref) = plain_auth_exp_and_last_ref(&raw);
            let refreshed = match (lref, base_lref) {
                (Some(l), Some(bl)) => l > bl,
                (Some(l), None) => l > 0,
                _ => false,
            } || match (exp_ms, base_exp) {
                (Some(e), Some(be)) => e > be,
                (Some(_), None) => true,
                _ => false,
            };
            if !refreshed {
                continue;
            }
            match sync_token_store_from_live_auth_ex(&state_c, Some(&app_c), expected_uid.as_deref(), false) {
                Ok((id, true)) => {
                    fs_utils::app_log(
                        &state_c.data_dir,
                        &format!("[wb-token-sync] 客户端登录后令牌刷新已自动追平 token store 并热重载网关: {id}"),
                    );
                    return;
                }
                Ok(_) => return,
                Err(e) => {
                    fs_utils::app_log(
                        &state_c.data_dir,
                        &format!("[wb-token-sync] 客户端刷新后延迟追平暂未采纳: {e}"),
                    );
                }
            }
        }
    });
}

// ── M3 凭证续期（F-09，Rust 侧手动触发；schtasks 每周兜底走 python --renew-only）──

/// 刷新单账号凭证：读 token store（双源副本）→ POST plugin refresh → 回写。
/// 客户端运行中跳过 auth 文件写入（只更新工具侧副本，F-10 保证谁新用谁）。
/// force=false（默认）时惰性：accessToken 剩余有效期充足则跳过续期（减少无谓
/// refresh 调用——refresh 端点可能轮换 refreshToken，减少轮换面）；
/// force=true 强制续期（手动按钮使用）。
#[tauri::command(async)]
pub fn workbuddy_refresh_token(
    app: AppHandle,
    state: State<AppState>,
    user_id: String,
    force: Option<bool>,
) -> Result<String, String> {
    // 每账号续期互斥（审查 P1）：并发触发同一账号续期时后到者直接拒绝，
    // 避免双请求交错回写 token store / 账号池造成凭证覆盖竞态
    let acct_lock = {
        let mut table = wb_renew_locks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        table
            .entry(user_id.clone())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let _renew_guard = acct_lock
        .try_lock()
        .map_err(|_| "该账号正在续期中，请等待当前续期完成后再试".to_string())?;

    // 只读快照取账号（clone）：网络续期期间不持池副本（原实现持有旧副本跨 30s
    // 网络，写回会整体抹掉窗口内的导入/删除/其他回写——lost-update）
    let acct = {
        let pool = load_pool(&state);
        pool.accounts
            .iter()
            .find(|a| a.id == user_id)
            .ok_or_else(|| format!("账号不存在: {user_id}"))?
            .clone()
    };


    // 惰性续期门（force=false 时生效）：判定抽为纯函数 lazy_renew_skippable。
    // expires_at 缺失时放行（无法判定就续一次，顺带拿到准确的 expiresIn）。
    // issue #298 P3 探活旁路：近期（6h 内）观测到 401 的账号不受惰性门限制——
    // AT 剩余有效期再充足也可能是已被上游吊销的旧 token，强制真发一次刷新探活
    if !force.unwrap_or(false)
        && lazy_renew_skippable(acct.access_token_expires_at, chrono::Utc::now().timestamp())
        && !crate::tasks::wb_common::recent_wb_401(&acct.id)
    {
        let remaining = acct.access_token_expires_at.unwrap_or_default() - chrono::Utc::now().timestamp();
        return Err(format!(
            "凭证剩余有效期 {:.1} 小时，暂无需续期（如需立即续期请使用手动续期）",
            remaining as f64 / 3600.0
        ));
    }

    // 双源取值「谁新用谁」（审查 P1）：token store 副本与桌面 auth 文件都可能被更新
    // （客户端运行时刷新 auth 文件，工具侧续期刷新 token store）。分别解析两源的
    // refresh 到期时间（as_ts_seconds 统一归一为秒：整数毫秒/秒与 RFC3339 字符串均可），
    // 取到期更晚的一源作为生效 refresh_token；无到期信息的源视为 0（最旧），
    // 同新/均无到期时优先工具侧 store 副本（保持原有语义）。
    // auth 文件仅在 uid 与本账号匹配时采信，防止把客户端当前登录的其他账号 token 串号。
    let store: serde_json::Value = crate::tasks::wb_common::load_token_store(&state);
    let rec = store.get("tokens").and_then(|t| t.get(&acct.id)).cloned().unwrap_or_default();
    let store_cand = (
        as_str(fs_utils::dig(&rec, &["refresh_token"])),
        as_ts_seconds(fs_utils::dig(&rec, &["refresh_expires_at_ms", "refreshExpiresAt", "refresh_expires_at"]))
            .or_else(|| as_ts_seconds(fs_utils::dig(&rec, &["expires_at_ms"]))),
    );
    let mut auth_raw = fs_utils::read_json::<serde_json::Value>(&auth_file_path_of(&state));
    // issue #198：新格式 auth 文件 refreshToken 为 $wbEncrypted 包裹——续期是用户
    // 显式操作，探针解密数秒可接受；uid 为明文，下方匹配门卫语义不变。
    // （tasks 侧 effective_creds 热路径有意不接解密：探针不可入高频链，401 自愈兜底）
    let atrest = crate::workbuddy_atrest::decrypt_auth_file_fields(&mut auth_raw);
    log_atrest_if_imperfect(&state, &atrest);
    let auth_cand = {
        let fuid = as_str(fs_utils::dig(&auth_raw, &["uid"]));
        if fuid.as_deref() == Some(acct.uid.as_str()) && !acct.uid.is_empty() {
            (
                as_str(fs_utils::dig(&auth_raw, &["refreshToken", "refresh_token"])),
                as_ts_seconds(fs_utils::dig(&auth_raw, &["refreshExpiresAt", "refresh_expires_at"]))
                    .or_else(|| as_ts_seconds(fs_utils::dig(&auth_raw, &["expiresAtMs", "expiresAt"]))),
            )
        } else {
            (None, None)
        }
    };
    let pick_newer = |a: &(Option<String>, Option<i64>), b: &(Option<String>, Option<i64>)| -> Option<String> {
        let a_tok = a.0.as_deref().filter(|t| !t.is_empty());
        let b_tok = b.0.as_deref().filter(|t| !t.is_empty());
        match (a_tok, b_tok) {
            (Some(x), Some(y)) => {
                if b.1.unwrap_or(0) > a.1.unwrap_or(0) {
                    Some(y.to_string())
                } else {
                    Some(x.to_string())
                }
            }
            (Some(x), None) => Some(x.to_string()),
            (None, Some(y)) => Some(y.to_string()),
            (None, None) => None,
        }
    };
    let refresh = pick_newer(&store_cand, &auth_cand).ok_or_else(|| {
        // issue #198 口径拉齐：auth 源 refreshToken 仍为 $wbEncrypted 包裹（解密失败）
        // 且 store 副本亦无值时，报「需重新登录」会误导——重登录后 auth 文件仍是加密
        // 形态。附解密失败原因，与 scan/import 的包裹感知报错（common.rs）同口径
        let rt_wrapper = fs_utils::dig(&auth_raw, &["refreshToken"])
            .map(crate::workbuddy_atrest::is_encrypted_wrapper)
            .unwrap_or(false);
        if rt_wrapper {
            format!(
                "该账号无 refreshToken（不可刷新）：auth 文件 refreshToken 为客户端字段级加密形态（$wbEncrypted）\
                 且自动解密未成功（{}），工具侧亦无副本；请确认本机已安装 WorkBuddy / CodeBuddy 桌面客户端后重试",
                atrest.last_error.as_deref().unwrap_or("原因未知")
            )
        } else {
            "该账号无 refreshToken（不可刷新，需重新登录）".to_string()
        }
    })?;
    if refresh.is_empty() {
        return Err("该账号 refreshToken 为空（不可刷新，需重新登录）".into());
    }

    // 红线：X-Refresh-Token 仅出现在 refresh 端点；30s 超时（审查 P2，与其余 ureq 调用点一致）
    // G-2 收敛：刷新端点经 region_refresh_url 按账号 domain 分区（token rec 的 domain
    // 是区域判定唯一真源；混居残留的国际账号也能打到正确端点，CN 账号 domain 空回落国内端点）
    let domain = as_str(fs_utils::dig(&rec, &["domain"])).unwrap_or_default();
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(30))
        .build();
    let global_region = domain.contains(".workbuddy.ai");
    let access_now = as_str(fs_utils::dig(&rec, &["access_token"]))
        .filter(|s| !s.trim().is_empty())
        .or_else(|| as_str(fs_utils::dig(&auth_raw, &["accessToken", "access_token"])))
        .unwrap_or_default();
    let uid_now = as_str(fs_utils::dig(&rec, &["uid"]))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| acct.uid.clone());
    let mut req = agent.post(crate::tasks::wb_common::region_refresh_url(&domain));
    if global_region {
        req = req
            .set("Authorization", "Bearer")
            .set("User-Agent", &crate::tasks::wb_common::REGION_GLOBAL.ua)
            .set("X-Refresh-Token", &refresh)
            .set("X-Auth-Refresh-Source", "workbuddy")
            .set("Content-Type", "application/json");
    } else {
        for (k, v) in crate::tasks::wb_common::cn_refresh_headers(&uid_now, &access_now, &refresh) {
            req = req.set(&k, &v);
        }
    }
    let resp = req.send_string("{}");
    let body: serde_json::Value = match resp {
        Ok(r) => r.into_json().unwrap_or_default(),
        Err(ureq::Error::Status(code, r)) => {
            // issue #118：读错误响应体透传上游 error/error_description，便于区分会话失效与账号封禁
            return Err(crate::tasks::wb_common::refresh_fail_msg(
                code,
                r,
                &format!("刷新失败（HTTP {code}）：refresh token 可能已失效，需重新登录"),
            ));
        }
        Err(e) => return Err(format!("刷新请求失败: {e}")),
    };
    let new_access = as_str(fs_utils::dig(&body, &["accessToken"])).ok_or("刷新响应中无 accessToken")?;
    let new_refresh = as_str(fs_utils::dig(&body, &["refreshToken"]));
    // 审查修复（第五/六轮收敛）：expires_in_secs 过滤 0/负值/数字串漂移，非法回 None
    let expires_in: Option<i64> =
        fs_utils::dig(&body, &["expiresIn"]).and_then(|v| crate::tasks::wb_common::expires_in_secs(&v));
    let refresh_expires_in: Option<i64> = fs_utils::dig(&body, &["refreshExpiresIn"])
        .and_then(|v| crate::tasks::wb_common::expires_in_secs(&v));
    let now_ms = chrono::Utc::now().timestamp_millis();
    let exp_ms = expires_in.map(|s| now_ms + s * 1000);
    let rexp_ms = refresh_expires_in.map(|s| now_ms + s * 1000);

    // 回写工具侧副本 + 账号池过期时间
    let mut creds = serde_json::json!({
        "access_token": new_access,
        "refresh_token": new_refresh,
        "expires_at_ms": exp_ms,
        "refresh_expires_at_ms": rexp_ms,
        "last_refresh_ms": now_ms,
        "uid": acct.uid,
        "domain": domain,
    });
    // 审查修复（M19）：上游未回发新 refreshToken（缺失/空串）时保留本次刷新成功
    // 所用的旧 rt——upsert_token_store 是「非 null 才覆盖」的合并语义，空串非 null
    // 会穿透覆盖 store 旧 rt，导致下轮刷新拿已作废的空串必然失败（被迫重登）
    if new_refresh.as_deref().map(str::trim).unwrap_or("").is_empty() {
        creds["refresh_token"] = serde_json::json!(refresh);
    }
    upsert_token_store(&state, &acct.id, &creds)?;
    // 短临界区写回：重读最新池 → 按 id 更新仍存在的账号；窗口内账号已被删除
    // 则跳过池回写（token store 副本已更新，删除方本就不保留该账号）
    {
        let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut pool = load_pool(&state);
        if let Some(a) = pool.accounts.iter_mut().find(|a| a.id == acct.id) {
            // 审查修复（Low 收口）：响应缺 expiresIn/refreshExpiresIn 时保留池内
            // 旧值——清成 None 会让 lazy_renew_skippable 恒放行、兜底续期每轮必刷
            // （对齐 buddy_ai_refresh_impl 池回写 .or(旧值) 同口径）
            a.access_token_expires_at = exp_ms.map(|m| m / 1000).or(a.access_token_expires_at);
            a.refresh_token_expires_at = rexp_ms.map(|m| m / 1000).or(a.refresh_token_expires_at);
            a.needs_relogin = false;
            a.relogin_reason.clear();
            save_pool(&state, &pool)?;
        }
    }
    fs_utils::app_log(&state.data_dir, &format!("WorkBuddy 凭证续期成功: {}", acct.id));
    // issue #298 P3：续期成功 = 凭证可用性重新建立，清除近期 401 可疑标记
    crate::tasks::wb_common::clear_wb_401(&acct.id);
    // 池内 jwt 快照同步拨新 + 解除 disabled，运行中网关立即使用新 AT 无需等 401
    reload_wb_gateway_if_running(Some(&app), &state);
    Ok("凭证已续期".into())
}

/// 惰性续期判定（纯函数化便于单测）：true = 可跳过（剩余有效期充足）。
/// 跳过 = accessToken 剩余 > 24h——refresh 端点可能轮换 refreshToken，减少无谓轮换。
/// expires_at 缺失 → false（放行刷新，顺带拿到准确的 expiresIn）。
fn lazy_renew_skippable(access_token_expires_at: Option<i64>, now_ts: i64) -> bool {
    const WB_LAZY_RENEW_MIN_SECS: i64 = 24 * 3600;
    match access_token_expires_at {
        None => false,
        Some(exp) => exp - now_ts > WB_LAZY_RENEW_MIN_SECS,
    }
}

// ── API 网关 WB 上游取号（T2.1）───────────────────────────────────────────

/// 按池键（wb-xxxx 工具侧 id）反查上游真实用户 id（X-User-Id 用）。
///
/// WB 账号的身份有两层：池键 `id`（wb-<sha256 前12位>，本地稳定键，用于 token
/// store / 白名单 / 指纹）与上游 `uid`（如 729e4cf4-…，真正的 X-User-Id）。
/// 请求上游时必须用后者；用池键会被 APISIX 判 invalid_token（目录接口 401）。
/// 缺 uid 的旧条目返回 None，调用侧退回原值。
pub(crate) fn wb_upstream_uid_of(data_dir: &std::path::Path, pool_key: &str) -> Option<String> {
    // 直读 wb_accounts 表（不经 AppState）：调用方（手动命令/调度器/CLI）在进入
    // wb_catalog_sync_impl 前已各自持有 AppState，impl 内逐账号反查走 data_dir
    // 直读即可，无需再穿透 state（池数据以库为准，循环中途的删除/变更自然生效）
    let pool: WbPool =
        serde_json::from_value(crate::store::docs::wb_pool_load(&crate::store::db(data_dir)))
            .unwrap_or_default();
    pool.accounts
        .iter()
        .find(|a| a.id == pool_key)
        .map(|a| a.uid.trim().to_string())
        .filter(|u| !u.is_empty())
}

/// 汇总 WB 上游账号：账号池启用账号 + token store 凭证 → WbSyncAccount。
/// 区域判定（§5.2）：domain 含 `.workbuddy.ai` → Global（chat 全走 www.workbuddy.ai）。
/// 仅纳入有工具侧凭证副本的账号（auth 文件为只读态，不在此兜底）。
pub(crate) fn wb_upstream_accounts(state: &AppState) -> Vec<crate::api_server::pool::WbSyncAccount> {
    let pool = load_pool(state);
    let store: serde_json::Value = crate::tasks::wb_common::load_token_store(state);
    let tokens = store
        .get("tokens")
        .and_then(|t| t.as_object())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for a in &pool.accounts {
        let rec = tokens.get(&a.id).cloned().unwrap_or_default();
        let token = as_str(fs_utils::dig(&rec, &["access_token"])).unwrap_or_default();
        if token.is_empty() {
            continue;
        }
        let domain = as_str(fs_utils::dig(&rec, &["domain"])).unwrap_or_default();
        let eid = as_str(fs_utils::dig(&rec, &["enterprise_id", "enterpriseId"])).unwrap_or_default();
        out.push(crate::api_server::pool::WbSyncAccount {
            uid: a.id.clone(),
            name: if a.nickname.is_empty() { a.id.clone() } else { a.nickname.clone() },
            token,
            domain: domain.clone(),
            enterprise_id: eid,
            global_region: domain.contains(".workbuddy.ai"),
            // 11140 事故批 P0：账号出站代理随装配入池（对话/生图/刷新全链路同出口）
            proxy_url: a.proxy_url.clone().filter(|s| !s.trim().is_empty()),
            credits: a.credits_balance,
            credits_expire_at: a.credits_expire_at,
            // 条目级快照采集时间（issue #91 缓存保鲜）：宽容解析 → unix 秒（B1），
            // 池用于 reserve 过滤新鲜度判断（陈旧快照 fail-open）。
            // 此前裸用 parse_from_rfc3339，对历史无偏移裸串恒失败 → 恒 None
            credits_fetched_at: a
                .credits_fetched_at
                .as_deref()
                .and_then(crate::fs_utils::parse_ts_loose),
            needs_relogin: a.needs_relogin,
            group_id: a.group_id.clone(),
        });
    }
    out
}

// ── 账号库导入导出扩展（F-46 扩展，批次3 T3.6）────────────────────────────

/// 导出账号池（F-46 扩展）：元数据必含；include_credentials=true 时附工具侧凭证副本
///（迁移场景用；导出文件等同密码，由调用方提示）。与 Trae accounts_export_raw 同语义。
/// `ids=None` 导出全部；`ids=Some(...)` 仅导出指定账号 id。
#[tauri::command(async)]
pub fn workbuddy_accounts_export(
    state: State<AppState>,
    include_credentials: Option<bool>,
    ids: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let pool = load_pool(&state);
    let include_cred = include_credentials.unwrap_or(false);
    let selected: Option<std::collections::HashSet<String>> = ids.map(|list| list.into_iter().collect());
    let store: serde_json::Value = if include_cred {
        crate::tasks::wb_common::load_token_store(&state)
    } else {
        serde_json::json!({})
    };
    let tokens = store.get("tokens").cloned().unwrap_or(serde_json::Value::Null);
    let tag_map = crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));
    let accounts: Vec<serde_json::Value> = pool
        .accounts
        .iter()
        .filter(|a| selected.as_ref().map_or(true, |set| set.contains(&a.id)))
        .map(|a| {
            let mut v = serde_json::json!({
                "id": a.id,
                "uid": a.uid,
                "nickname": a.nickname,
                "phone_masked": a.phone_masked,
                "edition_type": a.edition_type,
                "access_token_expires_at": a.access_token_expires_at,
                "refresh_token_expires_at": a.refresh_token_expires_at,
                "group_id": a.group_id,
                "note": a.note,
                // 共享标签绑定（tag id 数组；标签定义属全局数据不随文件携带）
                "tags": tag_map.get(&a.id).cloned().unwrap_or_default(),
            });
            if include_cred {
                v["credential"] = tokens.get(&a.id).cloned().unwrap_or(serde_json::Value::Null);
            }
            v
        })
        .collect();
    Ok(serde_json::json!({
        "kind": "aiwork-workbuddy-pool",
        "version": 1,
        "exported_at": fs_utils::now_iso(),
        "include_credentials": include_cred,
        "accounts": accounts,
    }))
}

/// 账号库导入（F-46 扩展）：解析导出文件 → 逐账号按 uid 幂等入池
///（已存在（同 uid，可能换 token/异机 id）原位更新并保留原 id，不重复入池）+ 凭证回写 token store。
/// P2：tags 字段恢复共享标签绑定（仅本机已存在的 tag id，未知 id 忽略）。
#[tauri::command(async)]
pub fn workbuddy_accounts_import(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    if payload.get("kind").and_then(|v| v.as_str()) != Some("aiwork-workbuddy-pool") {
        return Err("文件格式无法识别（缺少 aiwork-workbuddy-pool 标记）".into());
    }
    let accounts = payload
        .get("accounts")
        .and_then(|v| v.as_array())
        .ok_or("导出文件缺少 accounts 数组")?;
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut with_cred = 0usize;
    // 审查 P1：被拒绝条目逐条标注原因（id 非法/缺失的不入池，避免注入任意目录名）
    let mut rejected: Vec<serde_json::Value> = Vec::new();
    // 读-改-写互斥：罩住 load→逐条合并→save 全段，防并发写方用旧副本整文档覆盖丢账号；
    // 循环内 upsert_token_store 与池锁无嵌套，持锁调用无死锁（同 qoder data_io 先例）
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(&state);
    // 幽灵分组防御（对齐 qoder 导入侧）：预载共享分组定义，新增条目的 group_id
    // 指向不存在分组（异机导入未随载荷携带定义/本地已删分组）时回落「未分组」——
    // 聚合落空的幽灵引用不如显式未分组。与 tag_defs 同一 defs 短锁读取：
    // 池锁不隔离 defs 写方（defs 写方只持 group_defs_lock），须靠 defs 短锁
    // 保证与并发标签/分组增删的 RMW 快照一致（与 qoder 侧同构）
    let (tag_defs, valid_group_ids) = {
        let _defs = state
            .group_defs_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tag_defs =
            crate::store::docs::tags_load(&crate::store::db(&state.data_dir));
        let valid_group_ids: std::collections::HashSet<String> =
            crate::store::docs::group_defs_load(&crate::store::db(&state.data_dir))
                .into_iter()
                .map(|g| g.id)
                .collect();
        (tag_defs, valid_group_ids)
    };
    let mut tag_bindings: Vec<(String, Vec<String>)> = Vec::new();
    let mut tags_ignored = 0usize;
    // 凭证先收集、save_pool 成功后统一落库逐条聚合（对齐 qoder 先例）：原实现
    // 循环内 upsert_token_store 带 ?，某条失败整次导入中断且无明细，账号半成品
    let mut cred_writes: Vec<(String, serde_json::Value)> = Vec::new();
    for a in accounts {
        let id = a.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if id.is_empty() {
            rejected.push(serde_json::json!({ "id": id, "reason": "缺少 id" }));
            continue;
        }
        // id 安全校验（审查 P1）：字符集白名单，杜绝 `..`/绝对路径/分隔符注入
        if let Err(e) = fs_utils::ensure_uid_safe(&id) {
            rejected.push(serde_json::json!({ "id": id, "reason": e }));
            continue;
        }
        // id 规则校验（审查 P1）：须与池内生成规则一致——wb-<sha256 前 12 位十六进制小写>
        let hex = id.strip_prefix("wb-").unwrap_or("");
        let id_valid = hex.len() == 12 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !id_valid {
            rejected.push(serde_json::json!({ "id": id, "reason": "id 不符合 wb-<12位十六进制小写> 规则" }));
            continue;
        }
        // §4.7 兼容窗口：凭证 rec 的 domain 含 .workbuddy.ai = 国际账号，拒绝入 CN 池
        // （迁移仅一次性兜底，导入侧拦截防混居复发；国际账号统一走 BuddyAi 页导入）
        let cred_domain = a.get("credential").and_then(|c| c.get("domain")).and_then(|v| v.as_str());
        if is_intl_credential(cred_domain, None) {
            rejected.push(serde_json::json!({
                "id": id,
                "reason": "国际版账号（workbuddy.ai），请走 BuddyAi 页导入（buddy-ai 独立池）",
            }));
            continue;
        }
        // 按 uid 幂等（uid 优先，id 兜底，同 find_uid_or_id）：命中 → 原位更新并保留原 id
        // （换 token / 异机 id 的同账号不再产生重复条目，快照与分组引用不悬空）。
        // group_id/note/phone_masked 属本地/用户可编辑数据，更新时不覆盖，仅新增时采用。
        let entry_uid = a.get("uid").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if let Some(x) = find_uid_or_id(&mut pool, &entry_uid, &id) {
            if !entry_uid.is_empty() {
                x.uid = entry_uid;
            }
            let nickname = a.get("nickname").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if !nickname.is_empty() {
                x.nickname = nickname;
            }
            let edition = a.get("edition_type").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if !edition.is_empty() {
                x.edition_type = edition;
            }
            if let Some(v) = a.get("access_token_expires_at").and_then(|v| v.as_i64()) {
                x.access_token_expires_at = Some(v);
            }
            if let Some(v) = a.get("refresh_token_expires_at").and_then(|v| v.as_i64()) {
                x.refresh_token_expires_at = Some(v);
            }
            x.auth_saved_at = Some(chrono::Utc::now().timestamp());
            updated += 1;
            crate::commands::tags::collect_import_tags(a, &x.id, &tag_defs, &mut tag_bindings, &mut tags_ignored);
            // 凭证副本收集（导出时含凭证才有效）：写回保留的原 id 名下，与池条目对齐
            if let Some(cred) = a.get("credential").filter(|c| c.is_object()) {
                cred_writes.push((x.id.clone(), cred.clone()));
            }
            continue;
        }
        // 新增条目 group_id 指向不存在分组 → 回落「未分组」（空串）
        let entry_gid = a.get("group_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let entry_gid = if entry_gid.is_empty() || valid_group_ids.contains(&entry_gid) {
            entry_gid
        } else {
            String::new()
        };
        pool.accounts.push(WorkBuddyAccount {
            id: id.clone(),
            uid: entry_uid,
            nickname: a.get("nickname").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            phone_masked: a.get("phone_masked").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            edition_type: a.get("edition_type").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            access_token_expires_at: a.get("access_token_expires_at").and_then(|v| v.as_i64()),
            refresh_token_expires_at: a.get("refresh_token_expires_at").and_then(|v| v.as_i64()),
            group_id: entry_gid,
            note: a.get("note").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            auth_saved_at: Some(chrono::Utc::now().timestamp()),
            ..Default::default()
        });
        added += 1;
        crate::commands::tags::collect_import_tags(a, &id, &tag_defs, &mut tag_bindings, &mut tags_ignored);
        // 凭证副本收集（导出时含凭证才有效）
        if let Some(cred) = a.get("credential").filter(|c| c.is_object()) {
            cred_writes.push((id.clone(), cred.clone()));
        }
    }
    save_pool(&state, &pool)?;
    // 标签绑定落 account_tags 表（uid 键跨池通用；池锁仍持有——账号与标签同批恢复）：
    // 走 account_tags_set_inner（持 group_defs_lock 校验标签存在性）而非盲写——
    // 收集→落库窗口内被并发删除的标签按「未知标签忽略」记数 + 日志，不再写入
    // 指向已删标签的幽灵绑定。持池锁期间取 defs 锁（锁序池锁→defs锁）
    let mut tags_restored = 0usize;
    for (uid, ids) in &tag_bindings {
        match crate::commands::tags::account_tags_set_inner(&state, uid, ids) {
            Ok(()) => tags_restored += ids.len(),
            Err(e) if e.starts_with("标签不存在") => {
                tags_ignored += ids.len();
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("workbuddy 导入: 标签绑定跳过（落库时标签已被并发删除，按未知标签忽略）uid={uid}: {e}"),
                );
            }
            Err(e) => rejected.push(serde_json::json!({
                "id": uid,
                "reason": format!("账号已入池，但标签绑定落库失败：{e}（重新导入可补齐）"),
            })),
        }
    }
    // 凭证统一落库逐条聚合：单条失败不中断（账号已入池，重新导入可补齐）
    for (final_id, rec) in cred_writes {
        match upsert_token_store(&state, &final_id, &rec) {
            Ok(()) => with_cred += 1,
            Err(e) => rejected.push(serde_json::json!({
                "id": final_id,
                "reason": format!("账号已入池，但凭证落库失败：{e}（重新导入可补齐）"),
            })),
        }
    }
    fs_utils::app_log(
        &state.data_dir,
        &format!("workbuddy: 账号库导入 新增 {added} / 更新 {updated} / 带凭证 {with_cred} / 拒绝 {} / 标签绑定恢复 {tags_restored}（未知标签忽略 {tags_ignored}）", rejected.len()),
    );
    crate::api_server::org_index::invalidate(&state.data_dir);
    // 网关池热重载（对齐 Trae accounts_import / qoder data_io 口径）：新增/更新
    // 账号凭证后不重载，运行中的网关看不到新凭证。先释放池锁（锁序纪律）
    drop(_guard);
    crate::commands::api_server::reload_pools_if_running(&state, runtime.inner());
    // skipped 保留为旧版前端兼容字段：旧语义「同 id 跳过」已改为按 uid 原位合并（updated）
    Ok(serde_json::json!({ "added": added, "updated": updated, "skipped": 0, "with_credentials": with_cred, "rejected": rejected, "tags_restored": tags_restored, "tags_ignored": tags_ignored }))
}

#[cfg(test)]
mod tests {
    use super::{
        as_str, as_ts_seconds, extract_access_token_with_hint, is_intl_credential,
        lazy_renew_skippable, merge_auth_entry, AuthMerge, WorkBuddyAccount, WbPool,
    };
    use super::{
        auth_token_fields, plain_auth_exp_and_last_ref, precheck_auth_newer, should_adopt_tokens,
        ts_ms_loose,
    };
    // auth_key_names / extract_access_token 仅测试直用（非测试代码已改经
    // extract_access_token_with_hint 间接引用）
    use super::super::common::{auth_key_names, extract_access_token};
    use crate::fs_utils;

    /// 回归（目录同步 401）：wb_upstream_uid_of 必须按池键反查到上游真 uid，
    /// 而不是把池键（wb-xxxx）当 X-User-Id 发上游。此前 wb_catalog_sync_impl
    /// 直接拿 WbSyncAccount.uid（= 池键）当 uid，APISIX 判 invalid_token →
    /// 模型目录永远同步失败，而同一 token 的积分刷新（走 effective_creds 取
    /// 真 uid）却正常。缺 uid 的旧条目返回 None，调用侧退回原值（行为不变）。
    #[test]
    fn wb_upstream_uid_of_maps_pool_key_to_real_uid() {
        let dir = std::env::temp_dir().join(format!(
            "wb-uid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pool = WbPool {
            accounts: vec![
                WorkBuddyAccount {
                    id: "wb-cbec8f8cdb81".into(),
                    uid: "729e4cf4-cf98-411e-bbc3-9141d6e9c6a6".into(),
                    ..Default::default()
                },
                WorkBuddyAccount {
                    // 缺 uid 的旧条目：反查应返回 None 而不是空串
                    id: "wb-legacy000000".into(),
                    uid: "   ".into(),
                    ..Default::default()
                },
            ],
        };
        let v = serde_json::to_value(&pool).unwrap();
        crate::store::docs::wb_pool_save(&crate::store::db(&dir), &v).unwrap();

        assert_eq!(
            super::wb_upstream_uid_of(&dir, "wb-cbec8f8cdb81").as_deref(),
            Some("729e4cf4-cf98-411e-bbc3-9141d6e9c6a6"),
            "池键必须映射到上游真 uid"
        );
        assert_eq!(super::wb_upstream_uid_of(&dir, "wb-legacy000000"), None);
        assert_eq!(super::wb_upstream_uid_of(&dir, "wb-不存在"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-11-10 加固回归：CB 槽位「快照异常」判定容忍 meta 污染——槽内
    /// vscdb genie.userId 与账号一致时，meta.uid 被他端 uid 污染不判异常，
    /// 仅缺登录令牌仍判异常；内容身份不一致/缺失维持原口径。
    #[test]
    fn cb_slot_invalid_tolerates_polluted_meta_when_content_identity_matches() {
        let dir = std::env::temp_dir().join(format!(
            "sw-cb-invalid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("slot-1").join("vscdb")).unwrap();
        let acct_uid = "a7cd23f1-efa8-4cf7-a837-3022d3a30c78";
        let polluted = "c93377d8-e509-456c-90d7-2b1f22b494fb";

        // 内容身份一致 + meta 污染 + 令牌在 → 不判异常（此前误报红标的形态）
        std::fs::write(
            dir.join("slot-1").join("meta.json"),
            format!(r#"{{"uid":"{polluted}"}}"#),
        )
        .unwrap();
        std::fs::write(
            dir.join("slot-1").join("vscdb").join("storage.json"),
            format!(r#"{{"genie.userId":"{acct_uid}"}}"#),
        )
        .unwrap();
        let db = dir.join("slot-1").join("vscdb").join("state.vscdb");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            [
                r#"secret://{"extensionId":"tencent-cloud.coding-copilot","key":"planning-genie.new.accessTokencn"}"#,
                "token",
            ],
        )
        .unwrap();
        drop(conn);
        assert!(
            !super::cb_slot_invalid(&dir, "slot-1", acct_uid),
            "内容身份一致 + 令牌在：meta 污染不得判异常"
        );

        // 内容身份一致但缺令牌（登出态残留）→ 仍判异常
        std::fs::remove_file(&db).unwrap();
        let conn2 = rusqlite::Connection::open(&db).unwrap();
        conn2.execute(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
        drop(conn2);
        assert!(
            super::cb_slot_invalid(&dir, "slot-1", acct_uid),
            "缺登录令牌仍须判异常"
        );

        // 内容身份与账号不一致（真污染现场：槽里装的是别人）→ 直接判异常
        std::fs::write(
            dir.join("slot-1").join("vscdb").join("storage.json"),
            format!(r#"{{"genie.userId":"{polluted}"}}"#),
        )
        .unwrap();
        assert!(
            super::cb_slot_invalid(&dir, "slot-1", acct_uid),
            "内容身份不一致须判异常"
        );

        // 历史漏报形态（10-30 写守卫上线前的槽位）：meta 恰好与账号一致、令牌在，
        // 但内容身份是别的账号 → 仍须判异常（切回去必登错人）
        let conn3 = rusqlite::Connection::open(&db).unwrap();
        conn3.execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            [
                r#"secret://{"extensionId":"tencent-cloud.coding-copilot","key":"planning-genie.new.accessTokencn"}"#,
                "token",
            ],
        )
        .unwrap();
        drop(conn3);
        std::fs::write(
            dir.join("slot-1").join("meta.json"),
            format!(r#"{{"uid":"{acct_uid}"}}"#),
        )
        .unwrap();
        assert!(
            super::cb_slot_invalid(&dir, "slot-1", acct_uid),
            "内容为他人账号时 meta 一致也不得放行"
        );

        // 内容身份读不到（genie 空）→ 维持原口径：meta 一致 + 令牌在 → 有效
        std::fs::write(
            dir.join("slot-1").join("vscdb").join("storage.json"),
            r#"{"other":"x"}"#,
        )
        .unwrap();
        assert!(
            !super::cb_slot_invalid(&dir, "slot-1", acct_uid),
            "内容身份读不到时维持原口径"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn entry(id: &str, uid: &str, nickname: &str) -> WorkBuddyAccount {
        WorkBuddyAccount {
            id: id.into(),
            uid: uid.into(),
            nickname: nickname.into(),
            ..Default::default()
        }
    }

    fn auth_merge(id: &str, uid: &str, exp: Option<i64>) -> AuthMerge {
        AuthMerge {
            id: id.into(),
            uid: uid.into(),
            nickname: "new-nick".into(),
            edition_type: "pro".into(),
            access_token_expires_at: exp,
            refresh_token_expires_at: None,
        }
    }

    fn jwt_with_iss(iss: &str) -> String {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"sub":"u-1","iss":"{iss}"}}"#).as_bytes());
        format!("aaa.{payload}.bbb")
    }

    /// §4.7 国际凭证判定：domain 真源命中 / JWT iss 兜底命中 / CN 形态放行
    #[test]
    fn intl_credential_detection() {
        // domain 真源（is_global_region 唯一判定口径）
        assert!(is_intl_credential(Some("www.workbuddy.ai"), None));
        assert!(is_intl_credential(Some("ap-sg.workbuddy.ai"), None));
        // JWT iss 兜底（auth 文件无 domain 场景）
        assert!(is_intl_credential(None, Some(&jwt_with_iss("https://sso.workbuddy.ai/realms/wb"))));
        // CN 形态放行（fail-open：不误伤国内导入）
        assert!(!is_intl_credential(Some("copilot.tencent.com"), None));
        assert!(!is_intl_credential(None, Some(&jwt_with_iss("https://copilot.tencent.com"))));
        assert!(!is_intl_credential(None, Some("not-a-jwt")));
        assert!(!is_intl_credential(None, None));
    }

    /// 重复导入同 token：池大小不变、id 不变、字段以新值覆盖
    #[test]
    fn merge_same_token_keeps_pool_size_and_id() {
        let mut pool = WbPool { accounts: vec![entry("wb-aaaaaaaaaaaa", "u1", "old")] };
        let target_id = merge_auth_entry(&mut pool, auth_merge("wb-aaaaaaaaaaaa", "u1", Some(123)));
        assert_eq!(pool.accounts.len(), 1);
        assert_eq!(target_id, "wb-aaaaaaaaaaaa");
        assert_eq!(pool.accounts[0].id, "wb-aaaaaaaaaaaa");
        assert_eq!(pool.accounts[0].nickname, "new-nick");
        assert_eq!(pool.accounts[0].edition_type, "pro");
        assert_eq!(pool.accounts[0].access_token_expires_at, Some(123));
        assert!(!pool.accounts[0].needs_relogin);
    }

    /// 同 uid 不同 token（客户端换发 token）：池大小不变、凭证（过期时间）更新、id 保持旧值
    #[test]
    fn merge_same_uid_new_token_updates_and_keeps_old_id() {
        let mut pool = WbPool { accounts: vec![entry("wb-oldoldoldold", "u1", "old")] };
        let target_id = merge_auth_entry(&mut pool, auth_merge("wb-newnewnewnew", "u1", Some(456)));
        assert_eq!(pool.accounts.len(), 1);
        assert_eq!(pool.accounts[0].id, "wb-oldoldoldold"); // 保留旧 id：快照/分组引用不悬空
        assert_eq!(target_id, "wb-oldoldoldold"); // 凭证副本须写回旧 id 名下
        assert_eq!(pool.accounts[0].uid, "u1");
        assert_eq!(pool.accounts[0].access_token_expires_at, Some(456));
    }

    /// 新 uid（新账号）：新增条目，沿用传入 id
    #[test]
    fn merge_new_uid_appends_entry() {
        let mut pool = WbPool { accounts: vec![entry("wb-aaaaaaaaaaaa", "u1", "a")] };
        let target_id = merge_auth_entry(&mut pool, auth_merge("wb-bbbbbbbbbbbb", "u2", None));
        assert_eq!(pool.accounts.len(), 2);
        assert_eq!(target_id, "wb-bbbbbbbbbbbb");
        assert_eq!(pool.accounts[1].id, "wb-bbbbbbbbbbbb");
        assert_eq!(pool.accounts[1].uid, "u2");
        assert_eq!(pool.accounts[1].nickname, "new-nick");
    }

    /// 同 id 但 uid 漂移（池内旧 uid 与 auth 文件不一致）：按 id 兜底匹配，不产生第二条，
    /// 且 uid 以 auth 文件新值修正
    #[test]
    fn merge_same_id_drifted_uid_does_not_duplicate() {
        let mut pool = WbPool { accounts: vec![entry("wb-cccccccccccc", "u-old", "old")] };
        let target_id = merge_auth_entry(&mut pool, auth_merge("wb-cccccccccccc", "u-new", Some(789)));
        assert_eq!(pool.accounts.len(), 1);
        assert_eq!(target_id, "wb-cccccccccccc");
        assert_eq!(pool.accounts[0].uid, "u-new");
    }

    /// auth 文件缺 uid（uid 为空）：按 id 匹配原位更新，且不以空 uid 回填覆盖旧 uid
    #[test]
    fn merge_empty_uid_falls_back_to_id_and_keeps_old_uid() {
        let mut pool = WbPool { accounts: vec![entry("wb-dddddddddddd", "u1", "old")] };
        let target_id = merge_auth_entry(&mut pool, auth_merge("wb-dddddddddddd", "", None));
        assert_eq!(pool.accounts.len(), 1);
        assert_eq!(target_id, "wb-dddddddddddd");
        assert_eq!(pool.accounts[0].uid, "u1");
    }

    // ── 惰性续期门（lazy_renew_skippable）边界测试 ──────────────────────────
    // 语义：true = 可跳过续期（access_token 剩余 >24h）；false = 需要续期。
    // 与 Trae 的 lazy_refresh_needed 方向相反，注意断言极性。

    /// 基准时刻（固定 now，不依赖真实时钟）
    const WB_T0: i64 = 1_700_000_000;
    /// 阈值 24h（秒），须与 WB_LAZY_RENEW_MIN_SECS 一致
    const WB_H24: i64 = 24 * 3600;

    /// expires_at 缺失（旧版 auth 文件/字段解析失败）：无法判断时效 → 保守放行续期
    #[test]
    fn lazy_renew_none_expires_at_conservatively_renews() {
        assert!(!lazy_renew_skippable(None, WB_T0));
    }

    /// 剩余 25h：跳过 /access_token/refresh，减少一次上游取号
    #[test]
    fn lazy_renew_over_24h_skips() {
        assert!(lazy_renew_skippable(Some(WB_T0 + WB_H24 + 3600), WB_T0));
    }

    /// 剩余恰好 24h：严格大于（> 24h）→ 不算充足 → 续期
    #[test]
    fn lazy_renew_exactly_24h_boundary_renews() {
        assert!(!lazy_renew_skippable(Some(WB_T0 + WB_H24), WB_T0));
    }

    /// 剩余不足 24h：续期
    #[test]
    fn lazy_renew_under_24h_renews() {
        assert!(!lazy_renew_skippable(Some(WB_T0 + WB_H24 - 1), WB_T0));
    }

    /// 已过期（负剩余）：必须续期
    #[test]
    fn lazy_renew_expired_renews() {
        assert!(!lazy_renew_skippable(Some(WB_T0 - 3600), WB_T0));
    }

    // ── auth 文件键名诊断 + 提取键对齐（issue #51）─────────────────────────

    /// 诊断键名：顶层 + auth/account 子对象键名（带前缀），绝不包含值
    #[test]
    fn auth_key_names_lists_top_and_child_keys() {
        let raw = serde_json::json!({
            "domain": "wb.example.com",
            "auth": { "accessToken": "secret-token", "refreshToken": "r" },
            "account": { "uid": "u1", "nickname": "n" }
        });
        let s = auth_key_names(&raw);
        assert!(s.contains("domain"));
        assert!(s.contains("auth.accessToken"));
        assert!(s.contains("auth.refreshToken"));
        assert!(s.contains("account.uid"));
        assert!(!s.contains("secret-token"), "诊断信息绝不能包含值");
    }

    /// 诊断键名：非对象 / 空对象兜底
    #[test]
    fn auth_key_names_non_object_and_empty() {
        assert_eq!(auth_key_names(&serde_json::json!("str")), "（非 JSON 对象）");
        assert_eq!(auth_key_names(&serde_json::json!([1])), "（非 JSON 对象）");
        assert_eq!(auth_key_names(&serde_json::json!({})), "（对象无键）");
    }

    /// 诊断键名附值类型（issue #58）：null 一眼可辨 → 未登录而非结构变更；仍绝不包含值
    #[test]
    fn auth_key_names_includes_value_type() {
        let raw = serde_json::json!({
            "auth": { "accessToken": null },
            "account": { "uid": "u1" }
        });
        let s = auth_key_names(&raw);
        assert!(s.contains("auth.accessToken（null）"));
        assert!(s.contains("account.uid（string）"));
        assert!(!s.contains("u1"), "诊断信息绝不能包含值");
    }

    // ── access token 提取分类报错（issue #58）──────────────────────────────

    /// 键存在但值为 null：报「未登录」而非「结构可能已变更」（原实现误报，issue #58 根因）
    #[test]
    fn extract_access_token_null_value_reports_login_hint() {
        let raw = serde_json::json!({
            "auth": { "accessToken": null, "refreshToken": null },
            "account": { "uid": "u1" }
        });
        let err = extract_access_token(&raw).unwrap_err();
        assert!(err.contains("null"), "错误应标注值类型: {err}");
        assert!(err.contains("登录"), "null 应提示登录而非结构变更: {err}");
        assert!(!err.contains("结构可能已变更"), "null 不应误报结构变更: {err}");
    }

    /// 键存在但值为空字符串：报「为空（可能未登录）」
    #[test]
    fn extract_access_token_empty_string_reports_empty() {
        let raw = serde_json::json!({ "auth": { "accessToken": "" } });
        let err = extract_access_token(&raw).unwrap_err();
        assert!(err.contains("为空字符串"), "{err}");
        assert!(!err.contains("结构可能已变更"), "{err}");
    }

    /// 信封下钻命中非空字符串：正常提取
    #[test]
    fn extract_access_token_envelope_hit() {
        let raw = serde_json::json!({ "auth": { "accessToken": "tok-1" } });
        assert_eq!(extract_access_token(&raw).unwrap(), "tok-1");
    }

    /// 候选键全未命中：保留「结构可能已变更」+ 键名诊断（含类型）
    #[test]
    fn extract_access_token_missing_reports_structure_change() {
        let raw = serde_json::json!({ "foo": 1 });
        let err = extract_access_token(&raw).unwrap_err();
        assert!(err.contains("结构可能已变更"), "{err}");
        assert!(err.contains("foo（number）"), "{err}");
    }

    // ── $wbEncrypted 字段级加密（issue #198）────────────────────────────────

    /// 与客户端 seal 同构的测试封装（AES-256-GCM + field framing AAD）
    fn seal_wrapper_for_test(key: &[u8], plaintext: &str) -> serde_json::Value {
        use sha2::{Digest, Sha256};
        let kid = Sha256::digest(key)[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        crate::workbuddy_atrest::seal_wrapper_export_for_test(key, &kid, plaintext)
    }

    /// 端到端（issue #198）：升级后新格式 auth 文件——uid 明文、token 加密包裹——
    /// 解密原位还原后 extract_access_token 正常提取
    #[test]
    fn encrypted_auth_file_decrypt_then_extract_access_token() {
        use crate::workbuddy_atrest::decrypt_with_keys_for_test;
        use std::collections::HashMap;
        let key = [0x5au8; 32];
        let kid = {
            use sha2::{Digest, Sha256};
            let h = Sha256::digest(&key);
            h[..8].iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        let mut raw = serde_json::json!({
            "uid": "cf1473ce-a60e-4f7c-a9aa-b4e19480d90e",
            "auth": {
                "accessToken": crate::workbuddy_atrest::seal_wrapper_export_for_test(&key, &kid, "eyJx.198.sig"),
                "refreshToken": crate::workbuddy_atrest::seal_wrapper_export_for_test(&key, &kid, "rt-198"),
            },
        });
        let keys = HashMap::from([(kid, key.to_vec())]);
        let stats = decrypt_with_keys_for_test(&mut raw, &keys);
        assert_eq!(stats.decrypted, 2, "{stats:?}");
        assert!(stats.all_clear());
        assert_eq!(extract_access_token(&raw).unwrap(), "eyJx.198.sig");
        assert_eq!(
            as_str(fs_utils::dig(&raw, &["refreshToken"])),
            Some("rt-198".into())
        );
    }

    /// 解密不可用时（信封未还原），extract_access_token 报「字段级加密」而非「结构变更」
    #[test]
    fn encrypted_wrapper_without_decrypt_reports_atrest_error() {
        use crate::workbuddy_atrest::is_encrypted_wrapper;
        let key = [0x5au8; 32];
        let wrapper = seal_wrapper_for_test(&key, "secret");
        assert!(is_encrypted_wrapper(&wrapper));
        let raw = serde_json::json!({ "auth": { "accessToken": wrapper } });
        let err = extract_access_token_with_hint(&raw, Some("探针失败: 客户端未安装")).unwrap_err();
        assert!(err.contains("$wbEncrypted"), "{err}");
        assert!(err.contains("字段级加密"), "{err}");
        assert!(err.contains("探针失败: 客户端未安装"), "{err}");
        assert!(!err.contains("结构可能已变更"), "{err}");
    }

    /// P2 键对齐：通用 `token` 键与 accessTokenExpiresAtMs 经 dig 可命中（原键列表会漏），
    /// 毫秒级到期经 as_ts_seconds 归一为秒
    #[test]
    fn dig_hits_generic_token_and_new_expiry_keys() {
        let raw = serde_json::json!({
            "auth": { "token": "t", "accessTokenExpiresAtMs": 1_700_000_000_000i64 }
        });
        assert_eq!(
            as_str(fs_utils::dig(&raw, &["accessToken", "access_token", "token"])),
            Some("t".into())
        );
        assert_eq!(
            as_ts_seconds(fs_utils::dig(
                &raw,
                &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"]
            )),
            Some(1_700_000_000)
        );
    }
    fn wb_sync_test_state(tag: &str) -> crate::state::AppState {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aiwork_wb_sync_{tag}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        crate::state::AppState {
            data_dir: dir,
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            doubao_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    #[test]
    fn wb_adopt_precheck_and_monotonic_rules() {
        // 橡皮2 事故现场：store 停在 12-27（expires_at_ms=1800729447000），
        // 快照是 23:50:35 客户端刚刷新的新一代（expiresAt=1800978633829）。
        let store_old = serde_json::json!({
            "access_token": "at-old-12-27",
            "refresh_token": "rt-old-12-27",
            "expires_at_ms": 1800729447000i64,
            "updated_at": "2026-12-29T23:49:38+08:00"
        });
        let src = serde_json::json!({
            "account": {"uid": "u-xp2"},
            "auth": {
                "accessToken": "at-new-2350",
                "refreshToken": "rt-new-2350",
                "expiresAt": 1800978633829i64,
                "refreshExpiresAt": 1801151432829i64,
                "lastRefreshTime": 1798559435139i64
            }
        });
        let (exp_ms, lref) = plain_auth_exp_and_last_ref(&src);
        assert!(precheck_auth_newer(&store_old, exp_ms, lref), "快照明显更新，应通过预检触发解密");

        // 指纹一致（值相等）→ 不应重复写、不应借机洗掉红标
        assert!(!should_adopt_tokens(&store_old, "at-old-12-27", "rt-old-12-27", exp_ms, lref));

        let f = auth_token_fields(&src, None).unwrap();
        assert_eq!(f.uid, "u-xp2");
        assert_eq!(f.refresh, "rt-new-2350");
        assert_eq!(f.exp_sec, Some(1800978633));
        assert_eq!(f.rexp_sec, Some(1801151432));
        assert_eq!(f.last_ref_ms, Some(1798559435139));
        assert!(should_adopt_tokens(&store_old, &f.access, &f.refresh, exp_ms, f.last_ref_ms));

        // 采纳后 store 记录：更老快照回写一律拦截（防切号恢复旧快照把刚刷新的 store 顶回旧值）
        let store_after = serde_json::json!({
            "access_token": "at-new-2350",
            "refresh_token": "rt-new-2350",
            "expires_at_ms": 1800978633000i64,
            "last_refresh_ms": 1798559435139i64
        });
        let (old_e, old_l) = (Some(1800729447000i64), Some(1798559378000i64));
        assert!(!precheck_auth_newer(&store_after, old_e, old_l), "旧快照预检即跳过，无需解密");
        assert!(!should_adopt_tokens(&store_after, "at-old-12-27", "rt-old-12-27", old_e, old_l));

        // 网关/任务链随后续期到更新一代：lastRefreshTime 更老、expires 更小的源不得回退
        let store_newer_refresh = serde_json::json!({
            "access_token": "at-gateway-refresh",
            "refresh_token": "rt-gateway-refresh",
            "expires_at_ms": 1800982000000i64,
            "last_refresh_ms": 1798560000000i64
        });
        assert!(!should_adopt_tokens(
            &store_newer_refresh,
            "at-new-2350",
            "rt-new-2350",
            exp_ms,
            f.last_ref_ms
        ));

        // expiresAt 缺失时回退 AT JWT exp；refreshToken 为未解出的加密包裹时拒绝（防 AT/RT 跨代拼装）
        let jwt = {
            use base64::Engine;
            let p = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(br#"{"exp":1800999999}"#);
            format!("h.{p}.s")
        };
        let no_exp = serde_json::json!({
            "uid": "u-xp2",
            "accessToken": jwt,
            "refreshToken": "rt-plain"
        });
        let f2 = auth_token_fields(&no_exp, None).unwrap();
        assert_eq!(f2.exp_sec, Some(1800999999));

        let bad_rt = serde_json::json!({
            "uid": "u-xp2",
            "accessToken": "at-plain",
            "refreshToken": {"$wbEncrypted": 1, "envelope": "opaque"}
        });
        assert!(auth_token_fields(&bad_rt, Some("key not found")).is_err());

        assert_eq!(ts_ms_loose(Some(&serde_json::json!(1798559435))), Some(1798559435000));
        assert_eq!(ts_ms_loose(Some(&serde_json::json!(1798559435139i64))), Some(1798559435139));
        assert_eq!(
            ts_ms_loose(Some(&serde_json::json!("2026-12-29T23:50:35+08:00"))),
            Some(1798559435000)
        );
    }

    #[test]
    fn wb_reconcile_snapshot_heals_stale_store_without_washing_newer_store() {
        let st = wb_sync_test_state("reconcile_xp2");
        let pool = WbPool {
            accounts: vec![WorkBuddyAccount {
                id: "wb-xp2test0001".into(),
                uid: "u-xiangpi-2".into(),
                nickname: "橡皮 2".into(),
                access_token_expires_at: Some(1800729447),
                needs_relogin: true,
                relogin_reason: "积分取数：refresh token 已被服务端拒绝（401），需重新登录".into(),
                ..Default::default()
            }],
        };
        super::save_pool(&st, &pool).unwrap();
        super::upsert_token_store(
            &st,
            "wb-xp2test0001",
            &serde_json::json!({
                "access_token": "at-12-27-old",
                "refresh_token": "rt-12-27-revoked",
                "expires_at_ms": 1800729447000i64,
                "uid": "u-xiangpi-2"
            }),
        )
        .unwrap();

        let slot_auth_dir = st
            .data_dir
            .join("data")
            .join("profiles_workbuddy")
            .join("wb-xp2test0001")
            .join("auth");
        std::fs::create_dir_all(&slot_auth_dir).unwrap();
        let slot_auth = slot_auth_dir.join("workbuddy-desktop.info");
        let snap_json = serde_json::json!({
            "account": {"uid": "u-xiangpi-2"},
            "auth": {
                "accessToken": "at-2350-new",
                "refreshToken": "rt-2350-valid",
                "expiresAt": 1800978633829i64,
                "refreshExpiresAt": 1801151432829i64,
                "lastRefreshTime": 1798559435139i64
            }
        });
        fs_utils::write_text_atomic(&slot_auth, &snap_json.to_string()).unwrap();

        // 首次启动自愈：快照比 store 新 2.8 天 → 补齐 token store + 清误标红标
        assert_eq!(super::reconcile_wb_token_store_from_snapshots(&st, None), 1);
        let store = crate::tasks::wb_common::load_token_store(&st);
        let rec = &store["tokens"]["wb-xp2test0001"];
        assert_eq!(rec["access_token"], "at-2350-new");
        assert_eq!(rec["refresh_token"], "rt-2350-valid");
        assert_eq!(rec["expires_at_ms"], 1800978633000i64);
        let p_after = super::load_pool(&st);
        assert!(!p_after.accounts[0].needs_relogin, "采纳新凭证后应清除 needs_relogin");
        assert!(p_after.accounts[0].relogin_reason.is_empty());

        // 幂等：再跑一次不再重复写
        assert_eq!(super::reconcile_wb_token_store_from_snapshots(&st, None), 0);

        // 模拟 store 已被网关/任务链刷新到更新一代（expires 更大、last_refresh_ms 更晚），
        // 同时被误置红标：旧快照不得回退覆盖新 token，也不得洗掉红标。
        super::upsert_token_store(
            &st,
            "wb-xp2test0001",
            &serde_json::json!({
                "access_token": "at-gateway-even-newer",
                "refresh_token": "rt-gateway-even-newer",
                "expires_at_ms": 1800980000000i64,
                "last_refresh_ms": 1798561000000i64
            }),
        )
        .unwrap();
        let mut p2 = super::load_pool(&st);
        p2.accounts[0].needs_relogin = true;
        p2.accounts[0].relogin_reason = "后续真实 401".into();
        super::save_pool(&st, &p2).unwrap();

        assert_eq!(super::reconcile_wb_token_store_from_snapshots(&st, None), 0);
        let store2 = crate::tasks::wb_common::load_token_store(&st);
        assert_eq!(store2["tokens"]["wb-xp2test0001"]["access_token"], "at-gateway-even-newer");
        assert_eq!(store2["tokens"]["wb-xp2test0001"]["refresh_token"], "rt-gateway-even-newer");
        assert!(super::load_pool(&st).accounts[0].needs_relogin, "旧快照不得洗掉更新凭证对应的红标");
    }
}


/// 人工清除「需重登」标记（2026-10-30）：标记由「签到/续期时 refresh 被拒」写入，
/// 之后该账号的切换按钮会被硬禁用。现实中存在两种误判场景——标记已过期（用户已在
/// 客户端手动登录）、或凭证其实仍可用想强行试一次——故提供显式解除入口。
///
/// 只清标记与原因，**不动任何凭证**：若凭证确实已失效，下一轮签到/续期会重新标记。
#[tauri::command(async)]
pub fn workbuddy_clear_relogin(state: State<AppState>, id: String) -> Result<(), String> {
    let mut pool = super::common::load_pool(&state);
    let Some(a) = pool.accounts.iter_mut().find(|a| a.id == id) else {
        return Err(format!("账号 {id} 不在池内"));
    };
    if !a.needs_relogin {
        return Ok(());
    }
    a.needs_relogin = false;
    a.relogin_reason.clear();
    super::common::save_pool(&state, &pool)?;
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!("wb: 已人工清除「需重登」标记 {id}（凭证未改动）"),
    );
    Ok(())
}
