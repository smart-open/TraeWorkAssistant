//! WorkBuddy 账号域（原 workbuddy.rs 机械拆分）：账号池 CRUD（F-04）、
//! M3 凭证续期（F-09）、账号库导入导出（F-46 扩展）。
//! 函数逻辑零改动，仅将跨子模块引用项提升为 `pub(super)`。
//! Web 化改造：删除 workbuddy_env_check（桌面环境检测）/ workbuddy_open_auth_dir
//! （打开本机目录）与 wb_upstream_accounts（已下沉 api_server::runtime）。

use serde::Serialize;

use crate::fs_utils;
use crate::state::AppState;

use super::common::{
    account_id_of, as_str, as_ts_seconds, auth_file_path_of, extract_access_token,
    load_cli_rotate_state, load_pool, save_cli_rotate_state, save_pool, upsert_token_store,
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
    /// F2-2 WorkBuddy 端当前账号（桥 profiles_workbuddy/current_account.txt 标记）
    pub is_current_workbuddy: bool,
    /// F2-2 CodeBuddy 端当前账号（桥 profiles_codebuddy/current_account.txt 标记）
    pub is_current_codebuddy: bool,
    /// 共享标签 tag id 列表（account_tags 表联表填充，不改账号持久化结构，D3）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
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

// ── 账号池（F-04）──────────────────────────────────────────────────────────

pub fn workbuddy_accounts_list(state: &AppState) -> Result<Vec<WorkBuddyAccountView>, String> {
    accounts_list_inner(state)
}

fn accounts_list_inner(state: &AppState) -> Result<Vec<WorkBuddyAccountView>, String> {
    let pool = load_pool(state);
    // 在线判定：auth 文件 uid 与账号一致（客户端当前生效登录）
    let auth_uid = {
        let raw = fs_utils::read_json::<serde_json::Value>(&auth_file_path_of(state));
        if raw.is_object() { as_str(fs_utils::dig(&raw, &["uid"])) } else { None }
    };
    let snap_path = state.data_dir.join("data").join("profiles_workbuddy");
    // F2-2：CodeBuddy 快照目录 + 双端"当前账号"标记（桥按端写入 <profiles>/current_account.txt）
    let snap_cb_path = state.data_dir.join("data").join("profiles_codebuddy");
    let cur_wb = read_current_account_marker(&snap_path);
    let cur_cb = read_current_account_marker(&snap_cb_path);
    // F2-5（实测 2026-09-15）：CodeBuddy 端「当前账号」以 live 登录信号为准——
    // genie.userId（客户端随登录/切换改写，池内按 uid 反查账号 id）。桥标记只反映
    // 上次切换目标：客户端内手动重登、切换后客户端未接受恢复（守卫跳过回写）时均失真，
    // 徽标会指向未登录的账号。genie 不可读（客户端未装/storage.json 缺失）回退桥标记。
    // WorkBuddy 端不受影响：is_current 用 auth 文件 uid（本就是 WorkBuddy 登录真源）。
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
            let has_snapshot = snap_path.join(&a.id).is_dir();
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
                is_current: auth_uid.is_some() && auth_uid == Some(a.uid.clone()),
                has_credential: has_cred,
                has_snapshot: has_snapshot,
                has_snapshot_codebuddy: snap_cb_path.join(&a.id).is_dir(),
                is_current_workbuddy: cur_wb.as_deref() == Some(a.id.as_str()),
                is_current_codebuddy: cb_live_id.as_deref() == Some(a.id.as_str()),
                tags: tag_map.get(&a.id).cloned().unwrap_or_default(),
            }
        })
        .collect();
    Ok(views)
}

pub fn workbuddy_account_save(
    state: &AppState,
    user_id: String,
    name: Option<String>,
    note: Option<String>,
    // P4 防风控：账号级独立出口代理。None = 不变；Some("") = 清空回直连；
    // Some(url) = 设置（仅接受 http(s)://，非法 URL 会让 http_agent_with_proxy 静默回退直连，故入口先拦）
    proxy_url: Option<String>,
) -> Result<(), String> {
    // 池读-改-写互斥（wb_pool_lock）：防与其他写点并发时旧副本整文档覆盖丢改动
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(state);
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
            // 同源解析校验（审查修复）：与消费端 tasks/mod.rs http_agent_with_proxy
            // 用同一 ureq::Proxy::new 解析器口径——前缀合法但畸形的 URL（缺端口/
            // 主机非法等）此前照常落库，消费端解析失败静默回退直连，防风控形同
            // 虚设；入口先以同一解析器拦下并把解析错误回显给前端
            if let Err(e) = ureq::Proxy::new(&p) {
                return Err(format!("代理地址无效（解析失败: {e}），请检查格式（如 http://127.0.0.1:7890）"));
            }
            acct.proxy_url = Some(p);
        }
    }
    save_pool(state, &pool)
}

pub fn workbuddy_account_remove(state: &AppState, user_id: String, delete_snapshot: Option<bool>) -> Result<(), String> {
    // 审查 P1：id 将作为 profiles_workbuddy/<id> 目录名参与 remove_dir_all，
    // 先过字符集白名单，杜绝 `..`/绝对路径注入导致的目录逃逸删除
    fs_utils::ensure_uid_safe(&user_id)?;
    // 池读-改-写互斥（wb_pool_lock）：仅罩住池段，后续快照/CLI 状态清理不涉池
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(state);
    let before = pool.accounts.len();
    pool.accounts.retain(|a| a.id != user_id);
    if pool.accounts.len() == before {
        return Err(format!("账号不存在: {user_id}"));
    }
    save_pool(state, &pool)?;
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
            // 审查修复：删除失败此前完全静默（用户点了「连同快照删除」却仍占磁盘
            // 且无从得知），统一补 app_log
            if let Err(e) = std::fs::remove_dir_all(&slot) {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("WorkBuddy 账号 {user_id} 快照槽清理失败（路径 {}）: {e}", slot.display()),
                );
            }
        }
        let slot_cb = state.data_dir.join("data").join("profiles_codebuddy").join(&user_id);
        if slot_cb.is_dir() {
            if let Err(e) = std::fs::remove_dir_all(&slot_cb) {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("WorkBuddy 账号 {user_id} CodeBuddy 快照槽清理失败（路径 {}）: {e}", slot_cb.display()),
                );
            }
        }
    }
    // 被删账号是 CodeBuddy CLI 当前号 → 清理轮换状态残留（active_account_id），
    // 避免轮换日志参考失真（下次轮换 current 判定按 settings.json 自愈）
    let mut st = load_cli_rotate_state(state);
    if st.active_account_id.as_deref() == Some(user_id.as_str()) {
        st.active_account_id = None;
        if let Err(e) = save_cli_rotate_state(state, &st) {
            fs_utils::app_log(
                &state.data_dir,
                &format!("WorkBuddy 账号 {user_id} 轮换状态清理失败: {e}"),
            );
        }
    }
    Ok(())
}

/// 扫描本机 auth 文件（F-04 导入预览；不写盘）
pub fn workbuddy_scan_auth_file(state: &AppState) -> Result<Option<WorkBuddyScanResult>, String> {
    let path = auth_file_path_of(state);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs_utils::read_json::<serde_json::Value>(&path);
    if !raw.is_object() {
        return Err("auth 文件格式无法识别（JSON 解析失败）".into());
    }
    // token 键对齐 tasks 侧 creds_of 超集（wb_common.rs）：含通用 `token`；
    // 失败分类报错（issue #58）：null/空串 → 未登录提示，键不存在 → 结构变更 + 键名诊断
    let access = extract_access_token(&raw)?;
    let id = account_id_of(&access);
    let uid = as_str(fs_utils::dig(&raw, &["uid"])).unwrap_or_default();
    let pool = load_pool(state);
    let exists = pool.accounts.iter().any(|a| a.id == id);
    let already_in_pool = !uid.is_empty() && pool.accounts.iter().any(|a| a.uid == uid);
    Ok(Some(WorkBuddyScanResult {
        id,
        uid,
        nickname: as_str(fs_utils::dig(&raw, &["nickname", "displayName", "name"])).unwrap_or_default(),
        edition_type: as_str(fs_utils::dig(&raw, &["editionType", "edition"])).unwrap_or_default(),
        has_access_token: true,
        has_refresh_token: as_str(fs_utils::dig(&raw, &["refreshToken", "refresh_token"])).is_some(),
        // expires 键对齐 creds_of 超集：as_ts_seconds 自动识别毫秒级（>1e12 折算秒）；
        // expires_in_ms 按绝对毫秒处理（语义假设见 tasks/wb_common.rs creds_of 注释，
        // 相对时长误判会提前触发 refresh 自愈，保守无害）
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
    let appdata = std::env::var("APPDATA").ok()?;
    let p = std::path::PathBuf::from(appdata)
        .join("CodeBuddy CN")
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
pub fn workbuddy_account_import_auth(state: &AppState, name: Option<String>) -> Result<WorkBuddyAccountView, String> {
    let path = auth_file_path_of(state);
    if !path.exists() {
        return Err("未找到 auth 文件，请先在 WorkBuddy 客户端登录".into());
    }
    let raw = fs_utils::read_json::<serde_json::Value>(&path);
    // token 键对齐 creds_of 超集 + 失败分类报错（issue #58，与 scan 同口径）
    let access = extract_access_token(&raw)?;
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
        let mut pool = load_pool(state);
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
        save_pool(state, &pool)?;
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
        "uid": uid,
        "domain": as_str(fs_utils::dig(&raw, &["domain"])),
    });
    upsert_token_store(state, &target_id, &creds)?;

    // 返回合并视图（简化：直接重查）
    let views = accounts_list_inner(state)?;
    views
        .into_iter()
        .find(|v| v.id == target_id)
        .ok_or_else(|| "导入后回读失败".into())
}

// ── M3 凭证续期（F-09，Rust 侧手动触发）───────────────────────────────────

/// 刷新单账号凭证：读 token store（双源副本）→ POST plugin refresh → 回写。
/// 客户端运行中跳过 auth 文件写入（只更新工具侧副本，F-10 保证谁新用谁）。
/// force=false（默认）时惰性：accessToken 剩余有效期充足则跳过续期（减少无谓
/// refresh 调用——refresh 端点可能轮换 refreshToken，减少轮换面）；
/// force=true 强制续期（手动按钮使用）。
pub fn workbuddy_refresh_token(
    state: &AppState,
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
        let pool = load_pool(state);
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
    let store: serde_json::Value = crate::tasks::wb_common::load_token_store(state);
    let rec = store.get("tokens").and_then(|t| t.get(&acct.id)).cloned().unwrap_or_default();
    let store_cand = (
        as_str(fs_utils::dig(&rec, &["refresh_token"])),
        as_ts_seconds(fs_utils::dig(&rec, &["refresh_expires_at_ms", "refreshExpiresAt", "refresh_expires_at"]))
            .or_else(|| as_ts_seconds(fs_utils::dig(&rec, &["expires_at_ms"]))),
    );
    let auth_raw = fs_utils::read_json::<serde_json::Value>(&auth_file_path_of(state));
    let auth_cand = {
        let fuid = as_str(fs_utils::dig(&auth_raw, &["uid"]));
        if fuid.as_deref() == Some(acct.uid.as_str()) && !acct.uid.is_empty() {
            (
                as_str(fs_utils::dig(&auth_raw, &["refreshToken", "refresh_token"])),
                // 到期回退键与 scan/import 同口径 5 键超集（issue #51 批次对齐）：
                // auth 文件仅含 accessTokenExpiresAtMs 时，此前的 2 键回退拿不到
                // 到期 → 恒判最旧、永远优先 store 副本；对齐后双源比较语义完整
                as_ts_seconds(fs_utils::dig(&auth_raw, &["refreshExpiresAt", "refresh_expires_at"]))
                    .or_else(|| {
                        as_ts_seconds(fs_utils::dig(
                            &auth_raw,
                            &["expiresAtMs", "expires_at_ms", "expiresAt", "expires_in_ms", "accessTokenExpiresAtMs"],
                        ))
                    }),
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
        // afe1966 口径拉齐（issue #198，docker 无解密能力故文案适配）：auth 源
        // refreshToken 仍为 $wbEncrypted 包裹且 store 副本亦无值时，报「需重新登录」
        // 会误导——重登录后 auth 文件仍是加密形态。与 scan/import 的包裹感知报错同口径
        let rt_wrapper = fs_utils::dig(&auth_raw, &["refreshToken", "refresh_token"])
            .map(super::common::is_encrypted_wrapper)
            .unwrap_or(false);
        if rt_wrapper {
            "该账号无 refreshToken（不可刷新）：auth 文件 refreshToken 为客户端字段级加密形态（$wbEncrypted），\
             本版本不支持自动解密且工具侧副本亦无值；请在桌面版工具中续期，或提供明文 auth 文件 / 改用 OAuth 登录接入"
                .to_string()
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
    let resp = agent
        .post(crate::tasks::wb_common::region_refresh_url(&domain))
        .set("Authorization", "Bearer")
        .set("User-Agent", crate::tasks::wb_common::WB_DESKTOP_UA)
        .set("X-Refresh-Token", &refresh)
        .set("X-Auth-Refresh-Source", "workbuddy")
        .set("Content-Type", "application/json")
        .send_string("{}");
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
    // 审查修复（第五轮）：对齐 buddy-ai 续期路径——宽容解析 + 非法值过滤
    //（0/负值/数字串形态此前会穿透算出过去时刻的 exp_ms 覆盖旧有效值）
    let expires_in: Option<i64> = super::common::expires_in_secs(fs_utils::dig(&body, &["expiresIn"]));
    let refresh_expires_in: Option<i64> = super::common::expires_in_secs(fs_utils::dig(&body, &["refreshExpiresIn"]));
    let now_ms = chrono::Utc::now().timestamp_millis();
    let exp_ms = expires_in.map(|s| now_ms + s * 1000);
    let rexp_ms = refresh_expires_in.map(|s| now_ms + s * 1000);

    // 回写工具侧副本 + 账号池过期时间
    let mut creds = serde_json::json!({
        "access_token": new_access,
        "refresh_token": new_refresh,
        "expires_at_ms": exp_ms,
        "refresh_expires_at_ms": rexp_ms,
    });
    // 审查修复（M19）：上游未回发新 refreshToken（缺失/空串）时保留本次刷新成功
    // 所用的旧 rt——upsert_token_store 是「非 null 才覆盖」的合并语义，空串非 null
    // 会穿透覆盖 store 旧 rt，导致下轮刷新拿已作废的空串必然失败（被迫重登）
    if new_refresh.as_deref().map(str::trim).unwrap_or("").is_empty() {
        creds["refresh_token"] = serde_json::json!(refresh);
    }
    upsert_token_store(state, &acct.id, &creds)?;
    // 短临界区写回：重读最新池 → 按 id 更新仍存在的账号；窗口内账号已被删除
    // 则跳过池回写（token store 副本已更新，删除方本就不保留该账号）
    {
        let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut pool = load_pool(state);
        if let Some(a) = pool.accounts.iter_mut().find(|a| a.id == acct.id) {
            // 响应缺 expiresIn 时保留池内旧值（对齐 buddy-ai 续期路径 .or() 口径；
            // 清成 None 会触发「无法判定就续」的多余轮换，可自愈故为低危）
            a.access_token_expires_at = exp_ms.map(|m| m / 1000).or(a.access_token_expires_at);
            a.refresh_token_expires_at = rexp_ms.map(|m| m / 1000).or(a.refresh_token_expires_at);
            a.needs_relogin = false;
            a.relogin_reason.clear();
            save_pool(state, &pool)?;
        }
    }
    fs_utils::app_log(&state.data_dir, &format!("WorkBuddy 凭证续期成功: {}", acct.id));
    // issue #298 P3：续期成功 = 凭证可用性重新建立，清除近期 401 可疑标记
    crate::tasks::wb_common::clear_wb_401(&acct.id);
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

// ── 账号库导入导出扩展（F-46 扩展，批次3 T3.6）────────────────────────────

/// 导出账号池（F-46 扩展）：元数据必含；凭证副本默认附带（迁移场景必需，
/// Web 一步简版导出；导出文件等同密码，由调用方提示）。与 Trae accounts_export_raw 同语义。
/// `ids=None` 导出全部；`ids=Some(...)` 仅导出指定账号 id。
pub fn workbuddy_accounts_export(
    state: &AppState,
    include_credentials: Option<bool>,
    ids: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let pool = load_pool(state);
    let include_cred = include_credentials.unwrap_or(true);
    let selected: Option<std::collections::HashSet<String>> = ids.map(|list| list.into_iter().collect());
    let store: serde_json::Value = if include_cred {
        crate::tasks::wb_common::load_token_store(state)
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

pub fn workbuddy_accounts_import(state: &AppState, payload: serde_json::Value) -> Result<serde_json::Value, String> {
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
    let mut pool = load_pool(state);
    // 标签绑定恢复（P2 需求③）+ 幽灵分组防御（对齐 qoder 导入侧）：两个 defs
    // 读取同在 group_defs_lock 短锁内（2026-10-12 审查 P6 修复，对齐蓝本锁纪律，
    // 与并发标签/分组增删的 RMW 快照一致）。tag_defs 供循环结束后按最终账号 id
    // 落 account_tags 表（仅本机已存在的 tag id，未知 id 忽略不自动创建，收集
    // 逻辑下沉共享 crate::commands::tags::collect_import_tags）；valid_group_ids
    // 兜底新增条目指向不存在分组的 group_id（异机导入未随载荷携带定义/本地已删
    // 分组）回落「未分组」——聚合落空的幽灵引用不如显式未分组
    let (tag_defs, valid_group_ids) = {
        let _defs = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
        let db = crate::store::db(&state.data_dir);
        let tag_defs = crate::store::docs::tags_load(&db);
        let valid_group_ids: std::collections::HashSet<String> =
            crate::store::docs::group_defs_load(&db)
                .into_iter()
                .map(|g| g.id)
                .collect();
        (tag_defs, valid_group_ids)
    };
    let mut tag_bindings: Vec<(String, Vec<String>)> = Vec::new();
    let mut tags_ignored = 0usize;
    // 凭证写入先收集、落池成功后再执行（审查 P2）：原实现循环内直接落库，某条
    // `?` 失败时整次导入中断且无明细；调序后逐条聚合进 rejected，账号已入池，
    // 重新导入可补齐（对齐 qoder data_io 导入同款修法）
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
            // 凭证副本回写（导出时含凭证才有效）：写回保留的原 id 名下，与池条目对齐
            //（审查 P2：先收集，save_pool 成功后统一落库并逐条聚合失败）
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
        // 凭证副本回写（导出时含凭证才有效）（审查 P2：先收集，save_pool 成功后统一落库）
        if let Some(cred) = a.get("credential").filter(|c| c.is_object()) {
            cred_writes.push((id.clone(), cred.clone()));
        }
    }
    save_pool(state, &pool)?;
    // 凭证副本统一回写（审查 P2）：池已落盘，逐条聚合失败不中断——单条落库失败
    // 仅记 rejected，账号已入池，重新导入可补齐。循环内 upsert_token_store 与
    // 池锁无嵌套，持锁调用无死锁（同 qoder data_io 先例）
    for (id, rec) in &cred_writes {
        match upsert_token_store(state, id, rec) {
            Ok(()) => with_cred += 1,
            Err(e) => rejected.push(serde_json::json!({
                "id": id,
                "reason": format!("账号已入池，但凭证落库失败：{e}（重新导入可补齐）"),
            })),
        }
    }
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
    fs_utils::app_log(
        &state.data_dir,
        &format!("workbuddy: 账号库导入 新增 {added} / 更新 {updated} / 带凭证 {with_cred} / 拒绝 {} / 标签绑定恢复 {tags_restored}（未知标签忽略 {tags_ignored}）", rejected.len()),
    );
    crate::api_server::org_index::invalidate(&state.data_dir);
    // 网关池热重载（对齐 Trae accounts_import / qoder data_io 口径）：新增/更新
    // 账号凭证后不重载，运行中的网关看不到新凭证。先释放池锁（锁序纪律）
    drop(_guard);
    crate::api_server::runtime::reload_pools_after_change(state);
    // skipped 保留为旧版前端兼容字段：旧语义「同 id 跳过」已改为按 uid 原位合并（updated）
    Ok(serde_json::json!({
        "added": added,
        "updated": updated,
        "skipped": 0,
        "with_credentials": with_cred,
        // 标签恢复统计（审查 P6 补齐：与 Trae 导入返回口径对齐）
        "tags_restored": tags_restored,
        "tags_ignored": tags_ignored,
        "rejected": rejected,
    }))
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

#[cfg(test)]
mod tests {
    use super::{
        as_str, as_ts_seconds, extract_access_token, is_intl_credential, lazy_renew_skippable,
        merge_auth_entry, AuthMerge, WorkBuddyAccount, WbPool,
    };
    // auth_key_names 仅测试直用（非测试代码已改经 extract_access_token 间接引用）
    use super::super::common::auth_key_names;
    use crate::fs_utils;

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

    // ── $wbEncrypted 包裹感知报错（afe1966，issue #198 docker 适配）──────────

    /// 标准 sym-v1 包裹：报「字段级加密形态」而非「结构可能已变更」；docker 无解密
    /// 能力，文案不得引导用户期待自动解密
    #[test]
    fn extract_access_token_encrypted_wrapper_reports_wrapper_error() {
        let wrapper = serde_json::json!({ "$wbEncrypted": 1, "envelope": "AAAA" });
        let raw = serde_json::json!({ "auth": { "accessToken": wrapper } });
        let err = extract_access_token(&raw).unwrap_err();
        assert!(err.contains("$wbEncrypted"), "{err}");
        assert!(err.contains("字段级加密"), "{err}");
        assert!(!err.contains("结构可能已变更"), "包裹不得误报结构变更: {err}");
        assert!(!err.contains("自动解密未成功"), "docker 无解密能力，不应出现该文案: {err}");
    }

    /// 非对称包裹（scheme=asym-v1）同样识别；普通对象不误判
    #[test]
    fn is_encrypted_wrapper_shape_coverage() {
        let asym = serde_json::json!({ "$wbEncrypted": 1, "envelope": "AAAA", "scheme": "asym-v1" });
        assert!(crate::commands::workbuddy::common::is_encrypted_wrapper(&asym));
        // 缺 envelope / 多余键 / 非 object 值：均不识别
        assert!(!crate::commands::workbuddy::common::is_encrypted_wrapper(
            &serde_json::json!({ "$wbEncrypted": 1 })
        ));
        assert!(!crate::commands::workbuddy::common::is_encrypted_wrapper(&serde_json::json!(
            { "$wbEncrypted": 1, "envelope": "AAAA", "extra": 1 }
        )));
        assert!(!crate::commands::workbuddy::common::is_encrypted_wrapper(&serde_json::json!("$wbEncrypted")));
        assert!(!crate::commands::workbuddy::common::is_encrypted_wrapper(&serde_json::json!(null)));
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
}
