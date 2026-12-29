//! WorkBuddy 公共请求层（原 src-python/wb_common.py 的 Rust 移植）。
//! 依据 docs/workbuddy-product-design.md §5.1~§5.4：
//! - 凭证双源化（F-10）：工具侧 token_store 与桌面 auth 文件「谁新用谁」（expiresAtMs 晚者胜出）
//! - 统一请求头（§5.3）+ 宽容解析 dig（复用 fs_utils::dig 信封下钻语义，对齐 wb.dig）
//! - 红线：chat 请求绝不携带 X-Refresh-Token；仅 refresh 端点携带
//! - 网络：ureq 默认直连（不读系统/环境代理），对齐 python OPENER 绕代理约定
//!
//! P1 先行落地（wb_credits 依赖）；P2 wb_checkin / trae_checkin 直接复用本层。

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::fs_utils;
use crate::state::AppState;

// ── 路径 ────────────────────────────────────────────────────────────────────
// （SQLite 化 P3：pool/token store/checkin results 均改走 store，文件路径函数已删除）

/// 桌面 auth 文件读取路径：settings.wb_auth_file_path 人工指定优先（与
/// commands/workbuddy/common.rs auth_file_path_of 同语义），否则默认布局。
fn auth_file_path(state: &AppState) -> PathBuf {
    if let Some(p) = state.settings().wb_auth_file_path.as_deref() {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    PathBuf::from(local)
        .join("CodeBuddyExtension")
        .join("Data")
        .join("Public")
        .join("auth")
        .join("workbuddy-desktop.info")
}

// ── 凭证结构（对齐 python creds_of 返回 dict）───────────────────────────────

#[derive(Serialize, Clone, Default, Debug)]
pub struct Creds {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub refresh_expires_at_ms: Option<i64>,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub edition: String,
}

fn s_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

/// 宽容整数：数字或数字字符串（对齐 python int(v) 兜底）
fn i_of(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    v.as_i64().or_else(|| v.as_str()?.trim().parse::<i64>().ok())
}

/// 从 auth 文件 / token store 记录中提取凭证字段（兼容多种嵌套形态，F-04）。
pub fn creds_of(source: &Value) -> Creds {
    let auth = source.get("auth").filter(|v| v.is_object()).unwrap_or(source);
    let account = source
        .get("account")
        .filter(|v| v.is_object())
        .unwrap_or(source);
    Creds {
        access_token: s_of(fs_utils::dig(auth, &["accessToken", "access_token", "token"])),
        refresh_token: s_of(fs_utils::dig(auth, &["refreshToken", "refresh_token"])),
        expires_at_ms: i_of(fs_utils::dig(
            auth,
            &[
                "expiresAtMs",
                "expires_at_ms",
                "expiresAt",
                "expires_in_ms",
                "accessTokenExpiresAtMs",
            ],
        )),
        refresh_expires_at_ms: i_of(fs_utils::dig(
            auth,
            &["refreshExpiresAtMs", "refresh_expires_at_ms", "refreshExpiresAt"],
        )),
        uid: s_of(fs_utils::dig(account, &["uid", "userId", "user_id", "id"])),
        domain: s_of(fs_utils::dig(source, &["domain"])),
        nickname: s_of(fs_utils::dig(account, &["nickname", "name", "displayName"])),
        edition: s_of(fs_utils::dig(account, &["editionType", "edition_type", "edition"])),
    }
}

fn read_auth_file(state: &AppState) -> Creds {
    creds_of(&fs_utils::read_json::<Value>(&auth_file_path(state)))
}

/// 低频换源自愈路径专用：读取并解密指定 auth 文件（live 或快照）。
/// 返回 (Creds, lastRefreshTime 毫秒或 0)。5.13.x 的 refreshToken 为 `$wbEncrypted`
/// 包裹，不调用本函数而直接用 creds_of 会恒得空 RT（原换源重试形同虚设）。
fn read_auth_file_decrypted(path: &std::path::Path) -> Option<(Creds, i64)> {
    if !path.is_file() {
        return None;
    }
    let mut raw = fs_utils::read_json::<Value>(path);
    if !raw.is_object() {
        return None;
    }
    crate::workbuddy_atrest::decrypt_auth_file_fields(&mut raw);
    let mut c = creds_of(&raw);
    if c.uid.is_empty() {
        // creds_of 读 account.uid；部分 auth 形态 uid 只在根级
        c.uid = s_of(fs_utils::dig(&raw, &["uid", "userId"]));
    }
    if c.domain.is_empty() {
        c.domain = s_of(fs_utils::dig(&raw, &["domain"]));
    }
    let last_ref = i_of(fs_utils::dig(&raw, &["lastRefreshTime", "last_refresh_time"]))
        .map(|v| if v < 1_000_000_000_000 { v * 1000 } else { v })
        .unwrap_or(0);
    Some((c, last_ref))
}

// ── token store 凭证 vault 收敛（审查 P0-1）────────────────────────────────
//
// wb_tokens 表中敏感字段（access_token / refresh_token）一律占位（空串）存储，
// 明文经 vault::ns_set 走 Stronghold + DPAPI 加密（与 Trae 家族同一 vault）。
// 读取统一回填（仅内存）；写入统一占位。vault 写失败时禁止明文落库（对齐 Trae 红线）。

/// 敏感字段键名集合：snake_case 为主（save_token_store / oauth 写入形态），
/// 兼容 auth 文件导入的 camelCase 形态（accessToken / refreshToken）。
const TOKEN_SENSITIVE_KEYS: [&str; 4] = [
    "access_token",
    "accessToken",
    "refresh_token",
    "refreshToken",
];

/// DB 读取 + vault 回填（仅内存，不落明文）：敏感字段为占位空串时从 vault 回填。
/// vault 不可用 / 无记录 → 保持空串（上层按 no_credential 处理，fail-secure）。
pub fn token_store_load_secure(data_dir: &std::path::Path) -> Value {
    let mut store = crate::store::docs::wb_token_store_load(&crate::store::db(data_dir));
    let Some(tokens) = store.get_mut("tokens").and_then(Value::as_object_mut) else {
        return store;
    };
    for (id, rec) in tokens.iter_mut() {
        let Some(rm) = rec.as_object_mut() else { continue };
        let Some(sec) = crate::vault::ns_get(data_dir, "wb", id) else { continue };
        let acc = sec.get("access_token").and_then(Value::as_str).unwrap_or("");
        let rt = sec.get("refresh_token").and_then(Value::as_str).unwrap_or("");
        let mut has_access_key = false;
        let mut has_refresh_key = false;
        for k in TOKEN_SENSITIVE_KEYS {
            let is_access = k.ends_with("ccess_token");
            let val = if is_access { acc } else { rt };
            if !rm.contains_key(k) {
                continue;
            }
            if is_access {
                has_access_key = true;
            } else {
                has_refresh_key = true;
            }
            // 仅填空值：DB 明文优先（更新鲜，如迁移残留，待下次写入收敛）
            if !val.is_empty()
                && rm.get(k).and_then(Value::as_str).map_or(true, |s| s.is_empty())
            {
                rm.insert(k.to_string(), serde_json::json!(val));
            }
        }
        // rec 无任何敏感键但 vault 有值 → 补 snake_case 两键（与 save_token_store 写入形态一致）
        if !acc.is_empty() && !has_access_key {
            rm.insert("access_token".into(), serde_json::json!(acc));
        }
        if !rt.is_empty() && !has_refresh_key {
            rm.insert("refresh_token".into(), serde_json::json!(rt));
        }
    }
    store
}

/// 单账号 UPSERT + 敏感字段 vault 收敛：非空敏感值字段级合并写入 vault（不丢旧值），
/// DB 记录一律占位（空串）。vault 写失败时**数据库保持原状**（issue #153 修复 1：
/// 原「落占位行 + 返 Err」会销毁 DB 中未收敛的明文凭证，迁移场景无处恢复）——
/// 不落库直接返回 Err，凭据仅存内存，重新登录可恢复。
pub fn token_store_upsert_secure(
    data_dir: &std::path::Path,
    id: &str,
    rec: &Value,
) -> Result<(), String> {
    let mut rec = rec.clone();
    let Some(rm) = rec.as_object_mut() else {
        return crate::store::docs::wb_token_store_upsert(&crate::store::db(data_dir), id, &rec);
    };
    // 提取非空敏感值（两组键名各取其一）
    let mut acc = String::new();
    let mut rt = String::new();
    for k in TOKEN_SENSITIVE_KEYS {
        let v = rm.get(k).and_then(Value::as_str).unwrap_or("");
        if v.is_empty() {
            continue;
        }
        if k.ends_with("ccess_token") {
            acc = v.to_string();
        } else {
            rt = v.to_string();
        }
    }
    if acc.is_empty() && rt.is_empty() {
        // 无敏感值：直接落库（rec 保持调用方形态）
        return crate::store::docs::wb_token_store_upsert(&crate::store::db(data_dir), id, &rec);
    }
    let mut entry = crate::vault::ns_get(data_dir, "wb", id).unwrap_or_else(|| serde_json::json!({}));
    // vault 旧条目损坏为非对象（String/Array 等）时 index 赋值会 panic——
    // panic 点在续期/导入/OAuth 回写路径上，防御性归零重建（与
    // token_store_upsert_secure_in 同口径）
    if !entry.is_object() {
        entry = serde_json::json!({});
    }
    if !acc.is_empty() {
        entry["access_token"] = serde_json::json!(acc);
    }
    if !rt.is_empty() {
        entry["refresh_token"] = serde_json::json!(rt);
    }
    // vault 写失败：数据库保持原状，不落库（issue #153 修复 1）
    if let Err(e) = crate::vault::ns_set(data_dir, "wb", id, &entry) {
        crate::fs_utils::app_log(
            data_dir,
            &format!("[wb] vault 写入失败，token store 未落库（id={id}，凭据未持久化）: {e}"),
        );
        return Err(format!("WB 凭据加密存储失败（数据库未改动，凭据未持久化，重新登录可恢复）: {e}"));
    }
    // vault 已持久化 → DB 占位落库（明文唯一驻留地是 vault）
    for k in TOKEN_SENSITIVE_KEYS {
        if rm.contains_key(k) {
            rm.insert(k.to_string(), serde_json::json!(""));
        }
    }
    crate::store::docs::wb_token_store_upsert(&crate::store::db(data_dir), id, &rec)
}

// ── buddy-ai（国际版）token store：独立表 + 独立 vault 命名空间 ──────────────
//
// §3.4 隔离清单：与 wb 池零共享（表 / vault ns 双维度隔离）；secure 收敛口径
// （敏感字段进 vault、DB 占位）与 wb 侧完全一致，仅表名/命名空间参数化。

/// buddy-ai token store 表名（schema.rs ROW_TABLES 白名单内）
pub const BUDDY_AI_TOKEN_TABLE: &str = "buddy_ai_tokens";
/// buddy-ai vault 命名空间（与 wb 池 "wb" 隔离）
pub const BUDDY_AI_VAULT_NS: &str = "buddy-ai";

/// 通用 secure 读取（table + vault ns 参数化）：与 token_store_load_secure 同口径
fn token_store_load_secure_in(data_dir: &std::path::Path, table: &str, ns: &str) -> Value {
    let mut store = crate::store::docs::token_store_load(table, &crate::store::db(data_dir));
    let Some(tokens) = store.get_mut("tokens").and_then(Value::as_object_mut) else {
        return store;
    };
    for (id, rec) in tokens.iter_mut() {
        let Some(rm) = rec.as_object_mut() else { continue };
        let Some(sec) = crate::vault::ns_get(data_dir, ns, id) else { continue };
        let acc = sec.get("access_token").and_then(Value::as_str).unwrap_or("");
        let rt = sec.get("refresh_token").and_then(Value::as_str).unwrap_or("");
        let mut has_access_key = false;
        let mut has_refresh_key = false;
        for k in TOKEN_SENSITIVE_KEYS {
            let is_access = k.ends_with("ccess_token");
            let val = if is_access { acc } else { rt };
            if !rm.contains_key(k) {
                continue;
            }
            if is_access {
                has_access_key = true;
            } else {
                has_refresh_key = true;
            }
            if !val.is_empty()
                && rm.get(k).and_then(Value::as_str).map_or(true, |s| s.is_empty())
            {
                rm.insert(k.to_string(), serde_json::json!(val));
            }
        }
        if !acc.is_empty() && !has_access_key {
            rm.insert("access_token".into(), serde_json::json!(acc));
        }
        if !rt.is_empty() && !has_refresh_key {
            rm.insert("refresh_token".into(), serde_json::json!(rt));
        }
    }
    store
}

/// 通用 secure upsert（table + vault ns 参数化）：与 token_store_upsert_secure 同口径
///（vault 写失败时数据库保持原状不落库，issue #153 修复 1）
fn token_store_upsert_secure_in(
    data_dir: &std::path::Path,
    table: &str,
    ns: &str,
    id: &str,
    rec: &Value,
) -> Result<(), String> {
    let mut rec = rec.clone();
    let Some(rm) = rec.as_object_mut() else {
        return crate::store::docs::token_store_upsert(&crate::store::db(data_dir), table, id, &rec);
    };
    let mut acc = String::new();
    let mut rt = String::new();
    for k in TOKEN_SENSITIVE_KEYS {
        let v = rm.get(k).and_then(Value::as_str).unwrap_or("");
        if v.is_empty() {
            continue;
        }
        if k.ends_with("ccess_token") {
            acc = v.to_string();
        } else {
            rt = v.to_string();
        }
    }
    if acc.is_empty() && rt.is_empty() {
        return crate::store::docs::token_store_upsert(&crate::store::db(data_dir), table, id, &rec);
    }
    let mut entry = crate::vault::ns_get(data_dir, ns, id).unwrap_or_else(|| serde_json::json!({}));
    // vault 旧条目损坏为非对象（String/Array 等）时 index 赋值会 panic——
    // panic 点在续期/导入/OAuth 回写路径上，防御性归零重建
    if !entry.is_object() {
        entry = serde_json::json!({});
    }
    if !acc.is_empty() {
        entry["access_token"] = serde_json::json!(acc);
    }
    if !rt.is_empty() {
        entry["refresh_token"] = serde_json::json!(rt);
    }
    // vault 写失败：数据库保持原状，不落库（issue #153 修复 1）
    if let Err(e) = crate::vault::ns_set(data_dir, ns, id, &entry) {
        crate::fs_utils::app_log(
            data_dir,
            &format!("[{ns}] vault 写入失败，token store 未落库（id={id}，凭据未持久化）: {e}"),
        );
        return Err(format!("凭据加密存储失败（数据库未改动，凭据未持久化，重新登录可恢复）: {e}"));
    }
    // vault 已持久化 → DB 占位落库（明文唯一驻留地是 vault）
    for k in TOKEN_SENSITIVE_KEYS {
        if rm.contains_key(k) {
            rm.insert(k.to_string(), serde_json::json!(""));
        }
    }
    crate::store::docs::token_store_upsert(&crate::store::db(data_dir), table, id, &rec)
}

/// buddy-ai token store 读取（vault 回填，仅内存不落明文）
pub fn buddy_ai_token_store_load(data_dir: &std::path::Path) -> Value {
    token_store_load_secure_in(data_dir, BUDDY_AI_TOKEN_TABLE, BUDDY_AI_VAULT_NS)
}

/// buddy-ai token store 单账号 UPSERT（敏感字段进 buddy-ai vault 命名空间，DB 占位）
pub fn buddy_ai_token_store_upsert(
    data_dir: &std::path::Path,
    id: &str,
    rec: &Value,
) -> Result<(), String> {
    token_store_upsert_secure_in(data_dir, BUDDY_AI_TOKEN_TABLE, BUDDY_AI_VAULT_NS, id, rec)
}

/// 生效凭证 = token store 与 auth 文件中 expiresAtMs 更晚者（F-10 谁新用谁）。
/// auth 文件仅当其 uid 与账号匹配时参与双源比较（桌面当前登录态）。
/// 读 token store（SQLite 化 P3：wb_tokens 表；结构 {version, tokens:{id:rec}}）。
/// 全部 token store 读点统一入口。
pub fn load_token_store(state: &AppState) -> Value {
    token_store_load_secure(&state.data_dir)
}

pub fn effective_creds(state: &AppState, acct_id: &str, acct_uid: &str) -> Creds {
    let store: Value = load_token_store(state);
    let store_creds = store
        .get("tokens")
        .and_then(|t| t.get(acct_id))
        .map(creds_of)
        .unwrap_or_default();
    let mut file_creds = read_auth_file(state);
    if !acct_uid.is_empty() && !file_creds.uid.is_empty() && file_creds.uid != acct_uid {
        file_creds = Creds::default();
    }
    let a = store_creds.expires_at_ms;
    let b = file_creds.expires_at_ms;
    // python: file 有 token 且 (store 无到期时间 或 file 到期 >= store 到期)
    let file_newer = a.is_none() || b.is_some_and(|bv| a.map_or(true, |av| bv >= av));
    if !file_creds.access_token.is_empty() && file_newer {
        return file_creds;
    }
    store_creds
}

// ── 并发刷新防护（审查 H-1，对齐 qoder_common 同款双锁）──────────────────────

/// token store 表级读改写互斥：load→merge→upsert 非原子，签到/积分/续期/导入/
/// OAuth 多通道并发写会互相覆盖丢更新（last-writer-wins 抹掉彼此的新 token）。
/// tasks 侧 save_token_store 与 commands 侧 upsert_token_store 共用本锁串行化
/// 表级读改写；仅护本地 IO，不覆盖网络请求路径（无死锁面）。
/// 锁序约定：账号刷新锁 → 本表锁（单向获取，无环）。
pub(crate) static WB_TOKEN_STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 每账号刷新互斥（审查 H-1/P0）：签到/积分 401 自愈/续期/调度器与 schtasks CLI
/// 双进程多通道并发触发同一账号刷新时，两个线程可能同时拿旧 refresh_token 换新
/// token——服务端一次性轮换下后落库者覆盖先落库者，被覆盖方刚拿到的令牌即刻失效
///（严重时 refresh_token 一并丢，被迫重登）。以账号 id 为键的进程内锁串行化
/// 「读凭证→网络刷新→落库」全程；持锁后重读 token store 天然构成二次检查。
static WB_REFRESH_LOCKS: std::sync::Mutex<
    Option<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>,
> = std::sync::Mutex::new(None);

pub(crate) fn refresh_lock_for(acct_id: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
    let mut g = WB_REFRESH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(std::collections::HashMap::new)
        .entry(acct_id.to_string())
        .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
        .clone()
}

/// 账号移除路径主动清理（P3-L，对齐 qoder refresh_lock_remove）：回收刷新锁表项，
/// 防止账号删除后条目永驻 HashMap（进程生命周期内每次增删账号泄漏一把锁）。
/// 审查修复（M20）：仅当 Arc::strong_count==1（仅剩表内自身引用）时才回收——
/// remove 与旧持有者 drop 守卫之间有窗口，贸然 remove 会让新读者经
/// refresh_lock_for 重建新锁与旧持有者并行进入临界区，互斥失效；条目留待后续
/// 移除再回收，仅延迟不泄漏。
pub(crate) fn refresh_lock_remove(acct_id: &str) {
    let mut g = WB_REFRESH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = g.as_mut() {
        // 持表锁期间 check-then-remove 与 refresh_lock_for 的 get_or_insert 互斥，
        // get 的借用不计入 strong_count，判定可靠
        if map
            .get(acct_id)
            .map(|arc| std::sync::Arc::strong_count(arc) == 1)
            .unwrap_or(false)
        {
            map.remove(acct_id);
        }
    }
}

/// 跨进程刷新互斥（H-1 ②）：GUI 调度器与 schtasks CLI（--task-run，绕开单实例
/// 插件）双进程并存，进程内锁无法约束跨进程并发。命名互斥体按账号隔离
///（ns="wb"，scope=账号 id，锁名含 data_dir 短哈希）；抢锁失败幂等跳过本次刷新
///（沿用现有凭证，仅少一次自愈机会，无损失）。
/// C1（审查）：改按 data_dir 传参——网关侧 wb_upstream::refresh_access_token
/// 无 AppState，与 tasks 侧复用同一把锁；pub(crate) 供 api_server 模块调用。
pub(crate) fn cross_refresh_lock(
    data_dir: &std::path::Path,
    acct_id: &str,
) -> Option<crate::tasks::qoder_common::CrossProcLock> {
    let (guard, fail) =
        crate::tasks::qoder_common::CrossProcLock::try_acquire_ns(data_dir, "wb", acct_id, 5000);
    if guard.is_none() {
        let reason = fail
            .as_ref()
            .map(|f| f.describe())
            .unwrap_or_default();
        fs_utils::app_log(
            data_dir,
            &format!("[wb-fresh] 跨进程刷新锁未获取(id={acct_id}, {reason})，本轮沿用现有凭证"),
        );
    }
    guard
}

/// 写工具侧凭证副本（F-10 谁新用谁）。version≠1 拒绝写入（版本闸门）；
/// 非空字段合并 + updated_at（与 commands/workbuddy/common.rs upsert_token_store 同语义）。
/// 凭证收敛（P0-1）：落库走 token_store_upsert_secure——敏感字段进 vault、DB 占位；
/// vault 写失败时仅落占位并返回 Err（禁止明文落库）。
/// 敏感凭证/身份字段空串不覆盖（save_token_store 序列化 Creds 时 uid/domain/rt 缺省为 ""，
/// 直接 merge 会把 store 里已有的非空 RT/uid 抹成空串）
const TOKEN_MERGE_NO_EMPTY_KEYS: [&str; 8] = [
    "access_token",
    "accessToken",
    "refresh_token",
    "refreshToken",
    "uid",
    "domain",
    "enterprise_id",
    "enterpriseId",
];

/// token store 单账号记录字段级合并（纯函数，commands 侧 upsert_token_store 共用）：
/// null 与上述字段空串跳过；access/refresh token 值变化时拨新 `cred_updated_at_ms`
///（区别于文件同步的 updated_at——后者每次回写都会刷新，不能代表凭证轮换时刻）。
pub(crate) fn merge_token_store_rec(existing: &Value, incoming: &Value) -> Value {
    let mut rm = existing.as_object().cloned().unwrap_or_default();
    let pick_str = |m: &serde_json::Map<String, Value>, k1: &str, k2: &str| -> String {
        m.get(k1)
            .and_then(Value::as_str)
            .or_else(|| m.get(k2).and_then(Value::as_str))
            .unwrap_or("")
            .to_string()
    };
    let old_at = pick_str(&rm, "access_token", "accessToken");
    let old_rt = pick_str(&rm, "refresh_token", "refreshToken");
    if let Some(im) = incoming.as_object() {
        for (k, v) in im {
            if v.is_null() {
                continue;
            }
            if v.as_str() == Some("") && TOKEN_MERGE_NO_EMPTY_KEYS.contains(&k.as_str()) {
                continue;
            }
            rm.insert(k.clone(), v.clone());
        }
    }
    let new_at = pick_str(&rm, "access_token", "accessToken");
    let new_rt = pick_str(&rm, "refresh_token", "refreshToken");
    if new_at != old_at || new_rt != old_rt {
        // last_refresh_ms 只记录客户端/上游报告的 lastRefreshTime（令牌代次时钟），
        // 绝不用写库墙钟冒充——否则写入旧快照时会把旧令牌的代次时间伪装成「现在」
        rm.insert(
            "cred_updated_at_ms".into(),
            serde_json::json!(chrono::Utc::now().timestamp_millis()),
        );
    }
    rm.insert("updated_at".into(), serde_json::json!(fs_utils::now_iso()));
    Value::Object(rm)
}

pub fn save_token_store(state: &AppState, id: &str, creds: &Creds) -> Result<(), String> {
    // H-1：表级读改写互斥（与 commands 侧 upsert_token_store 共锁）
    let _table = WB_TOKEN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store: Value = load_token_store(state);
    if !store.is_object() {
        store = serde_json::json!({});
    }
    let obj = store.as_object_mut().unwrap();
    match obj.get("version") {
        Some(v) if v.as_i64() != Some(1) => {
            return Err("token_store 版本不识别，拒绝写入".to_string());
        }
        _ => {}
    }
    obj.insert("version".into(), serde_json::json!(1));
    let tokens = obj.entry("tokens").or_insert_with(|| serde_json::json!({}));
    let existing = tokens.get(id).cloned().unwrap_or_else(|| serde_json::json!({}));
    let val = serde_json::to_value(creds).map_err(|e| e.to_string())?;
    let rec = merge_token_store_rec(&existing, &val);
    token_store_upsert_secure(&state.data_dir, id, &rec)?;
    // version 闸门语义不变（整库字段，单行 upsert 不携带 version——写入 kv 元数据）
    crate::store::docs::wb_token_store_save_version(&crate::store::db(&state.data_dir), 1)
}

// ── 客户端指纹伪装（issue #48）─────────────────────────────────────────────

/// billing/签到/刷新链路桌面端 UA 兜底（动态解析失败时使用）：
/// 必须带版本号——裸 "WorkBuddy" 在个人中心「请求明细」的客户端列识别为 "-"。
/// 实际取值走 [`desktop_ua`]，跟随本机已安装客户端版本（避免 5.8.4 这类淘汰
/// 版本号成为弱风控特征）。
#[allow(dead_code)]
pub const WB_DESKTOP_UA: &str = "WorkBuddy/5.13.2";

/// 当前官方桌面客户端版本（与 chat 侧指纹同源，动态解析本机客户端并归一 3 段；
/// 解析失败回退 5.13.2）。任务链/鉴权/刷新链的 UA 必须与之同步，否则非模型
/// 请求会被上游视为旧版/非官方客户端，进而吊销整条账号会话。
pub fn desktop_version() -> String {
    let v = crate::api_server::wb_upstream::wb_client_fingerprint(false)
        .version
        .clone();
    if v.trim().is_empty() {
        "5.13.2".to_string()
    } else {
        v
    }
}

/// 官方桌面 RPC 层 UA（`WorkBuddy/<ver> WorkBuddy/<ver> CLI/<cli>` 三段式）：
/// 5.13.2 真机 refresh / OAuth 三端点 / RPC 链路均为三段式（仅 billing axios 层用 axios/1.16.1）。
pub fn desktop_ua() -> String {
    let ua = crate::api_server::wb_upstream::wb_client_fingerprint(false).ua.clone();
    if ua.trim().is_empty() {
        "WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0".to_string()
    } else {
        ua
    }
}

/// 官方 5.13.2 RPC / billing / refresh 链通用身份头（不含 X-IDE-*——真机这些链不发 IDE 头）：
/// `X-Client-Version/Platform/Product` + `x-device-token`（turing-sdk 真令牌可用时附带）。
pub fn desktop_identity_headers() -> Vec<(String, String)> {
    let ver = desktop_version();
    let mut h = vec![
        ("X-Client-Version".to_string(), ver),
        ("X-Client-Platform".to_string(), "windows".to_string()),
        ("X-Client-Product".to_string(), "WorkBuddy".to_string()),
    ];
    if let Some(tok) = crate::api_server::wb_device_token::current_token() {
        h.push(("x-device-token".to_string(), tok));
    }
    h
}

/// 账号级稳定设备指纹：sha256("wb-fingerprint:{kind}:{uid}") 前 16 字节 →
/// 32 位小写十六进制。同账号恒定（虚拟设备稳定）、跨账号隔离（防关联）；
/// uid 为空返回 None（缺失即不带，不伪造）。
pub fn derive_device_fingerprint(uid: &str, kind: &str) -> Option<String> {
    if uid.trim().is_empty() {
        return None;
    }
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("wb-fingerprint:{kind}:{uid}").as_bytes());
    let d = h.finalize();
    Some(d[..16].iter().map(|b| format!("{b:02x}")).collect())
}

/// refresh token 指纹（P2，issue #312）：sha256 前 12 位十六进制，用于刷新链
/// 日志的「RT 轮换挤兑」诊断——对照 fp 序列可判定 RT 是否被非本工具一方轮换
/// （官方桌面端/他机/其他工具同号登录会各自刷新，先刷新者落库后其余持旧 RT
/// 一刷新即整族吊销）。绝不落 RT 明文。
pub fn rt_fp12(rt: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(rt.as_bytes());
    let d = h.finalize();
    d[..6].iter().map(|b| format!("{b:02x}")).collect()
}

// ── 统一请求头（§5.3）───────────────────────────────────────────────────────

/// Bearer + X-User-Id（缺省 X-No-* 占位）+ 官方 5.13.2 RPC 身份头（动态三段式 UA、
/// X-Client-*、真设备令牌 x-device-token、X-Domain）；web_platform=true 附加
/// X-Client-Platform: web（积分三件套必需）。
/// 不再携带旧版 X-Machine-ID/X-Session-ID（按 uid 派生的伪设备指纹非官方 5.13.2
/// 形态，且不同账号各不相同，属上游风控可识别异常）。
pub fn build_auth_headers(creds: &Creds, web_platform: bool) -> Vec<(String, String)> {
    let mut h = vec![
        (
            "Authorization".to_string(),
            format!("Bearer {}", creds.access_token),
        ),
        ("User-Agent".to_string(), desktop_ua()),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    h.extend(desktop_identity_headers());
    if creds.uid.is_empty() {
        h.push(("X-No-User-Id".to_string(), "1".to_string()));
    } else {
        h.push(("X-User-Id".to_string(), creds.uid.clone()));
    }
    if !creds.domain.is_empty() {
        h.push(("X-Domain".to_string(), creds.domain.clone()));
    }
    if web_platform {
        for (k, v) in h.iter_mut() {
            if k.eq_ignore_ascii_case("X-Client-Platform") {
                *v = "web".to_string();
            }
        }
    }
    h
}

/// CN token 刷新端点真机 17 头集合（5.13.2 抓包 official_refresh_cn_head 逐头核对）：
/// - `X-Auth-Refresh-Source: plugin`（非 workbuddy）；
/// - 同时携带 `Authorization: Bearer <旧 access>` 与 `X-Refresh-Token`（旧 access 为空才缺省）；
/// - 带 `X-Client-*`、`X-Domain: www.workbuddy.cn`、`X-Product: SaaS`、`x-device-token`，
///   **不带** `X-IDE-*` / `Origin` / `Referer` / `X-Requested-With`。
pub fn cn_refresh_headers(
    uid: &str,
    access_token: &str,
    refresh_token: &str,
) -> Vec<(String, String)> {
    let mut h = vec![
        (
            "Accept".to_string(),
            "application/json, text/plain, */*".to_string(),
        ),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("X-Domain".to_string(), "www.workbuddy.cn".to_string()),
        ("X-Refresh-Token".to_string(), refresh_token.to_string()),
        ("X-Auth-Refresh-Source".to_string(), "plugin".to_string()),
        (
            "X-Request-ID".to_string(),
            uuid::Uuid::new_v4().simple().to_string(),
        ),
    ];
    h.extend(desktop_identity_headers());
    h.push(("User-Agent".to_string(), desktop_ua()));
    h.push(("X-Product".to_string(), "SaaS".to_string()));
    if !access_token.trim().is_empty() {
        h.push((
            "Authorization".to_string(),
            format!("Bearer {}", access_token.trim()),
        ));
    }
    if !uid.trim().is_empty() {
        h.push(("X-User-Id".to_string(), uid.to_string()));
    }
    h
}

/// POST JSON → (http_status, parsed, raw_text)；status=0 表示网络不可达
///（对齐 python post_json 三元组；HTTPError 同样返回状态码与响应体原文）。
pub fn post_json_raw(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
) -> (u16, Option<Value>, String) {
    let mut req = agent.post(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_string(&body.to_string()) {
        Ok(resp) => {
            // 审查 P2：读取失败不再吞成空串（调用方诊断日志需区分「空响应」与「读取失败」）
            let raw = resp.into_string().unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            let parsed = serde_json::from_str(&raw).ok();
            // 需求（2026-12-24）：HTTP 200 但响应形态异常（JSON 不可解析且非空）落详情
            if parsed.is_none() && !raw.trim().is_empty() {
                fs_utils::log_upstream_response_detail(&format!("wb_task POST {url}"), 200, &raw);
            }
            (200, parsed, raw)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let raw = resp.into_string().unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            let parsed = serde_json::from_str(&raw).ok();
            fs_utils::log_upstream_response_detail(&format!("wb_task POST {url}"), code, &raw);
            (code, parsed, raw)
        }
        Err(e) => {
            fs_utils::log_upstream_response_detail(&format!("wb_task POST {url}"), 0, &e.to_string());
            (0, None, e.to_string())
        }
    }
}

/// POST JSON → (http_status, parsed)；status=0 表示网络不可达
///（对齐 python post_json 三元组的可消费部分；HTTPError 同样返回状态码）。
pub fn post_json(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
) -> (u16, Option<Value>) {
    let (status, parsed, _) = post_json_raw(agent, url, headers, body);
    (status, parsed)
}

/// GET 请求 → (http_status, parsed, raw_text)；status=0 网络不可达
///（对齐 python get_json，F-17 成长中心等 GET 端点；HTTPError 同样返回状态码）。
pub fn get_json(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
) -> (u16, Option<Value>, String) {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.call() {
        Ok(resp) => {
            // 审查 P2：读取失败不再吞成空串（调用方诊断日志需区分「空响应」与「读取失败」）
            let raw = resp.into_string().unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            let parsed = serde_json::from_str(&raw).ok();
            // 需求（2026-12-24）：HTTP 200 但响应形态异常（JSON 不可解析且非空）落详情
            if parsed.is_none() && !raw.trim().is_empty() {
                fs_utils::log_upstream_response_detail(&format!("wb_task GET {url}"), 200, &raw);
            }
            (200, parsed, raw)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let raw = resp.into_string().unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
            let parsed = serde_json::from_str(&raw).ok();
            fs_utils::log_upstream_response_detail(&format!("wb_task GET {url}"), code, &raw);
            (code, parsed, raw)
        }
        Err(e) => {
            fs_utils::log_upstream_response_detail(&format!("wb_task GET {url}"), 0, &e.to_string());
            (0, None, e.to_string())
        }
    }
}

// ── 区域路由（T4.5/F-36，§5.2）──────────────────────────────────────────────
// CN：billing/积分走 www.codebuddy.cn、活动接口走 www.workbuddy.cn；
// Global（domain 含 .workbuddy.ai）全走 www.workbuddy.ai。
// token refresh 随区域切换（R-2a 实测收口：Intl=workbuddy.ai /v2/plugin/auth/token/refresh
// code 0，rt 每次轮换）——见下方 region_refresh_url；REFRESH_URL 仅 CN 侧消费。

pub const BILLING_BASE_CN: &str = "https://www.codebuddy.cn";
pub const BILLING_BASE_GLOBAL: &str = "https://www.workbuddy.ai";
/// CN 活动/积分网关（签到/活动 banner/成长任务/积分领取走 www.workbuddy.cn，
/// 与 BILLING_BASE_CN=codebuddy.cn（token refresh）是**两个不同域**——
/// credits.rs 三处散点收敛到此单点（§4.5 域名收敛，CN 行为保持不变）
pub const ACTIVITY_BASE_CN: &str = "https://www.workbuddy.cn";
/// CN 刷新端点：官方 5.13.2 真机抓包 Host 为 `www.workbuddy.cn`（与 X-Domain 同域自洽）
pub const REFRESH_URL: &str = "https://www.workbuddy.cn/v2/plugin/auth/token/refresh";

/// 活动/积分网关 base 按区域取用（§4.5 域名收敛：Global=workbuddy.ai、
/// CN=workbuddy.cn，消除 credits.rs 中「含 workbuddy.ai 判定 + 双域混用」散点）
pub fn region_activity_base(domain: &str) -> &'static str {
    if is_global_region(domain) {
        BILLING_BASE_GLOBAL
    } else {
        ACTIVITY_BASE_CN
    }
}

pub fn is_global_region(domain: &str) -> bool {
    domain.contains(".workbuddy.ai")
}

pub fn region_billing_base(domain: &str) -> &'static str {
    if is_global_region(domain) {
        BILLING_BASE_GLOBAL
    } else {
        BILLING_BASE_CN
    }
}

/// 域名双探测（§2.2 接口稳定性）：主域名在前、备用域名在后。
pub fn billing_bases(domain: &str) -> [&'static str; 2] {
    let main = region_billing_base(domain);
    let alt = if main == BILLING_BASE_CN {
        BILLING_BASE_GLOBAL
    } else {
        BILLING_BASE_CN
    };
    [main, alt]
}

// ── 区域端点结构体（buddy-ai 国际版，阶段 1 开工项）────────────────────────
//
// 《Buddy国际版支持落地方案.md》§4.1：从硬编码提升为 WbRegionEndpoints，
// CN/Global 两份静态实例。Gate 阻塞层已全部实测收口（2026-10-15，§5）：
// R-1 OAuth 全链路 / R-2a refresh / R-3 身份 / R-6 billing 字段同构。
// 身份基座 = WorkBuddy 桌面端身份（§8-1 推荐候选：模型目录最全 51 个、
// 两外部项目长期实证）；UA/版本号单点维护，版本更新仅改常量。

/// 区域端点集（常量仅承载，不接线；阶段 2 网关转发按账号 region 分流——
/// chat/refresh/billing 三字段届时由 wb_upstream/wb_common 消费，当前仅 auth 链读用）
#[allow(dead_code)]
pub struct WbRegionEndpoints {
    /// chat 网关 base（/v2/chat/completions）
    pub chat_base: &'static str,
    /// OAuth 三件套 base（auth/state → auth/token → login/account）
    pub auth_base: &'static str,
    /// authUrl 缺失/不完整时的登录页构造 base（resolve_auth_url 回退形态）
    pub login_base: &'static str,
    /// auth/state platform 参数——国际版的灵魂差异（附录 B 修正 3：必须纳入字段）
    pub platform: &'static str,
    /// OAuth 请求 Origin/Referer（CN=www.codebuddy.cn / Intl=www.workbuddy.ai）
    pub web_origin: &'static str,
    /// OAuth ④ 步账号资料端点路径（R-1：国际域单数 `/v2/plugin/auth/account` 404，
    /// 账号标识走 JWT sub 兜底；CN 为 `/v2/plugin/login/account`）
    pub account_path: &'static str,
    /// token refresh base（/v2/plugin/auth/token/refresh 前缀）
    pub refresh_base: &'static str,
    /// billing/meter base
    pub billing_base: &'static str,
    /// 出站身份 UA（桌面腿）
    pub ua: &'static str,
    /// 客户端版本（authUrl version 参数，R-1：官方桌面端实证 5.7.6；可选参数）
    pub client_version: &'static str,
}

/// CN 区（2026-10-18 实测：platform=workbuddy + WorkBuddy 桌面 UA 两者同时满足，
/// 服务端才返回 www.workbuddy.cn/login 新登录页；老 UA 下改 platform 无效、
/// 新 UA 下 platform=CLI 亦回老链接，Origin 无影响。auth API 上游仍是 copilot.tencent.com）
pub const REGION_CN: WbRegionEndpoints = WbRegionEndpoints {
    // chat 网关已随 PR #279 迁 www.workbuddy.cn（官方桌面端端点实证）；与
    // wb_upstream::WB_CHAT_HOST_CN 同源对齐，防阶段 2 接线时双源漂移回旧域
    chat_base: "https://www.workbuddy.cn",
    auth_base: "https://copilot.tencent.com",
    login_base: "https://www.workbuddy.cn",
    platform: "workbuddy",
    web_origin: "https://www.codebuddy.cn",
    account_path: "/v2/plugin/login/account",
    refresh_base: "https://www.codebuddy.cn",
    billing_base: BILLING_BASE_CN,
    // 与国际区同形态三段式（对齐官方桌面端 5.8.3 抓包；auth 探针已验证）
    ua: "WorkBuddy/5.8.3 WorkBuddy/5.8.3 CLI/2.161.0",
    client_version: "5.8.3",
};

/// Global 区（buddy-ai）：workbuddy.ai 单一鉴权门面（R-9 实锤两域同账号体系，无双门面）
pub const REGION_GLOBAL: WbRegionEndpoints = WbRegionEndpoints {
    chat_base: "https://www.workbuddy.ai",
    auth_base: "https://www.workbuddy.ai",
    login_base: "https://www.workbuddy.ai",
    platform: "workbuddy-ai",
    web_origin: "https://www.workbuddy.ai",
    account_path: "/v2/plugin/auth/account",
    refresh_base: "https://www.workbuddy.ai",
    billing_base: BILLING_BASE_GLOBAL,
    // R-3 附录 A：桌面端身份 `WorkBuddy/5.5.2 WorkBuddy AI/5.5.2 CLI/2.137.1`
    ua: "WorkBuddy/5.5.2 WorkBuddy AI/5.5.2 CLI/2.137.1",
    // R-1：官方桌面端 authUrl 实证带 version=5.7.6（比 UA 基准 5.5.2 新，跟进官方）
    client_version: "5.7.6",
};

/// 区域端点取用（唯一入口，杜绝散落硬编码；阶段 2 网关转发接线时启用）
#[allow(dead_code)]
pub fn region_endpoints(global_region: bool) -> &'static WbRegionEndpoints {
    if global_region {
        &REGION_GLOBAL
    } else {
        &REGION_CN
    }
}

/// token refresh URL 按区域收敛（G-2）：三处硬编码统一到本函数。
/// R-2a 实测收口（2026-10-15）：`www.workbuddy.ai/v2/plugin/auth/token/refresh` code 0，
/// `X-Auth-Refresh-Source` 取 plugin / workbuddy 均接受，refreshToken 每次轮换（回写为准）。
pub fn region_refresh_url(domain: &str) -> &'static str {
    if is_global_region(domain) {
        "https://www.workbuddy.ai/v2/plugin/auth/token/refresh"
    } else {
        REFRESH_URL
    }
}

// ── token 刷新（F-09）──────────────────────────────────────────────────────

/// refresh 失败原因（审查 P1-4：区分「凭证失效」与「网络故障」，
/// 供调用方决定是否标记 needs_relogin——网络失败不应误标）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshFail {
    /// 无 refreshToken（不可刷新）
    NoRefreshToken,
    /// 网络不可达 / 传输层失败（不标记重登录，下次重试）
    Network,
    /// HTTP 4xx 真凭证拒绝（401/403/400 invalid_grant 等）：refresh token 已失效
    ///（应标记 needs_relogin）。429（限流）/408（超时）不在此列——瞬态，归 Network
    Auth,
    /// 200 但响应无 accessToken（响应结构异常，不标记重登录）
    BadResponse,
    /// H-1：跨进程锁未获取（他方进程正在刷新同账号，本侧幂等跳过；不标记重登录）
    Busy,
}

/// refresh 4xx 响应体 → 上游错误细节（issue #118）：提取 OAuth 标准
/// error/error_description（如 `invalid_grant: Session doesn't have required client`）
/// 及常见 message 字段；JSON 不可解析时回退原文截断（≤160 字符），均空返回 None。
/// 供 relogin_reason / 网关与手动刷新错误透传，让用户能区分「会话失效（重登可恢复）」
/// 与「疑似封禁」，不必再来 issue 求证。
pub fn refresh_fail_detail(parsed: Option<&Value>, raw: &str) -> Option<String> {
    // 审查修复：空白压缩——HTML/WAF 错误页多行原文会破坏 app_log 单行格式与 UI 展示
    let collapse = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(v) = parsed {
        let mut parts: Vec<&str> = Vec::new();
        for k in [
            "error",
            "error_description",
            "message",
            "msg",
            "errorMessage",
            "description",
        ] {
            if let Some(s) = v
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !parts.contains(&s) {
                    parts.push(s);
                }
            }
        }
        if !parts.is_empty() {
            // 审查修复（docker sec 批）：OAuth 字段提取后先过净化再透传——上游
            // 错误信封可能携带 token/authorization 素材，原样进 relogin_reason /
            // 网关错误会直达 app.log 与 UI；掩码优先于截断
            return Some(crate::fs_utils::sanitize_upstream_body_for_log(&collapse(
                &parts.join(": "),
            )));
        }
    }
    let raw = collapse(raw.trim());
    if raw.is_empty() {
        return None;
    }
    // 审查修复（docker sec 批）：raw 回退路径同样先净化再截断——JWT/长 hex/
    // 长 opaque 串掩码优先于 160 字符截断，防 token 跨边界残留
    let sanitized = crate::fs_utils::sanitize_upstream_body_for_log(&raw);
    let cut = sanitized
        .char_indices()
        .nth(160)
        .map(|(i, _)| i)
        .unwrap_or(sanitized.len());
    Some(sanitized[..cut].to_string())
}

/// 上游错误细节 → 用户可读处置提示（issue #118）。
/// 封禁/限制类关键词优先判定：避免混合文案（如 "session ... (account blocked)"）
/// 被会话失效分支误安抚为「重登可恢复」；不含 forbidden（WAF/HTTP 403 页
/// 普遍含该词，避免拦截页被误判为封禁）。
pub fn refresh_fail_hint(detail: &str) -> &'static str {
    let d = detail.to_ascii_lowercase();
    if d.contains("disabled")
        || d.contains("banned")
        || d.contains("suspended")
        || d.contains("blocked")
    {
        "疑似账号被禁用/限制，请到官方平台确认"
    } else if d.contains("revoked") || d.contains("rotated") {
        // issue #312：revoked 整族吊销 ≠ 普通会话过期——最常见根因是 RT 轮换挤兑
        //（多持有方）或 CN 设备校验拦截；先断开其他刷新源再重登，否则重登后很快
        // 再次被吊销
        "refresh token 已被服务端吊销（多见于 RT 轮换挤兑或设备校验拦截）：先确认该账号没有同时在官方客户端/其他机器/其他工具中登录刷新，断开其他刷新源后再重新登录"
    } else if d.contains("invalid_grant") || d.contains("session") || d.contains("token is not active") {
        "服务端会话已失效（被迫下线，非账号封禁），重新登录即可恢复"
    } else {
        "refresh token 已被服务端拒绝，重新登录或重新导入凭证可恢复"
    }
}

/// refresh 4xx → 用户可读错误消息（issue #118）：读取 ureq `Error::Status(code, resp)`
/// 的响应体，经 refresh_fail_detail / refresh_fail_hint 透传上游细节；
/// 无可提取细节时回退 fallback（调用方组装，含 HTTP 状态码文案）。
pub fn refresh_fail_msg(code: u16, resp: ureq::Response, fallback: &str) -> String {
    // R3：读取失败带标记（折叠空串会让日志落「空体」且丢 detail 回退路径）
    let raw = resp
        .into_string()
        .unwrap_or_else(|e| format!("<响应体读取失败: {e}>"));
    // 需求（2026-12-24）：refresh 非 2xx 响应详细信息落 app.log（CN/Intl 两条
    // 直连刷新链共用此收口；post_json_raw 链路已在 post_json_raw 内落）
    fs_utils::log_upstream_response_detail("wb_refresh", code, &raw);
    let parsed = serde_json::from_str::<Value>(&raw).ok();
    match refresh_fail_detail(parsed.as_ref(), &raw) {
        Some(d) => format!("刷新失败（HTTP {code}）：{d}（{}）", refresh_fail_hint(&d)),
        None => fallback.to_string(),
    }
}

// refresh_token_once（refresh_token_once_ex 的丢弃失败原因封装）已随 issue #298
// P1-2 移除：ensure_fresh 改消费失败分类以置位 needs_relogin，全仓再无「只看成功
// 与否」的调用点——保留该封装会诱导新调用点绕过失败分类（回到缺口 1 形态）

/// expiresIn/refreshExpiresIn 秒数宽容解析（docker 审查第五/六轮收敛）：
/// 数字或数字字符串；仅接受 0 < s < 10 年——负值/0 会算出过去时刻/立即过期的
/// exp_ms 覆盖旧有效值（池恒过期、兜底续期每轮必刷），异常大值属字段漂移；
/// 非法形态返回 None（调用方按「到期未知」盲区语义处理，不覆盖旧值）。
pub fn expires_in_secs(v: &Value) -> Option<i64> {
    const TEN_YEARS_SECS: i64 = 10 * 365 * 24 * 3600;
    let s = v
        .as_i64()
        .or_else(|| v.as_str().and_then(|x| x.trim().parse::<i64>().ok()))?;
    if s > 0 && s < TEN_YEARS_SECS {
        Some(s)
    } else {
        None
    }
}

/// 非 200 HTTP 状态 → 刷新失败分类（抽纯函数便于单测；对齐 qoder_common::
/// classify_refresh_status 口径）。429（限流）/408（请求超时）归 Network：二者源于
/// 服务端压力/超时等暂态因素，重试可恢复——若归 Auth 会被 ensure_fresh / wb_credits
/// 置位链升级为不可逆 needs_relogin，上游 refresh 端点限流时全池健康账号被误杀。
/// 其余 4xx（401/403/400 invalid_grant 等真凭证拒绝）归 Auth；5xx 及其余状态为
/// 服务端故障，归 Network。status=0（传输层）与 200 由调用方前置处理。
fn classify_refresh_status(status: u16) -> RefreshFail {
    if status == 429 || status == 408 {
        RefreshFail::Network
    } else if (400..500).contains(&status) {
        RefreshFail::Auth
    } else {
        RefreshFail::Network
    }
}

/// 任务链刷新（签到/定时续期/401 自愈）的带失败原因版本（审查 P1-4），同时
/// 带 RT 指纹诊断（issue #312 P2）：与网关 `wb_upstream::refresh_access_token`
/// 同口径落 `rt_fp12` 序列，补齐「仅网关刷新有 fp、任务链刷新断档」的诊断缺口；
/// 不落 RT 明文、不改返回值语义。
/// 第三元为真凭证级 4xx（401/403 等）时的上游错误细节（issue #118，如 invalid_grant
/// 及其描述；见 refresh_fail_detail）；429/408 归 Network 瞬态，detail 为 None
///（调用方走「稍后自动重试」干净文案，不渲染「需重新登录」类措辞）。
pub(crate) fn refresh_token_once_ex_logged(
    data_dir: &std::path::Path,
    acct_id: &str,
    agent: &ureq::Agent,
    creds: &Creds,
) -> (Option<Creds>, RefreshFail, Option<String>) {
    refresh_token_once_ex_impl(Some((data_dir, acct_id)), agent, creds)
}

fn refresh_token_once_ex_impl(
    log_ctx: Option<(&std::path::Path, &str)>,
    agent: &ureq::Agent,
    creds: &Creds,
) -> (Option<Creds>, RefreshFail, Option<String>) {
    if creds.refresh_token.is_empty() {
        return (None, RefreshFail::NoRefreshToken, None);
    }
    let h = cn_refresh_headers(&creds.uid, &creds.access_token, &creds.refresh_token);
    let (status, parsed, raw) = post_json_raw(agent, REFRESH_URL, &h, &serde_json::json!({}));
    if status == 0 {
        return (None, RefreshFail::Network, None);
    }
    if status != 200 {
        // 审查修复（2026-12-24 A）：429/408 归 Network 瞬态不置位，其余 4xx 保持 Auth，
        // 5xx 服务端故障归 Network——分类集中走 classify_refresh_status（对齐 qoder 口径）
        let fail = classify_refresh_status(status);
        let detail = if matches!(fail, RefreshFail::Auth) {
            if let Some((dir, aid)) = log_ctx {
                fs_utils::app_log(
                    dir,
                    &format!(
                        "wb: 账号 {aid} 任务链刷新被拒（HTTP {status}），提交 RT fp={}——若刚轮换即失效，排查官方桌面端/他机/其他工具同号登录",
                        rt_fp12(&creds.refresh_token)
                    ),
                );
            }
            refresh_fail_detail(parsed.as_ref(), &raw)
        } else {
            None // 瞬态结论不携带上游细节，调用方文案不出现「需重新登录」类措辞
        };
        return (None, fail, detail);
    }
    let Some(body) = parsed else {
        return (None, RefreshFail::BadResponse, None);
    };
    let acc = s_of(fs_utils::dig(&body, &["accessToken"]));
    if acc.is_empty() {
        return (None, RefreshFail::BadResponse, None);
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut out = creds.clone();
    out.access_token = acc;
    let ref_tok = s_of(fs_utils::dig(&body, &["refreshToken"]));
    if !ref_tok.is_empty() && ref_tok != creds.refresh_token {
        if let Some((dir, aid)) = log_ctx {
            fs_utils::app_log(
                dir,
                &format!(
                    "wb: 账号 {aid} 任务链刷新成功，RT 已轮换 fp {}→{}",
                    rt_fp12(&creds.refresh_token),
                    rt_fp12(&ref_tok)
                ),
            );
        }
        out.refresh_token = ref_tok;
    } else if !ref_tok.is_empty() {
        out.refresh_token = ref_tok;
    }
    // 审查修复（第五/六轮收敛）：expires_in_secs 过滤 0/负值/数字串漂移——
    // 负值算出过去时刻的 exp_ms 覆盖旧有效值，池过期判定恒过期、兜底续期每轮必刷
    out.expires_at_ms = fs_utils::dig(&body, &["expiresIn"])
        .and_then(|v| expires_in_secs(&v))
        .map(|e| now_ms + e * 1000);
    out.refresh_expires_at_ms = fs_utils::dig(&body, &["refreshExpiresIn"])
        .and_then(|v| expires_in_secs(&v))
        .map(|e| now_ms + e * 1000);
    (Some(out), RefreshFail::NoRefreshToken, None)
}

/// refresh 4xx 错误细节是否为「服务端主动吊销 RT」形态（issue #271）：
/// `invalid_grant` + `revoked`（如 `12153:refresh token failed, idsvc token:
/// invalid_grant: refresh token revoked`）。吊销常因 RT 轮换挤兑——桌面客户端
/// 持有的旧 RT 被上游轮换吊销，而客户端可能刚在 auth 文件留下更新的凭证。
fn is_revoked_detail(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("invalid_grant") && (d.contains("revoked") || d.contains("rotated"))
}

/// reason 主干（「；上游: {detail}」之前的稳定部分；无该分隔符则原样）。
/// mark_needs_relogin 去重比较用（2026-12-24 C）：上游 detail 会随响应抖动
///（错误描述变化/截断等），整串相等判定恒 miss，每轮重复落盘+日志——
/// 主干（触发源描述）相同即视为同一置位。落库仍存完整 reason，detail 信息不丢。
fn relogin_reason_trunk(reason: &str) -> &str {
    match reason.find("；上游:") {
        Some(i) => &reason[..i],
        None => reason,
    }
}

/// 标记账号需重新登录（审查 P1-4：刷新凭证失效时回写账号池，
/// 网关池同步（sync_from_wb disabled=needs_relogin）与调度跳过随之生效）
pub fn mark_needs_relogin(state: &AppState, acct_id: &str, reason: &str) {
    let store = crate::store::db(&state.data_dir);
    // 读-改-写互斥：罩住 load→改→save 段，防命令/后台/调度线程旧副本整文档覆盖
    let _guard = state.wb_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = crate::store::docs::wb_pool_load(&store);
    // 审查修复（2026-12-24 B②）：mark 前读旧值去重——已为 true 且 reason 相同则
    // 跳过落库与 app_log（刷新重试每轮都置位的重复 mark 不再空转写盘/刷日志）；
    // notify_account_state 保持原逻辑（自带同账号同事件 24h 冷却防重，不因去重回归）
    let mut changed = false;
    let mut already_marked = false;
    if let Some(arr) = pool.get_mut("accounts").and_then(Value::as_array_mut) {
        for a in arr {
            if a.get("id").and_then(Value::as_str) == Some(acct_id) {
                // 审查修复（2026-12-24 C）：去重按 reason 主干比较——上游 detail 抖动
                // 时整串不等恒 miss，每轮重复落盘+日志；主干相同即去重命中。
                // 落库仍存完整 reason（首次的 detail 保留，信息不丢）
                let same = a.get("needs_relogin").and_then(Value::as_bool).unwrap_or(false)
                    && a.get("relogin_reason")
                        .and_then(Value::as_str)
                        .map(|p| relogin_reason_trunk(p) == relogin_reason_trunk(reason))
                        .unwrap_or(false);
                if same {
                    already_marked = true;
                    continue;
                }
                a["needs_relogin"] = serde_json::json!(true);
                a["relogin_reason"] = serde_json::json!(reason);
                changed = true;
            }
        }
    }
    if changed {
        // 审查修复（2026-12-24 B①）：写失败不再静默——落 app_log 留痕（含 uid 与
        // 错误摘要）；原实现 `let _ = save` 吞错且日志恒说「已标记」，落库失败时
        // 网关池同步/调度跳过全都不生效却无迹可循
        if let Err(e) = crate::store::docs::wb_pool_save(&store, &pool) {
            // 审查修复（2026-12-24 E）：原「标记仅内存生效」失实——pool 只改在本函数
            // 局部副本，落库失败时内存同样未生效，下轮重试会重新置位再写
            fs_utils::app_log(
                &state.data_dir,
                &format!("wb: 账号 {acct_id} needs_relogin 落库失败，本次标记未生效，下轮重试自动重写（原因: {e}）"),
            );
        } else {
            // 审查修复（2026-12-24 W4）：成功文案受 save 结果约束——落库失败时
            // 不再紧跟着自相矛盾地说「已标记需重新登录」
            fs_utils::app_log(
                &state.data_dir,
                &format!("wb: 账号 {acct_id} 已标记需重新登录（{reason}）"),
            );
        }
        // issue #220 P3：状态跃迁主动告警（AccountState 事件；同账号同事件 24h
        // 冷却防重——刷新重试每轮都置位也不会刷屏）。经全局句柄弹桌面通知 + 渠道
        crate::notify::notify_account_state(
            crate::notify::global_app(),
            &state.data_dir,
            acct_id,
            "needs_relogin",
            "WorkBuddy 账号需重新登录",
            &format!("账号 {acct_id}：{reason}。请重新扫码登录，签到与网关取号已跳过该账号"),
        );
    } else if already_marked {
        // 去重命中：跳过落库与 app_log；告警保持原逻辑继续走（24h 冷却防重）
        crate::notify::notify_account_state(
            crate::notify::global_app(),
            &state.data_dir,
            acct_id,
            "needs_relogin",
            "WorkBuddy 账号需重新登录",
            &format!("账号 {acct_id}：{reason}。请重新扫码登录，签到与网关取号已跳过该账号"),
        );
    }
}

// ── 近期 401 时间表（issue #298 P2/P3 共享基座）────────────────────────────

/// 近期 401 观察窗口（秒）：网关 chat / 积分链路每见 401 记一笔；窗口内的账号
/// 视为「凭证可疑」，绕过惰性续期门强制探活一次（刷新成功即自愈或判死）
pub const WB_401_PROBE_WINDOW_SECS: i64 = 6 * 3600;

static RECENT_WB_401: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, i64>>,
> = std::sync::OnceLock::new();

fn recent_401_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    RECENT_WB_401.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 网关/积分链路观测到该账号 401 时记一笔（时间戳；重复记录覆盖为最新）
pub fn note_wb_401(acct_id: &str) {
    let mut guard = recent_401_map().lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Utc::now().timestamp();
    guard.retain(|_, ts| now - *ts < WB_401_PROBE_WINDOW_SECS * 4);
    guard.insert(acct_id.to_string(), now);
}

/// 该账号窗口内是否出现过 401（凭证可疑 → 惰性门放行探活，issue #298 P3）
pub fn recent_wb_401(acct_id: &str) -> bool {
    let guard = recent_401_map().lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Utc::now().timestamp();
    guard
        .get(acct_id)
        .map(|ts| now - *ts < WB_401_PROBE_WINDOW_SECS)
        .unwrap_or(false)
}

/// 观测到该账号恢复可用（2xx / 刷新成功）时清除可疑标记
pub fn clear_wb_401(acct_id: &str) {
    let mut guard = recent_401_map().lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(acct_id);
}

// ── 本地 quota 端口发现兜底（T5.8/F-21）────────────────────────────────────
// 云端 billing 全链失败时的最后兜底：WorkBuddy/CodeBuddy 桌面端本地服务在
// 127.0.0.1 暴露 quota 查询端点。发现顺序：
// ① ~/.workbuddy/*.port 文件声明的端口；② 固定候选端口；③ 有界端口段。
// 红线：单次单发不重试、每端口 0.8s 超时、候选总数有界。

const QUOTA_PATH: &str = "/api/v1/quota";
const QUOTA_PORT_CANDIDATES: [u16; 4] = [18789, 11101, 8890, 8899];
const QUOTA_PORT_RANGE: std::ops::RangeInclusive<u16> = 18780..=18795;

// 审查修复（quota 探测闸门）：容器/无桌面客户端环境下本机无 quota 端点可连，
// *.port 恒空后仍会对固定候选 + 有界端口段逐端口串行探测，每端口烧满 0.8s
// 超时，阻塞积分/调度线程。环境变量 AIWORK_DISABLE_LOCAL_QUOTA 置 1/true
//（不区分大小写）时整体跳过本地探测，直接空返回（与探测失败同语义：上游
// local_quota_balance → None，按「云端全链失败且无本地兜底」处理）。
const LOCAL_QUOTA_DISABLE_ENV: &str = "AIWORK_DISABLE_LOCAL_QUOTA";

/// 闸门取值判定：仅 1 / true（不区分大小写、容忍首尾空白）视为开启；
/// 未设置/0/false/其他值均不开启（fail-open 保持原探测行为）。
fn env_flag_on(v: Option<&str>) -> bool {
    v.map(|s| {
        let s = s.trim();
        s.eq_ignore_ascii_case("1") || s.eq_ignore_ascii_case("true")
    })
    .unwrap_or(false)
}

fn local_quota_disabled() -> bool {
    match std::env::var(LOCAL_QUOTA_DISABLE_ENV) {
        Ok(v) => env_flag_on(Some(&v)),
        Err(_) => false,
    }
}

/// 响应含 remaining/credits/quota/balance 任一键即认定 quota 端点（浅层宽容）。
fn quota_looks_valid(v: &Value, depth: usize) -> bool {
    if depth > 3 {
        return false;
    }
    if let Some(map) = v.as_object() {
        for (k, val) in map {
            let kl = k.to_ascii_lowercase();
            if kl == "remaining" || kl == "credits" || kl == "quota" || kl == "balance" {
                return true;
            }
            if quota_looks_valid(val, depth + 1) {
                return true;
            }
        }
    }
    false
}

fn quota_probe_port(agent: &ureq::Agent, port: u16) -> Option<Value> {
    let url = format!("http://127.0.0.1:{port}{QUOTA_PATH}");
    let resp = agent
        .get(&url)
        .timeout(Duration::from_millis(800))
        .set("User-Agent", "WorkBuddy")
        .set("Accept", "application/json")
        .call()
        .ok()?;
    let raw = resp.into_string().ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    quota_looks_valid(&v, 0).then_some(v)
}

/// 发现本机 quota 服务：*.port 声明端口 → 固定候选 → 有界端口段。
/// 返回已确认可用的 (port, 响应)（按发现序，至多 limit 个）。
pub fn discover_local_quota_services(
    agent: &ureq::Agent,
    limit: usize,
) -> Vec<(u16, Value)> {
    // 审查修复（quota 探测闸门）：AIWORK_DISABLE_LOCAL_QUOTA=1/true 时视本地
    // quota 数据不可用，跳过 *.port / 固定候选 / 端口段的逐端口探测循环，直接空返回
    if local_quota_disabled() {
        return vec![];
    }
    let mut found: Vec<(u16, Value)> = vec![];
    let mut seen: std::collections::HashSet<u16> = Default::default();
    let mut ports: Vec<u16> = vec![];
    // ① ~/.workbuddy/*.port（服务启动时落盘的端口声明，最多扫 16 个）
    if let Ok(home) = std::env::var("USERPROFILE") {
        let wb_dir = PathBuf::from(home).join(".workbuddy");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&wb_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "port").unwrap_or(false))
            .collect();
        files.sort();
        for f in files.into_iter().take(16) {
            if let Ok(txt) = std::fs::read_to_string(&f) {
                if let Some(first) = txt.split_whitespace().next() {
                    if let Ok(p) = first.parse::<u16>() {
                        ports.push(p);
                    }
                }
            }
        }
    }
    // ② 固定候选 ③ 有界端口段
    for p in ports
        .into_iter()
        .chain(QUOTA_PORT_CANDIDATES.into_iter())
        .chain(QUOTA_PORT_RANGE.clone())
    {
        if seen.contains(&p) || p == 0 {
            continue;
        }
        seen.insert(p);
        if found.len() >= limit {
            return found;
        }
        if let Some(v) = quota_probe_port(agent, p) {
            found.push((p, v));
        }
    }
    found
}

/// 本地 quota 兜底余额：首个可用端点的 remaining/credits/balance 取数；无可用端点 None。
pub fn local_quota_balance(agent: &ureq::Agent) -> Option<f64> {
    for (_port, v) in discover_local_quota_services(agent, 2) {
        if let Some(num) = dig_num(fs_utils::dig(
            &v,
            &["remaining", "RemainingCapacity", "credits", "balance"],
        )) {
            return Some(num);
        }
    }
    None
}

/// 宽容取数：递归摘出首个数值（含数字字符串）。
pub fn dig_num(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    match v {
        Value::Null => None,
        Value::Bool(_) => None,
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Object(m) => m.values().find_map(|c| dig_num(Some(c))),
        Value::Array(a) => a.iter().find_map(|c| dig_num(Some(c))),
    }
}

// ── 惰性刷新（F-09/F-55，原 wb_common.ensure_fresh）────────────────────────

/// 惰性刷新：距过期 < lazy_hours 才刷；一次调用最多一次刷新。
/// 返回 (creds, refreshed, note)，note ∈ no_credential/vault_down/fresh/
/// expired_needs_relogin/refreshed/refresh_failed。
/// vault_down（issue #153 修复 2）：vault 系统性故障（DPAPI/快照/锁）导致凭证
/// 读出为空，与「确实无凭证」区分——暂态语义，调用方不得据此永久禁用账号。
///
/// H-1（P0 修复）：「读凭证→网络刷新→落库」全程持每账号刷新锁（进程内）+ 跨进程
/// 命名互斥体，双进程/多通道并发触发同账号刷新时串行化；持锁后重读凭证构成二次
/// 检查——他人已刷新落库则直接命中新凭证（fresh），不再重复发网络请求。新鲜快路径
/// 无锁直返（调度/签到热路径不承担锁开销）。
pub fn ensure_fresh(
    state: &AppState,
    agent: &ureq::Agent,
    acct: &Value,
    lazy_hours: i64,
) -> (Creds, bool, &'static str) {
    let acct_id = acct.get("id").and_then(Value::as_str).unwrap_or("");
    let acct_uid = acct.get("uid").and_then(Value::as_str).unwrap_or("");
    let creds = effective_creds(state, acct_id, acct_uid);
    if creds.access_token.is_empty() {
        // 修复 2（issue #153）：vault 系统性故障时 ns_get fail-secure 返回 None，
        // 与「无凭证」不可区分——故障期返回暂态 vault_down，调用方按暂态处理
        // （不永久禁用账号，故障恢复后自动自愈）
        if !crate::vault::available(&state.data_dir) {
            return (creds, false, "vault_down");
        }
        return (creds, false, "no_credential");
    }
    if let Some(exp) = creds.expires_at_ms {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let remain_h = (exp - now_ms) as f64 / 3_600_000.0;
        // issue #298 P3 探活旁路：近期（WB_401_PROBE_WINDOW_SECS 内）观测到 401 的
        // 账号不受惰性门限制——AT 剩余有效期再充足也可能是已被上游吊销的旧 token，
        // 必须真发一次刷新（成功=自愈并清标记；失败=凭证级则置位 needs_relogin）
        if remain_h > lazy_hours as f64 && !recent_wb_401(acct_id) {
            return (creds, false, "fresh");
        }
        if remain_h < 0.0 && creds.refresh_token.is_empty() {
            return (creds, false, "expired_needs_relogin");
        }
    }
    // H-1 ①：进程内每账号锁串行化；②跨进程命名互斥体（GUI/CLI 双进程）
    let lock = refresh_lock_for(acct_id);
    let _refresh_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_cross) = cross_refresh_lock(&state.data_dir, acct_id) else {
        // 他方进程刷新中：幂等跳过（沿用现有凭证，不误标 needs_relogin）
        return (creds, false, "refresh_failed");
    };
    // 二次检查：他人已刷新落库 → 直接复用新凭证（不发网络请求）
    let creds = effective_creds(state, acct_id, acct_uid);
    if creds.access_token.is_empty() {
        if !crate::vault::available(&state.data_dir) {
            return (creds, false, "vault_down");
        }
        return (creds, false, "no_credential");
    }
    if let Some(exp) = creds.expires_at_ms {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let remain_h = (exp - now_ms) as f64 / 3_600_000.0;
        if remain_h > lazy_hours as f64 && !recent_wb_401(acct_id) {
            return (creds, false, "fresh");
        }
        if remain_h < 0.0 && creds.refresh_token.is_empty() {
            return (creds, false, "expired_needs_relogin");
        }
    }
    // issue #298 P1-2：改带失败原因版本——凭证级刷新失败在此直接置位 needs_relogin。
    // 此前失败一律折叠为 "refresh_failed" 只落返回值，WB 全线唯一置位链在签到链
    //（wb_checkin），签到关闭的部署（纯服务端网关）账号被吊销后 needs_relogin
    // 永远为 false、界面无任何标识（issue #298 缺口 1）。
    // 置位口径（审查修正 B）：Auth = refresh 端点 4xx 明确拒绝（真实凭证证据）；
    // NoRefreshToken 仅在近期有 401 观测（recent_wb_401）时置位——对齐签到链
    //「已 401 + 无 RT」口径。lazy 到期/探活旁路把「AT 未过期且无 RT」的账号送进
    // 刷新段时并无 401 证据，若置位会把还有 ≤24h 生命且仅缺 RT 副本的健康账号
    // 永久误杀（AT 仍可用）；只返回 refresh_failed 保留重试。瞬态失败
    //（Network/BadResponse/Busy）一律不误标
    let (new, fail, detail) = refresh_token_once_ex_logged(&state.data_dir, acct_id, agent, &creds);
    if let Some(new) = new {
        clear_wb_401(acct_id);
        // 审查修复（M，2026-12-24）：落库失败显式留痕（对齐换源自愈分支口径）——
        // RT 一次性轮换，旧 RT 已作废，落库失败时新凭证仅本轮内存有效，重启后
        // store 仍是旧凭证，下轮刷新必 Auth 死且无日志解释。返回值维持 refreshed
        //（调用方只消费 new，fail 无结构化消费者），可观测性由 app_log 承担
        if let Err(e) = save_token_store(state, acct_id, &new) {
            crate::fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "wb: 账号 {acct_id} 刷新成功但落库失败（{e}）——新凭证仅本轮内存有效，重启后需重新登录",
                ),
            );
        }
        return (new, true, "refreshed");
    }
    if matches!(fail, RefreshFail::Auth)
        || (matches!(fail, RefreshFail::NoRefreshToken) && recent_wb_401(acct_id))
    {
        let mut reason = if matches!(fail, RefreshFail::Auth) {
            // 审查修复（L）：中性文案——本函数调用面含签到链与 run_renew_only，
            // 「兜底续期」措辞会把签到期触发误导向续期链归因
            "凭证刷新被上游拒绝（凭证级失效），需重新登录".to_string()
        } else {
            "网关观测到 401 且无 refreshToken（不可自愈），需重新登录".to_string()
        };
        if let Some(d) = detail.as_deref() {
            reason.push_str(&format!("；上游: {d}（{}）", refresh_fail_hint(d)));
        }
        // P2（issue #312）：提交的 RT 指纹落原因——挤兑诊断锚点（对照网关刷新
        // 成功轮换日志的 fp 序列，可判定 RT 是否被非本工具一方轮换，不落明文）。
        // 无 RT（NoRefreshToken 分支）不落空串哈希噪声（审查修复 R5）
        if !creds.refresh_token.is_empty() {
            reason.push_str(&format!("；提交 RT fp={}", rt_fp12(&creds.refresh_token)));
        }
        mark_needs_relogin(state, acct_id, &reason);
    }
    (creds, false, "refresh_failed")
}

/// 401 自愈专用加锁刷新（H-1）：串行化「网络刷新→落库」并做二次检查——他人已刷新
/// 落库（token store 中该账号 access_token 与调用方持有凭证不同）则直接复用新凭证，
/// 不再重复发网络请求；否则以调用方凭证刷新并落库（调用方无须再自行 save）。
/// 跨进程抢锁失败 → (None, Some(RefreshFail::Busy), None)：调用方按非 Auth 处理
///（不误标 needs_relogin，下次自然重试）。
/// 第三元为 4xx 时的上游错误细节（issue #118，见 refresh_fail_detail）。
pub fn refresh_token_once_locked(
    state: &AppState,
    agent: &ureq::Agent,
    acct_id: &str,
    stale: &Creds,
) -> (Option<Creds>, Option<RefreshFail>, Option<String>) {
    let lock = refresh_lock_for(acct_id);
    let _refresh_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_cross) = cross_refresh_lock(&state.data_dir, acct_id) else {
        return (None, Some(RefreshFail::Busy), None);
    };
    // 二次检查：store 权威源中该账号已换新 token（他人刷新落库）→ 直接复用。
    // 仅比对 store 记录（刷新产物只落 store，不落 auth 文件），避免 auth 文件
    // 属于其他账号时误判
    let store_cur: Creds = load_token_store(state)
        .get("tokens")
        .and_then(|t| t.get(acct_id))
        .map(creds_of)
        .unwrap_or_default();
    if !store_cur.access_token.is_empty() && store_cur.access_token != stale.access_token {
        return (Some(store_cur), None, None);
    }
    let (new, fail, detail) = refresh_token_once_ex_logged(&state.data_dir, acct_id, agent, stale);
    // issue #271：RT 被服务端吊销（invalid_grant/revoked）≠ 双源皆死——上游 RT
    // 轮换挤兑场景下，桌面客户端可能刚在 auth 文件留下更新的一代凭证（旧一代
    // 已被轮换吊销，新一代仍有效）。判死前换 auth 文件源重试一次（与 stale 的
    // RT 不同才值得试；归属守卫必须可独立验证——2026-12 审查 a：alt 与 stale 兜底
    // 同读一个 auth 文件会恒真，auth 文件属他账号时跨账号凭证污染）。
    // 成功即自愈落库，不误标 needs_relogin；失败保持原 Auth 结论。
    if matches!(fail, RefreshFail::Auth)
        && detail.as_deref().map(is_revoked_detail).unwrap_or(false)
    {
        // 归属 uid 从 store 池条目取（2026-12 审查 a：stale.uid 为空时不得用 auth
        // 文件自身 uid 兜底——alt 也读自同一 auth 文件，守卫恒真失效）。store 条目
        // 也无 uid 时归属完全不可验证 → 放弃换源 fail-closed（保持需重登结论，
        // 宁可误标重登不引入跨账号污染）
        let pool = crate::store::docs::wb_pool_load(&crate::store::db(&state.data_dir));
        let acct_uid: Option<String> = if stale.uid.is_empty() {
            pool.get("accounts")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|a| a.get("id").and_then(Value::as_str) == Some(acct_id))
                        .and_then(|a| a.get("uid").and_then(Value::as_str))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
        } else {
            Some(stale.uid.clone())
        };
        let Some(acct_uid) = acct_uid else {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "wb: 账号 {acct_id} refresh token 被上游吊销，但归属 uid 不可验证\
                     （store 条目与凭证均无 uid）——放弃换 auth 文件源重试（fail-closed，维持需重登结论）"
                ),
            );
            // 落入下方主路径结论（new=None, fail=Auth），调用方按需重登处理
            let _ = &new;
            return (None, Some(RefreshFail::Auth), detail);
        };
        // 候选源（解密后）：① 本账号槽位快照 auth（含 <slot>.bak）② live auth。
        // 快照优先于 live：live 往往属当前正在使用的另一个账号（uid 过滤后多半不命中），
        // 而切走回写后的本账号快照可能恰好留着客户端刚轮换出的新一代 RT（橡皮2 事故场景）。
        let profiles_root = state.data_dir.join("data").join("profiles_workbuddy");
        let snap_main = profiles_root
            .join(acct_id)
            .join("auth")
            .join("workbuddy-desktop.info");
        let snap_bak = profiles_root
            .join(format!("{acct_id}.bak"))
            .join("auth")
            .join("workbuddy-desktop.info");
        let mut sources: Vec<(Creds, i64, &str)> = Vec::new();
        for (p, label) in [
            (&snap_main, "本账号快照"),
            (&snap_bak, "本账号.bak快照"),
            (&auth_file_path(state), "live auth"),
        ] {
            if let Some((c, last_ref)) = read_auth_file_decrypted(p) {
                if !c.refresh_token.is_empty()
                    && c.refresh_token != stale.refresh_token
                    && c.uid == acct_uid
                    && !sources.iter().any(|(s, _, _)| s.refresh_token == c.refresh_token)
                {
                    sources.push((c, last_ref, label));
                }
            }
        }
        sources.sort_by(|a, b| b.1.cmp(&a.1));
        let mut any_network_fail = false;
        for (alt, _gen_ms, label) in sources.into_iter().take(2) {
            let (new2, fail2, _d2) =
                refresh_token_once_ex_logged(&state.data_dir, acct_id, agent, &alt);
            if let Some(n2) = &new2 {
                let new_uid = if n2.uid.is_empty() {
                    crate::jwt::parse(&n2.access_token).user_id.unwrap_or_default()
                } else {
                    n2.uid.clone()
                };
                if new_uid != acct_uid {
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!(
                            "wb: 账号 {acct_id} 换{label}源刷新成功，但新凭证归属 uid 与 {acct_uid} 不一致——拒绝落库（维持需重登结论）"
                        ),
                    );
                    return (None, Some(RefreshFail::Auth), detail);
                }
                match save_token_store(state, acct_id, n2) {
                    Ok(()) => {
                        clear_wb_401(acct_id);
                        fs_utils::app_log(
                            &state.data_dir,
                            &format!(
                                "wb: 账号 {acct_id} refresh token 被上游吊销，已换{label}源重试成功（新一代凭证仍有效，免重登）"
                            ),
                        );
                        return (new2, None, None);
                    }
                    Err(e) => {
                        fs_utils::app_log(
                            &state.data_dir,
                            &format!(
                                "wb: 账号 {acct_id} 换{label}源刷新成功但落库失败（{e}）——\
                                 新凭证仅本轮内存有效，不得视为免重登"
                            ),
                        );
                        return (new2, None, None);
                    }
                }
            }
            if matches!(fail2, RefreshFail::Network) {
                any_network_fail = true;
            }
        }
        if any_network_fail {
            return (None, Some(RefreshFail::Network), None);
        }
    }
    if let Some(n) = &new {
        // 审查修复（docker C-M2）：落库失败不再静默——调用方误以为已持久化，
        // RT 一次性轮换下重启即失联；留痕可观测（与 refreshed_unsaved 口径一致）
        if let Err(e) = save_token_store(state, acct_id, n) {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "wb: 账号 {acct_id} 刷新成功但落库失败（{e}）——新凭证仅本轮内存有效，重启后需重新登录"
                ),
            );
        }
    }
    // 审查修复（docker C-L1）：刷新成功路径不再残留 fail 判别值（如
    // NoRefreshToken）——调用方按 fail 分流时成功会被误带失败语义
    let fail_out = if new.is_some() { None } else { Some(fail) };
    (new, fail_out, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== 近期 401 时间表（issue #298 P3） ====================

    #[test]
    fn recent_401_tracker_roundtrip_and_isolation() {
        let a = "wb-test-401-a";
        let b = "wb-test-401-b";
        clear_wb_401(a);
        clear_wb_401(b);
        assert!(!recent_wb_401(a), "未记账时不可疑");
        note_wb_401(a);
        assert!(recent_wb_401(a), "记账后窗口内视为凭证可疑（惰性门放行探活）");
        assert!(!recent_wb_401(b), "按账号隔离，不串扰其他账号");
        clear_wb_401(a);
        assert!(!recent_wb_401(a), "恢复可用（2xx/刷新成功）后清除标记");
    }

    // ==================== 客户端指纹伪装（issue #48） ====================

    #[test]
    fn derive_device_fingerprint_deterministic_and_isolated() {
        // 同账号恒定、32 位小写 hex；不同 kind / 不同 uid 互异；uid 空缺失即不带
        let a1 = derive_device_fingerprint("u-1", "machine").unwrap();
        let a2 = derive_device_fingerprint("u-1", "machine").unwrap();
        assert_eq!(a1, a2, "同账号指纹必须恒定");
        assert_eq!(a1.len(), 32);
        assert!(a1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(
            derive_device_fingerprint("u-1", "machine").unwrap(),
            derive_device_fingerprint("u-1", "session").unwrap()
        );
        assert_ne!(
            derive_device_fingerprint("u-1", "machine").unwrap(),
            derive_device_fingerprint("u-2", "machine").unwrap(),
            "跨账号必须隔离防关联"
        );
        assert!(derive_device_fingerprint("", "machine").is_none());
        assert!(derive_device_fingerprint("  ", "machine").is_none());
    }

    #[test]
    fn auth_headers_carry_client_fingerprint() {
        let creds = Creds {
            access_token: "tk".into(),
            uid: "u-1".into(),
            domain: "d1".into(),
            ..Default::default()
        };
        let h = build_auth_headers(&creds, false);
        let get = |hs: &[(String, String)], k: &str| {
            hs.iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        // UA 带版本且动态跟随本机客户端（不得回落淘汰常量）
        let ua = get(&h, "User-Agent").expect("User-Agent 必须存在");
        assert!(ua.starts_with("WorkBuddy/"));
        assert_eq!(ua, desktop_ua());
        assert_eq!(get(&h, "X-User-Id").as_deref(), Some("u-1"));
        assert_eq!(get(&h, "X-Domain").as_deref(), Some("d1"));
        // 官方 5.13.2 RPC 身份头（X-Client-*），不带 X-IDE-* 与旧版派生伪设备指纹
        assert_eq!(get(&h, "X-Client-Version").as_deref(), Some(desktop_version().as_str()));
        assert_eq!(get(&h, "X-Client-Platform").as_deref(), Some("windows"));
        assert_eq!(get(&h, "X-Client-Product").as_deref(), Some("WorkBuddy"));
        assert!(get(&h, "X-IDE-Type").is_none());
        assert!(get(&h, "X-Machine-ID").is_none());
        assert!(get(&h, "X-Session-ID").is_none());
        // web 平台附加
        let hw = build_auth_headers(&creds, true);
        assert!(hw.iter().any(|(k, v)| k == "X-Client-Platform" && v == "web"));
        // uid/domain 缺失：X-No-* 占位、不带域标识
        let empty = build_auth_headers(&Creds::default(), false);
        assert_eq!(get(&empty, "X-No-User-Id").as_deref(), Some("1"));
        assert!(get(&empty, "X-User-Id").is_none());
        assert!(get(&empty, "X-Domain").is_none());
    }

    #[test]
    fn cn_refresh_headers_match_official_5132_shape() {
        let h = cn_refresh_headers("u-1", "at-old", "rt-1");
        let get = |k: &str| {
            h.iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("X-Auth-Refresh-Source"), Some("plugin"));
        assert_eq!(get("X-Refresh-Token"), Some("rt-1"));
        assert_eq!(get("Authorization"), Some("Bearer at-old"));
        assert_eq!(get("X-User-Id"), Some("u-1"));
        assert_eq!(get("X-Domain"), Some("www.workbuddy.cn"));
        assert_eq!(get("X-Product"), Some("SaaS"));
        assert!(get("User-Agent").unwrap_or("").contains("CLI/"));
        assert_eq!(get("X-Client-Platform"), Some("windows"));
        assert!(get("X-IDE-Type").is_none());
        assert!(get("Origin").is_none());
        assert!(get("Referer").is_none());
        assert!(get("X-Requested-With").is_none());
        // 空 access / uid 时不带空头（真机缺省即省略）
        let h2 = cn_refresh_headers("", "", "rt-1");
        assert!(!h2.iter().any(|(k, _)| k.eq_ignore_ascii_case("Authorization")));
        assert!(!h2.iter().any(|(k, _)| k.eq_ignore_ascii_case("X-User-Id")));
    }

    // ==================== refresh 4xx 透传（issue #118） ====================

    #[test]
    fn refresh_fail_detail_extracts_oauth_fields() {
        // OAuth 标准字段：error + error_description 拼接（issue #118 原始报文形态）
        let v: Value = serde_json::from_str(
            r#"{"error":"invalid_grant","error_description":"Session doesn't have required client"}"#,
        )
        .unwrap();
        let d = refresh_fail_detail(Some(&v), "").unwrap();
        assert!(d.contains("invalid_grant") && d.contains("required client"), "{d}");

        // 同文案去重：description 与 error_description 相同时不重复拼接
        let v: Value =
            serde_json::from_str(r#"{"error":"invalid_grant","error_description":"gone","description":"gone"}"#)
                .unwrap();
        let d = refresh_fail_detail(Some(&v), "").unwrap();
        assert_eq!(d.matches("gone").count(), 1, "{d}");

        // JSON 无识别字段 → 回退原文；原文为空白 / 缺失 → None
        let v = serde_json::json!({ "unexpected": 1 });
        assert_eq!(
            refresh_fail_detail(Some(&v), "plain gateway error").as_deref(),
            Some("plain gateway error")
        );
        assert_eq!(refresh_fail_detail(Some(&v), "   "), None);
        assert_eq!(refresh_fail_detail(None, ""), None);
    }

    #[test]
    fn refresh_fail_detail_truncates_long_raw_on_char_boundary() {
        // 300 个多字节汉字：按字符（非字节）边界截断到 160 字符且为严格前缀（不 panic）
        let raw = "错".repeat(300);
        let d = refresh_fail_detail(None, &raw).unwrap();
        assert_eq!(d.chars().count(), 160);
        assert!(raw.starts_with(&d), "截断结果必须是原文前缀");
        // ASCII 长文：300 个 hex 字符 run 先被净化掩码为 <hex>（掩码优先于截断，
        // docker sec 批口径同步），不再按 160 字符截断
        let d = refresh_fail_detail(None, &"a".repeat(300)).unwrap();
        assert_eq!(d, "<hex>");
        // 审查修复：多行 HTML/WAF 原文压缩为单行（不破坏 app_log 单行格式）
        let d = refresh_fail_detail(None, "<html>\r\n  <body>Blocked\r\n</body>\n</html>").unwrap();
        assert_eq!(d, "<html> <body>Blocked </body> </html>");
        // 纯空白原文压缩后为空 → None
        assert_eq!(refresh_fail_detail(None, " \n\t "), None);
    }

    #[test]
    fn refresh_fail_hint_classifies_by_keywords() {
        // 会话失效类（issue #118 原始场景）
        assert!(refresh_fail_hint("invalid_grant: Session doesn't have required client").contains("会话已失效"));
        assert!(refresh_fail_hint("token is not active").contains("会话已失效"));
        // 封禁关键词优先于会话词：混合文案不得被会话分支误安抚为「重登可恢复」
        assert!(refresh_fail_hint("Session terminated (account blocked)").contains("禁用"));
        assert!(refresh_fail_hint("user is banned").contains("禁用"));
        // 通用拒绝 → 重新登录/导入凭证
        assert!(refresh_fail_hint("invalid_client").contains("重新登录或重新导入"));
        // issue #312：revoked/rotated 整族吊销分支——先断其他刷新源再重登
        assert!(refresh_fail_hint("12153:refresh token failed:idsvc token: invalid_grant: refresh token revoked (http 401)").contains("吊销"));
        assert!(refresh_fail_hint("invalid_grant: refresh token revoked").contains("轮换挤兑"));
        assert!(refresh_fail_hint("token has been rotated").contains("轮换挤兑"));
        // 12153 实测原文（issue #312 日志）不得落入「重登即可恢复」的普通会话分支
        assert!(!refresh_fail_hint("12153:refresh token failed:idsvc token: invalid_grant: refresh token revoked (http 401)").contains("重登即可恢复"));
    }

    #[test]
    fn rt_fp12_stable_and_distinct() {
        // P2（issue #312）：指纹恒定、12 位 hex、不同输入不同指纹、空串可计算
        let a = rt_fp12("eyJhbGciOi.example.refresh.token.a");
        let a2 = rt_fp12("eyJhbGciOi.example.refresh.token.a");
        let b = rt_fp12("eyJhbGciOi.example.refresh.token.b");
        assert_eq!(a, a2);
        assert_eq!(a.len(), 12);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_eq!(rt_fp12("").len(), 12);
    }

    // ==================== 本地 quota 探测闸门（审查第 5 项） ====================

    #[test]
    fn local_quota_disable_flag_only_accepts_1_or_true() {
        // 审查修复（quota 探测闸门）：仅 1/true（任意大小写、容忍首尾空白）开启；
        // 未设置/0/false/其他值一律不开启（fail-open 保持原探测行为）。
        // 直接测纯函数而非 set_var：进程级 setenv 在并行测试下有竞态（见 api_server.rs）。
        assert!(env_flag_on(Some("1")));
        assert!(env_flag_on(Some("true")));
        assert!(env_flag_on(Some("TRUE")));
        assert!(env_flag_on(Some("True")));
        assert!(env_flag_on(Some(" 1 ")));
        assert!(env_flag_on(Some(" true ")));
        assert!(!env_flag_on(None));
        assert!(!env_flag_on(Some("")));
        assert!(!env_flag_on(Some("0")));
        assert!(!env_flag_on(Some("false")));
        assert!(!env_flag_on(Some("yes")));
        assert!(!env_flag_on(Some("10")));
        assert!(!env_flag_on(Some("enabled")));
    }

    // ==================== issue #271：吊销形态识别（换源重试的触发门） ====================

    #[test]
    fn revoked_detail_detection() {
        // issue #271 实测报文形态：invalid_grant + revoked
        assert!(is_revoked_detail(
            "12153:refresh token failed, idsvc token: invalid_grant: refresh token revoked"
        ));
        // 大小写不敏感
        assert!(is_revoked_detail("Invalid_Grant: Refresh Token REVOKED"));
        // 轮换挤兑变体（revoked/rotated 同族）
        assert!(is_revoked_detail("invalid_grant: token has been rotated"));
        // invalid_grant 但非吊销（会话失效类）：不触发换源重试
        assert!(!is_revoked_detail(
            "invalid_grant: Session doesn't have required client"
        ));
        // 吊销词但非 invalid_grant（其他 4xx）：不触发
        assert!(!is_revoked_detail("token expired, please revoke again"));
        // 空串
        assert!(!is_revoked_detail(""));
    }

    // ==================== 2026-12-24 审查修复 A/C ====================

    #[test]
    fn classify_refresh_status_429_408_transient_not_auth() {
        // A：429（限流）/408（超时）归 Network 瞬态——若归 Auth 会被 ensure_fresh /
        // wb_credits 置位链升级为不可逆 needs_relogin，上游限流时全池健康账号被误杀
        assert_eq!(classify_refresh_status(429), RefreshFail::Network);
        assert_eq!(classify_refresh_status(408), RefreshFail::Network);
        // 真凭证拒绝（401/403/400 invalid_grant 等）保持 Auth 不回归
        assert_eq!(classify_refresh_status(401), RefreshFail::Auth);
        assert_eq!(classify_refresh_status(403), RefreshFail::Auth);
        assert_eq!(classify_refresh_status(400), RefreshFail::Auth);
        assert_eq!(classify_refresh_status(404), RefreshFail::Auth);
        // 5xx 与其余非 200 状态：服务端故障，瞬态
        assert_eq!(classify_refresh_status(500), RefreshFail::Network);
        assert_eq!(classify_refresh_status(503), RefreshFail::Network);
    }

    #[test]
    fn relogin_reason_trunk_splits_at_upstream_marker() {
        assert_eq!(
            relogin_reason_trunk("兜底续期刷新被上游拒绝（凭证级失效），需重新登录；上游: detail-x（提示）"),
            "兜底续期刷新被上游拒绝（凭证级失效），需重新登录"
        );
        // 无分隔符：原样
        assert_eq!(relogin_reason_trunk("签到重试后仍 401"), "签到重试后仍 401");
        // detail 内再含同分隔符：取第一处之前
        assert_eq!(relogin_reason_trunk("主干；上游: a；上游: b"), "主干");
        assert_eq!(relogin_reason_trunk(""), "");
    }

    fn temp_state(tag: &str) -> AppState {
        let dir = std::env::temp_dir().join(format!("aiwork_wbcommon_{tag}_{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("data"));
        AppState {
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
    fn mark_needs_relogin_dedups_on_reason_trunk_detail_jitter() {
        let st = temp_state("relogin_dedup");
        let store = crate::store::db(&st.data_dir);
        let _ = crate::store::docs::wb_pool_save(
            &store,
            &serde_json::json!({"accounts": [{"id": "acct-dedup-1", "needs_relogin": false}]}),
        );
        let reason1 = "兜底续期刷新被上游拒绝（凭证级失效），需重新登录；上游: detail-A（提示A）";
        mark_needs_relogin(&st, "acct-dedup-1", reason1);
        let pool = crate::store::docs::wb_pool_load(&store);
        assert_eq!(pool["accounts"][0]["needs_relogin"], serde_json::json!(true));
        assert_eq!(
            pool["accounts"][0]["relogin_reason"],
            serde_json::json!(reason1),
            "首次置位落库完整 reason（detail 信息不丢）"
        );
        // detail 抖动（主干相同）：去重命中，不再重复落库——首次完整 reason 保留
        let reason2 = "兜底续期刷新被上游拒绝（凭证级失效），需重新登录；上游: detail-B（提示B）";
        mark_needs_relogin(&st, "acct-dedup-1", reason2);
        let pool = crate::store::docs::wb_pool_load(&store);
        assert_eq!(
            pool["accounts"][0]["relogin_reason"],
            serde_json::json!(reason1),
            "主干相同的抖动 detail 不得覆盖首次完整 reason"
        );
        // 主干变化：正常重置（新主干 + 新 detail 落库）
        let reason3 = "签到重试后仍 401；上游: detail-C（提示C）";
        mark_needs_relogin(&st, "acct-dedup-1", reason3);
        let pool = crate::store::docs::wb_pool_load(&store);
        assert_eq!(
            pool["accounts"][0]["relogin_reason"],
            serde_json::json!(reason3),
            "reason 主干变化应正常重置"
        );
        assert_eq!(pool["accounts"][0]["needs_relogin"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn merge_token_store_rec_skips_empty_tokens_and_stamps_cred_time_on_change() {
        let existing = serde_json::json!({
            "access_token": "at-keep",
            "refresh_token": "rt-keep",
            "uid": "u-keep",
            "domain": "www.workbuddy.cn",
            "expires_at_ms": 1000
        });
        // 空串 RT/uid/domain 不得抹掉已有值；到期更新但 token 未变时不拨 cred_updated_at_ms
        let merged1 = merge_token_store_rec(
            &existing,
            &serde_json::json!({
                "access_token": "",
                "refresh_token": "",
                "uid": "",
                "domain": "",
                "expires_at_ms": 2000
            }),
        );
        assert_eq!(merged1["access_token"], "at-keep");
        assert_eq!(merged1["refresh_token"], "rt-keep");
        assert_eq!(merged1["uid"], "u-keep");
        assert_eq!(merged1["domain"], "www.workbuddy.cn");
        assert_eq!(merged1["expires_at_ms"], 2000);
        assert!(merged1.get("cred_updated_at_ms").is_none());

        // token 真正轮换时才拨 cred_updated_at_ms
        let merged2 = merge_token_store_rec(
            &merged1,
            &serde_json::json!({"access_token": "at-new", "refresh_token": "rt-new"}),
        );
        assert_eq!(merged2["access_token"], "at-new");
        assert_eq!(merged2["refresh_token"], "rt-new");
        assert_eq!(merged2["uid"], "u-keep");
        assert!(merged2["cred_updated_at_ms"].as_i64().unwrap_or(0) > 0);
    }
}
