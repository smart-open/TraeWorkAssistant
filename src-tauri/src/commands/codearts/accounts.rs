//! CodeArts 账号域：AK/SK 手工入池 / 列表（脱敏）/ 改名备注分组 / 移除 / 导入导出。
//!
//! AK/SK 属最高权限凭据：明文只经 tasks::codearts_common 写 vault（ns=codearts），
//! 池与列表只保留掩码与 has_credential 徽标，命令层全程不回明文。
//! 唯一例外是「导出账号」：本地 JSON 备份必须携带 vault 明文（否则无法迁移），
//! 前端在导出前强制二次确认（对齐 Trae 导出口径）。

use std::collections::HashSet;

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::state::AppState;
use crate::tasks::codearts_common::{self, CodeartsCreds};

use super::common::{account_id_of, load_pool, mask_ak, with_pool_mut, CodeartsAccount};

#[derive(Serialize, Clone)]
pub struct CodeartsAccountView {
    pub id: String,
    pub name: String,
    pub ak_masked: String,
    pub group_id: String,
    pub note: String,
    pub has_credential: bool,
    pub credits_balance: Option<f64>,
    pub credits_fetched_at: Option<String>,
    pub credits_expire_at: Option<i64>,
    pub auto_checkin: bool,
    pub added_at: i64,
    /// OAuth 凭据永久失效，需重新登录（6h 兜底刷新落库）
    pub needs_relogin: bool,
    /// 需重登原因（静态描述，不含凭证）
    pub relogin_reason: String,
    /// 凭证来源："manual"=手工 AK/SK / "oauth"=华为云 OAuth 登录（空串按 manual 展示）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub credential_source: String,
    /// 凭据到期时间戳（秒，0=未知/手动 AK/SK 长期有效；前端格式化展示续期状态）
    pub cred_expires_at: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

fn view_of(
    a: &CodeartsAccount,
    has_credential: bool,
    cred_expires_at: i64,
    tags: Vec<String>,
) -> CodeartsAccountView {
    CodeartsAccountView {
        id: a.id.clone(),
        name: a.name.clone(),
        ak_masked: a.ak_masked.clone(),
        group_id: a.group_id.clone(),
        note: a.note.clone(),
        has_credential,
        credits_balance: a.credits_balance,
        credits_fetched_at: a.credits_fetched_at.clone(),
        credits_expire_at: a.credits_expire_at,
        auto_checkin: a.auto_checkin,
        added_at: a.added_at,
        needs_relogin: a.needs_relogin,
        relogin_reason: a.relogin_reason.clone(),
        credential_source: a.credential_source.clone(),
        cred_expires_at,
        tags,
    }
}

/// 账号列表（脱敏；只回凭证存在徽标，AK/SK 零明文出 Rust）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_accounts_list(state: State<AppState>) -> Vec<CodeartsAccountView> {
    let accounts = load_pool(&state);
    let tokens = crate::store::docs::codearts_token_store_load(&crate::store::db(&state.data_dir));
    let tag_map = crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));
    accounts
        .iter()
        .map(|a| {
            // 零明文红线：DB 占位行 ak/sk 恒空，明文只在 vault；
            // 以非敏感 credential_source 徽标判断凭证存在（save_token 落 "vault"）。
            let row = tokens.get("tokens").and_then(|t| t.get(&a.id));
            let has_credential = row
                .and_then(|r| r.get("credential_source"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.is_empty());
            // 到期时间展示（issue #236）：续期链路 save_token 会把新 expires_at
            // 写进 token store 占位行（非敏感），而池表 cred_expires_at 只在
            // 登录/导入时写一次——续期后池值永远滞后。优先取 token store 值
            // （续期后即时更新），无占位行/未写该键时回退池值（老数据兼容）。
            let cred_expires_at = row
                .and_then(|r| r.get("expires_at"))
                .and_then(serde_json::Value::as_i64)
                .filter(|v| *v > 0)
                .unwrap_or(a.cred_expires_at);
            view_of(a, has_credential, cred_expires_at, tag_map.get(&a.id).cloned().unwrap_or_default())
        })
        .collect()
}

/// AK/SK 手工入池（幂等：同凭据稳定同 id，重复导入只更新掩码/名称）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_account_import_ak_sk(
    app: AppHandle,
    state: State<AppState>,
    name: Option<String>,
    ak: String,
    sk: String,
    group_id: Option<String>,
) -> Result<CodeartsAccountView, String> {
    let ak = ak.trim().to_string();
    let sk = sk.trim().to_string();
    if ak.is_empty() || sk.is_empty() {
        return Err("AK 与 SK 均不能为空".into());
    }
    let id = account_id_of(&ak, &sk);
    let masked = mask_ak(&ak);
    // 先写凭证（vault 失败不落库）；成功后再入池，避免半写入
    codearts_common::save_token(&state.data_dir, &id, &CodeartsCreds::new(ak, sk))?;
    let provided_name = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let display_name = provided_name.clone().unwrap_or_else(|| format!("CodeArts {}", &masked.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>()));
    with_pool_mut(&state, |pool| {
        if let Some(existing) = pool.iter_mut().find(|a| a.id == id) {
            // 幂等重录：未显式提供名称时保留用户既有名称（默认名仅用于新账号，
            // 否则同凭据重录会把 codearts_account_save 设置的名称静默重置）
            if let Some(n) = provided_name.as_deref() {
                existing.name = n.to_string();
            }
            existing.ak_masked = masked.clone();
            existing.has_credential = true;
            existing.credential_source = "manual".into();
            existing.cred_expires_at = 0;
            // 手工重录 AK/SK 视为用户主动修复凭证：清除需重登徽标
            existing.needs_relogin = false;
            existing.relogin_reason = String::new();
            if let Some(g) = group_id.as_deref() {
                existing.group_id = g.to_string();
            }
        } else {
            pool.push(CodeartsAccount {
                id: id.clone(),
                name: display_name.clone(),
                ak_masked: masked.clone(),
                group_id: group_id.clone().unwrap_or_default(),
                has_credential: true,
                credential_source: "manual".into(),
                added_at: chrono::Utc::now().timestamp(),
                ..Default::default()
            });
        }
        Ok(())
    })?;
    // 账号变更联动网关池热重载（服务未运行时 no-op）
    let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    crate::commands::api_server::reload_pools_if_running(&state, rt.inner());
    Ok(CodeartsAccountView {
        id,
        name: display_name,
        ak_masked: masked,
        group_id: group_id.unwrap_or_default(),
        note: String::new(),
        has_credential: true,
        credits_balance: None,
        credits_fetched_at: None,
        credits_expire_at: None,
        auto_checkin: true,
        added_at: chrono::Utc::now().timestamp(),
        needs_relogin: false,
        relogin_reason: String::new(),
        credential_source: "manual".into(),
        cred_expires_at: 0,
        tags: Vec::new(),
    })
}

/// 改名 / 备注 / 分组（仅更新传入的 Some 字段；name/note 传 null 表示不改）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_account_save(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    name: Option<String>,
    note: Option<String>,
    group_id: Option<String>,
) -> Result<(), String> {
    with_pool_mut(&state, |pool| {
        let a = pool.iter_mut().find(|a| a.id == id).ok_or("账号不存在")?;
        if let Some(n) = name {
            if !n.trim().is_empty() {
                a.name = n;
            }
        }
        if let Some(n) = note {
            a.note = n;
        }
        if let Some(g) = group_id {
            a.group_id = g;
        }
        Ok(())
    })?;
    // 账号变更联动网关池热重载（服务未运行时 no-op）
    let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    crate::commands::api_server::reload_pools_if_running(&state, rt.inner());
    Ok(())
}

// ── 导入 / 导出 ─────────────────────────────────────────────────────────────

/// 导出载荷里的单条账号（含 vault 明文凭据，仅用于本地备份/迁移）。
#[derive(Serialize)]
struct ExportEntry {
    id: String,
    name: String,
    ak: String,
    sk: String,
    security_token: String,
    expires_at: i64,
    refresh_token: String,
    code_verifier: String,
    dpop_key_pem: String,
    credential_source: String,
    group_id: String,
    note: String,
    auto_checkin: bool,
    added_at: i64,
    credits_balance: Option<f64>,
    credits_expire_at: Option<i64>,
    needs_relogin: bool,
}

/// 导出全部 CodeArts 账号（含明文 AK/SK 与 OAuth 续期材料）。
///
/// 这是本模块唯一回明文的命令：不含明文则备份无法迁移（OAuth 账号每次登录换新
/// AK/SK，无法靠「重新授权」恢复同一条池记录）。前端必须先经二次确认才调用。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_accounts_export(
    state: State<AppState>,
    ids: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let accounts = load_pool(&state);
    let defs = crate::commands::shared_groups::defs_load(&state);
    let selected: Option<std::collections::HashSet<String>> = ids.map(|list| list.into_iter().collect());
    let entries: Vec<ExportEntry> = accounts
        .iter()
        .filter(|a| selected.as_ref().map_or(true, |set| set.contains(&a.id)))
        .map(|a| {
            // 生效凭证：vault 优先，legacy DB 明文兜底；均不可用则整体留空——
            // 导入侧对无凭据条目按「无凭据」跳过（不产生「有账号无凭据」半成品），
            // 该账号需在导出侧 vault 可用后重新导出，或在导入端重新 OAuth 登录
            let c = codearts_common::effective_creds(&state.data_dir, &a.id).unwrap_or_default();
            ExportEntry {
                id: a.id.clone(),
                name: a.name.clone(),
                ak: c.ak,
                sk: c.sk,
                security_token: c.security_token,
                expires_at: c.expires_at,
                refresh_token: c.refresh_token,
                code_verifier: c.code_verifier,
                dpop_key_pem: c.dpop_key_pem,
                credential_source: c.credential_source,
                group_id: a.group_id.clone(),
                note: a.note.clone(),
                auto_checkin: a.auto_checkin,
                added_at: a.added_at,
                credits_balance: a.credits_balance,
                credits_expire_at: a.credits_expire_at,
                needs_relogin: a.needs_relogin,
            }
        })
        .collect();
    // 只导出被引用到的分组定义（避免把其他池的空分组带进备份文件）
    let used: HashSet<&str> = entries
        .iter()
        .map(|e| e.group_id.as_str())
        .filter(|g| !g.is_empty())
        .collect();
    let groups: Vec<serde_json::Value> = defs
        .iter()
        .filter(|g| used.contains(g.id.as_str()))
        .map(|g| {
            serde_json::json!({ "id": g.id, "name": g.name, "color": g.color, "order": g.order })
        })
        .collect();
    Ok(serde_json::json!({
        "app": "codearts",
        "exportedAt": crate::fs_utils::now_iso(),
        "appVersion": env!("CARGO_PKG_VERSION"),
        "accountCount": entries.len(),
        "accounts": entries,
        "groups": groups,
    }))
}

/// 导入文件里的单条账号（解析后的中间态）。
struct ParsedEntry {
    index: usize,
    id: String,
    name: String,
    ak_masked: String,
    creds: CodeartsCreds,
    group_id: Option<String>,
    note: String,
    auto_checkin: bool,
    added_at: i64,
    credits_balance: Option<f64>,
    credits_expire_at: Option<i64>,
}

fn pick_str(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(*k))
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 解析导入内容：兼容 `{accounts:[...], groups:[...]}` 与裸数组两种格式。
/// 返回 (账号列表, 分组定义列表)。
fn parse_import(content: &str) -> Result<(Vec<ParsedEntry>, Vec<serde_json::Value>), String> {
    let root: serde_json::Value =
        serde_json::from_str(content).map_err(|e| format!("文件不是合法 JSON：{e}"))?;
    let (arr, groups) = match &root {
        serde_json::Value::Array(a) => (a.clone(), Vec::new()),
        serde_json::Value::Object(o) => {
            let arr = o
                .get("accounts")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .ok_or("文件中缺少 accounts 数组")?;
            let groups = o
                .get("groups")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            (arr, groups)
        }
        _ => return Err("不支持的文件结构（需为对象或数组）".into()),
    };
    let mut out = Vec::new();
    for (index, entry) in arr.iter().enumerate() {
        let ak = pick_str(entry, &["ak", "accessKey", "access_key", "AK"]).unwrap_or_default();
        let sk = pick_str(entry, &["sk", "secretKey", "secret_key", "SK"]).unwrap_or_default();
        let file_id = pick_str(entry, &["id"]);
        // OAuth 账号 id 由上游 user_id 派生（ca-o-*），不能从 AK/SK 重算（每次登录都变），
        // 因此优先沿用文件内 id；AK/SK 账号才按 account_id_of 派生（天然幂等）。
        let id = match (&file_id, ak.is_empty() || sk.is_empty()) {
            (Some(fid), false) if fid.starts_with("ca-o-") => fid.clone(),
            (_, false) => account_id_of(&ak, &sk),
            (Some(fid), true) if fid.starts_with("ca-") => fid.clone(),
            _ => continue, // 无可用 id 且无凭据：跳过（由调用方计入跳过数）
        };
        let creds = CodeartsCreds {
            ak: ak.clone(),
            sk,
            security_token: pick_str(entry, &["securityToken", "security_token"]).unwrap_or_default(),
            expires_at: entry
                .get("expiresAt")
                .or_else(|| entry.get("expires_at"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
            refresh_token: pick_str(entry, &["refreshToken", "refresh_token"]).unwrap_or_default(),
            code_verifier: pick_str(entry, &["codeVerifier", "code_verifier"]).unwrap_or_default(),
            dpop_key_pem: pick_str(entry, &["dpopKeyPem", "dpop_key_pem"]).unwrap_or_default(),
            credential_source: pick_str(entry, &["credentialSource", "credential_source"])
                .unwrap_or_else(|| if ak.is_empty() { String::new() } else { "manual".into() }),
        };
        out.push(ParsedEntry {
            index,
            id,
            name: pick_str(entry, &["name"]).unwrap_or_default(),
            ak_masked: if ak.is_empty() { String::new() } else { mask_ak(&ak) },
            creds,
            group_id: pick_str(entry, &["groupId", "group_id"]),
            note: pick_str(entry, &["note"]).unwrap_or_default(),
            auto_checkin: entry
                .get("autoCheckin")
                .or_else(|| entry.get("auto_checkin"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            added_at: entry
                .get("addedAt")
                .or_else(|| entry.get("added_at"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
            credits_balance: entry
                .get("creditsBalance")
                .or_else(|| entry.get("credits_balance"))
                .and_then(serde_json::Value::as_f64),
            credits_expire_at: entry
                .get("creditsExpireAt")
                .or_else(|| entry.get("credits_expire_at"))
                .and_then(serde_json::Value::as_i64),
        });
    }
    Ok((out, groups))
}

#[derive(Serialize)]
pub struct CodeartsImportPreviewAccount {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub ak_masked: String,
    pub credential_source: String,
    /// 文件中该账号是否带可恢复的凭据（AK/SK 或 OAuth 续期材料）
    pub has_credential: bool,
    pub group_id: Option<String>,
    /// 账号已在池中（默认不勾选）
    pub exists: bool,
}

#[derive(Serialize)]
pub struct CodeartsImportPreview {
    pub total: usize,
    pub accounts: Vec<CodeartsImportPreviewAccount>,
    pub new_groups: Vec<serde_json::Value>,
}

/// 导入预览：解析文件并标注每条账号是否已存在、将新增哪些分组。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_accounts_import_preview(
    state: State<AppState>,
    content: String,
) -> Result<CodeartsImportPreview, String> {
    let (parsed, groups) = parse_import(&content)?;
    let existing: HashSet<String> = load_pool(&state).into_iter().map(|a| a.id).collect();
    let known_groups: HashSet<String> = crate::commands::shared_groups::defs_load(&state)
        .into_iter()
        .map(|g| g.id)
        .collect();
    let accounts = parsed
        .iter()
        .map(|e| CodeartsImportPreviewAccount {
            index: e.index,
            id: e.id.clone(),
            name: e.name.clone(),
            ak_masked: e.ak_masked.clone(),
            credential_source: e.creds.credential_source.clone(),
            has_credential: !e.creds.ak.is_empty() && !e.creds.sk.is_empty(),
            group_id: e.group_id.clone(),
            exists: existing.contains(&e.id),
        })
        .collect();
    let new_groups = groups
        .iter()
        .filter_map(|g| {
            let id = pick_str(g, &["id"])?;
            if known_groups.contains(&id) {
                return None;
            }
            Some(serde_json::json!({
                "id": id,
                "name": pick_str(g, &["name"]).unwrap_or_else(|| "导入分组".into()),
                "color": pick_str(g, &["color"]).unwrap_or_else(|| "#6366f1".into()),
                "order": g.get("order").and_then(serde_json::Value::as_i64).unwrap_or(0),
            }))
        })
        .collect();
    Ok(CodeartsImportPreview { total: parsed.len(), accounts, new_groups })
}

#[derive(Serialize)]
pub struct CodeartsImportReport {
    pub total: usize,
    pub added: usize,
    pub skipped: usize,
    pub skipped_names: Vec<String>,
    pub groups_added: usize,
}

/// 导入账号：按 id 去重（AK/SK 账号 id 由凭据派生，天然幂等），
/// 分组按 id 合并（保留文件中 id，保证本机分组绑定不丢）。
/// `only`：仅导入指定下标的账号（下标为文件中 accounts 数组顺序）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_accounts_import(
    app: AppHandle,
    state: State<AppState>,
    content: String,
    only: Option<Vec<usize>>,
) -> Result<CodeartsImportReport, String> {
    let (parsed, groups) = parse_import(&content)?;
    let selected: Vec<&ParsedEntry> = match &only {
        Some(idx) => parsed.iter().filter(|e| idx.contains(&e.index)).collect(),
        None => parsed.iter().collect(),
    };
    let mut report = CodeartsImportReport {
        total: selected.len(),
        added: 0,
        skipped: 0,
        skipped_names: Vec::new(),
        groups_added: 0,
    };

    // 锁序：池锁 → defs 锁（与 shared_groups::delete_inner 一致，防死锁）。
    // 整段持锁：分组合并与账号入池必须原子，否则并发导入/删除会互相覆盖。
    let _pool_guard = state.codearts_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = super::common::load_pool_checked(&state)?;

    let group_ids: HashSet<String>;
    {
        let _defs_guard = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut defs = crate::commands::shared_groups::defs_load(&state);
        let known: HashSet<String> = defs.iter().map(|g| g.id.clone()).collect();
        for g in &groups {
            let Some(gid) = pick_str(g, &["id"]) else { continue };
            if known.contains(&gid) {
                continue;
            }
            defs.push(crate::models::Group {
                id: gid,
                name: pick_str(g, &["name"]).unwrap_or_else(|| "导入分组".into()),
                color: pick_str(g, &["color"]).unwrap_or_else(|| "#6366f1".into()),
                order: g.get("order").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32,
            });
            report.groups_added += 1;
        }
        if report.groups_added > 0 {
            crate::store::docs::group_defs_save(&crate::store::db(&state.data_dir), &defs)?;
        }
        // 合并后的有效分组集合（含原有与本次新增），供账号 group_id 校验
        group_ids = defs.iter().map(|g| g.id.clone()).collect();
    }

    let mut known: HashSet<String> = pool.iter().map(|a| a.id.clone()).collect();
    // 凭据先落 vault（失败即整账号跳过，绝不产生「有账号无凭据」的半成品）
    let mut pending: Vec<CodeartsAccount> = Vec::new();
    for e in selected {
        if known.contains(&e.id) {
            report.skipped += 1;
            report.skipped_names.push(if e.name.is_empty() {
                e.id.clone()
            } else {
                e.name.clone()
            });
            continue;
        }
        if !e.creds.is_valid() {
            report.skipped += 1;
            report.skipped_names.push(format!("{}（无凭据）", e.name));
            continue;
        }
        // 单账号失败只跳过该账号（已写入的 vault 记录脱离池可被下次导入复用），
        // 不因一条坏数据中断整份文件
        if let Err(err) = codearts_common::save_token(&state.data_dir, &e.id, &e.creds) {
            report.skipped += 1;
            report.skipped_names.push(format!("{}（写入失败：{err}）", e.name));
            continue;
        }
        known.insert(e.id.clone());
        pending.push(CodeartsAccount {
            id: e.id.clone(),
            name: if e.name.is_empty() {
                format!("CodeArts {}", &e.ak_masked.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>())
            } else {
                e.name.clone()
            },
            ak_masked: e.ak_masked.clone(),
            // 目标分组必须存在（原有或本次合并的），否则回落未分组
            group_id: e
                .group_id
                .clone()
                .filter(|g| group_ids.contains(g))
                .unwrap_or_default(),
            note: e.note.clone(),
            has_credential: true,
            // 导入来源沿用凭据记录的 credential_source（OAuth 导出文件回灌保 OAuth 身份）
            credential_source: e.creds.credential_source.clone(),
            cred_expires_at: e.creds.expires_at,
            credits_balance: e.credits_balance,
            credits_fetched_at: None,
            credits_expire_at: e.credits_expire_at,
            auto_checkin: e.auto_checkin,
            added_at: if e.added_at > 0 { e.added_at } else { chrono::Utc::now().timestamp() },
            needs_relogin: false,
            relogin_reason: String::new(),
        });
        report.added += 1;
    }
    if !pending.is_empty() {
        pool.extend(pending);
        super::common::save_pool(&state, &pool)?;
    }
    drop(_pool_guard);
    if report.added > 0 || report.groups_added > 0 {
        let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
        crate::commands::api_server::reload_pools_if_running(&state, rt.inner());
    }
    Ok(report)
}

/// 手动触发一轮全池凭证续期（issue #236）：立即执行 codearts-refresh 同款
/// 逻辑（7h 惰性窗口内才真正换新），跨进程锁与调度 tick 互斥防 refresh_token
/// 争抢；锁被占（调度器同刻在跑）幂等返回 skipped 不报错。同步语义（前端按钮
/// disabled 等结果），但阻塞段跑 spawn_blocking 线程池——续期逐账号走网络
///（通常数秒），同步命令跑主线程会冻结整个窗口（对齐 codearts_credits_fetch）。
#[tauri::command(rename_all = "snake_case")]
pub async fn codearts_credentials_refresh(
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::tasks::codearts_refresh::run_task(&st)
    })
    .await
    .map_err(|e| format!("凭证续期任务失败: {e}"))?
}

/// 移除账号（同步清 token store / vault / 标签绑定）。
#[tauri::command(rename_all = "snake_case")]
pub fn codearts_account_remove(app: AppHandle, state: State<AppState>, id: String) -> Result<(), String> {
    with_pool_mut(&state, |pool| {
        let before = pool.len();
        pool.retain(|a| a.id != id);
        if pool.len() == before {
            return Err("账号不存在".into());
        }
        Ok(())
    })?;
    // 池已移除后再清凭证（失败也要让账号从池消失，记日志即可）
    if let Err(e) = codearts_common::remove_token(&state.data_dir, &id) {
        crate::fs_utils::app_log(&state.data_dir, &format!("CodeArts 移除凭证失败: {e}"));
    }
    // 共享标签绑定清理（对齐 Trae/Qoder/WB 删除路径）：防孤儿行污染标签计数与
    // 组/标签展开（tags_list 孤儿自愈兜底前先主动清）；失败不阻断删除
    if let Err(e) = crate::store::docs::account_tags_remove_account(&crate::store::db(&state.data_dir), &id) {
        crate::fs_utils::app_log(&state.data_dir, &format!("CodeArts 账号 {id} 标签绑定清理失败: {e}"));
    }
    crate::api_server::org_index::invalidate(&state.data_dir);
    // 账号变更联动网关池热重载（服务未运行时 no-op）
    let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    crate::commands::api_server::reload_pools_if_running(&state, rt.inner());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_object_payload_with_groups() {
        let content = r##"{
            "accounts": [
                {"id": "ca-abcdef123456", "name": "主账号", "ak": "AKIAEXAMPLE", "sk": "secret",
                 "groupId": "g-1", "note": "备注", "autoCheckin": false, "addedAt": 1700000000,
                 "creditsBalance": 12.5, "creditsExpireAt": 1800000000}
            ],
            "groups": [{"id": "g-1", "name": "工作", "color": "#22c55e", "order": 1}]
        }"##;
        let (accounts, groups) = parse_import(content).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(groups.len(), 1);
        let a = &accounts[0];
        // AK/SK 账号 id 由凭据派生（幂等），不沿用文件 id
        assert_eq!(a.id, account_id_of("AKIAEXAMPLE", "secret"));
        assert_eq!(a.group_id.as_deref(), Some("g-1"));
        assert!(!a.auto_checkin);
        assert_eq!(a.credits_balance, Some(12.5));
        assert_eq!(a.credits_expire_at, Some(1_800_000_000));
        assert_eq!(a.creds.credential_source, "manual");
    }

    #[test]
    fn parse_keeps_oauth_file_id() {
        // OAuth 账号每次登录换新 AK/SK，必须沿用文件 id 才能命中同一池记录
        let content = r#"[{"id": "ca-o-123456789abc", "name": "OAuth",
            "ak": "TEMP", "sk": "TEMPSECRET", "credentialSource": "oauth",
            "securityToken": "st", "refreshToken": "rt"}]"#;
        let (accounts, groups) = parse_import(content).unwrap();
        assert!(groups.is_empty());
        assert_eq!(accounts[0].id, "ca-o-123456789abc");
        assert!(accounts[0].creds.is_oauth());
        assert_eq!(accounts[0].creds.refresh_token, "rt");
    }

    #[test]
    fn parse_accepts_snake_case_keys() {
        let content = r#"[{"access_key": "AK", "secret_key": "SK", "group_id": "g-2",
            "auto_checkin": false, "credits_balance": 3.0}]"#;
        let (accounts, _) = parse_import(content).unwrap();
        assert_eq!(accounts[0].group_id.as_deref(), Some("g-2"));
        assert!(!accounts[0].auto_checkin);
        assert_eq!(accounts[0].credits_balance, Some(3.0));
    }

    #[test]
    fn parse_skips_entries_without_id_or_creds() {
        let content = r#"[{"name": "无凭据无 id"}, {"id": "other-1", "name": "前缀不符"}]"#;
        let (accounts, _) = parse_import(content).unwrap();
        assert!(accounts.is_empty());
    }

    #[test]
    fn parse_rejects_invalid_json_and_shape() {
        assert!(parse_import("not json").is_err());
        assert!(parse_import(r#"{"foo": 1}"#).is_err());
        assert!(parse_import("123").is_err());
    }
}
