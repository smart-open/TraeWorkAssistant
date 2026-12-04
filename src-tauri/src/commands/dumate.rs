//! DuMate 手工 Cookie 账号命令：明文只进独立 vault，列表只回非敏感快照。

use tauri::{AppHandle, Manager, State};

use crate::state::AppState;
use crate::tasks::dumate_common::{self, DuMateAccount, DuMateAccountView};

/// 显式校验命令：不保存 Cookie，只调用 token/get。
#[tauri::command]
pub async fn dumate_validate_cookie(cookie: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::api_server::dumate_route::validate_credential(&cookie)
    })
    .await
    .map_err(|e| format!("DuMate 凭证校验任务失败: {e}"))?
}

fn reconcile(state: &AppState, accounts: &mut [DuMateAccount]) {
    for a in accounts {
        a.has_credential = dumate_common::load_cookie(&state.data_dir, &a.id).is_some();
        if !a.has_credential {
            a.cookie_masked = "未保存".into();
        }
    }
}

fn refresh_runtime(app: &AppHandle, state: &AppState, invalidated: Option<&str>) {
    let runtime =
        app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    {
        let guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.as_ref() {
            if let Some(id) = invalidated {
                rt.shared.dumate_tokens.invalidate(id);
            }
        }
    }
    crate::commands::api_server::reload_pools_if_running(state, &runtime);
}

/// 脱敏列表；以 vault 实际可读性为准，不导出明文。
#[tauri::command]
pub fn dumate_accounts_list(state: State<AppState>) -> Vec<DuMateAccountView> {
    let mut accounts = dumate_common::load_pool(&state.data_dir).unwrap_or_default();
    reconcile(&state, &mut accounts);
    accounts.into_iter().map(DuMateAccountView::from).collect()
}

/// 手工录入/更新：显式验证通过后才写 vault 与账号快照。
#[tauri::command]
pub async fn dumate_account_import_cookie(
    app: AppHandle,
    state: State<'_, AppState>,
    name: Option<String>,
    cookie: String,
    group_id: Option<String>,
    note: Option<String>,
) -> Result<DuMateAccountView, String> {
    let cookie = dumate_common::validate_cookie(&cookie)?;
    let id = dumate_common::account_id(&cookie);
    let runtime_id = id.clone();
    let masked = dumate_common::mask_cookie(&cookie);
    let pool_lock = state.dumate_pool_lock.clone();
    let data_dir = state.data_dir.clone();
    let name = name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        format!(
            "DuMate {}",
            masked
                .chars()
                .rev()
                .take(4)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        )
    });
    let saved = tauri::async_runtime::spawn_blocking(move || {
        crate::api_server::dumate_route::validate_credential(&cookie)?;
        let _guard = pool_lock.lock().unwrap_or_else(|e| e.into_inner());
        dumate_common::save_cookie(&data_dir, &id, &cookie)?;
        let mut accounts = dumate_common::load_pool(&data_dir)?;
        let account = if let Some(a) = accounts.iter_mut().find(|a| a.id == id) {
            a.name = name;
            a.cookie_masked = masked;
            a.has_credential = true;
            if let Some(g) = group_id {
                a.group_id = g;
            }
            if let Some(n) = note {
                a.note = n;
            }
            a.clone()
        } else {
            let a = DuMateAccount {
                id: id.clone(),
                name,
                cookie_masked: masked,
                group_id: group_id.unwrap_or_default(),
                note: note.unwrap_or_default(),
                enabled: true,
                has_credential: true,
                added_at: chrono::Utc::now().timestamp(),
            };
            accounts.push(a.clone());
            a
        };
        dumate_common::save_pool(&data_dir, &accounts)?;
        Ok::<_, String>(account)
    })
    .await
    .map_err(|e| format!("DuMate 账号保存任务失败: {e}"))??;
    refresh_runtime(&app, &state, Some(&runtime_id));
    Ok(DuMateAccountView::from(saved))
}

/// 更新显示名/分组/备注/启停；不接触 Cookie。
#[tauri::command]
pub fn dumate_account_update(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    name: Option<String>,
    group_id: Option<String>,
    note: Option<String>,
    enabled: Option<bool>,
) -> Result<DuMateAccountView, String> {
    let _guard = state
        .dumate_pool_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut accounts = dumate_common::load_pool(&state.data_dir)?;
    let a = accounts
        .iter_mut()
        .find(|a| a.id == id)
        .ok_or_else(|| "DuMate 账号不存在".to_string())?;
    if let Some(v) = name {
        a.name = v;
    }
    if let Some(v) = group_id {
        a.group_id = v;
    }
    if let Some(v) = note {
        a.note = v;
    }
    if let Some(v) = enabled {
        a.enabled = v;
    }
    let saved = a.clone();
    dumate_common::save_pool(&state.data_dir, &accounts)?;
    drop(_guard);
    refresh_runtime(&app, &state, None);
    Ok(DuMateAccountView::from(saved))
}

/// 删除账号与 vault 凭证；vault 删除失败时不删除账号行。
#[tauri::command]
pub fn dumate_account_delete(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let _guard = state
        .dumate_pool_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut accounts = dumate_common::load_pool(&state.data_dir)?;
    if !accounts.iter().any(|a| a.id == id) {
        return Err("DuMate 账号不存在".into());
    }
    dumate_common::remove_cookie(&state.data_dir, &id)?;
    accounts.retain(|a| a.id != id);
    dumate_common::save_pool(&state.data_dir, &accounts)?;
    drop(_guard);
    refresh_runtime(&app, &state, Some(&id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: &str = "BDUSS=synthetic-bduss-value; STOKEN=synthetic-stoken";

    #[test]
    fn views_never_contain_cookie_and_reconcile_vault_truth() {
        let account = DuMateAccount {
            id: dumate_common::account_id(FAKE),
            name: "test".into(),
            cookie_masked: dumate_common::mask_cookie(FAKE),
            group_id: String::new(),
            note: String::new(),
            enabled: true,
            has_credential: false,
            added_at: 0,
        };
        let json = serde_json::to_string(&DuMateAccountView::from(account)).unwrap();
        assert!(!json.contains("synthetic-bduss-value"));
        assert!(!json.contains("synthetic-stoken"));
    }
}
