//! DuMate 网页 Cookie 账号域：非敏感账号文档 + 独立 vault 命名空间。

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const POOL_KEY: &str = "dumate_pool";
pub const VAULT_NS: &str = "dumate";
const MAX_COOKIE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DuMateAccount {
    pub id: String,
    pub name: String,
    pub cookie_masked: String,
    #[serde(default)]
    pub group_id: String,
    #[serde(default)]
    pub note: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub has_credential: bool,
    #[serde(default)]
    pub added_at: i64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PoolDoc {
    #[serde(default)]
    accounts: Vec<DuMateAccount>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DuMateAccountView {
    pub id: String,
    pub name: String,
    pub cookie_masked: String,
    pub group_id: String,
    pub note: String,
    pub enabled: bool,
    pub has_credential: bool,
    pub added_at: i64,
}

impl From<DuMateAccount> for DuMateAccountView {
    fn from(a: DuMateAccount) -> Self {
        Self {
            id: a.id,
            name: a.name,
            cookie_masked: a.cookie_masked,
            group_id: a.group_id,
            note: a.note,
            enabled: a.enabled,
            has_credential: a.has_credential,
            added_at: a.added_at,
        }
    }
}

/// 只接受单行完整 Cookie；去掉可选前缀和外层空白，其余正文原样保留。
pub fn validate_cookie(input: &str) -> Result<String, String> {
    if input.len() > MAX_COOKIE_BYTES {
        return Err("Cookie 过长".into());
    }
    if input.chars().any(char::is_control) {
        return Err("Cookie 必须是单行文本，不能包含控制字符".into());
    }
    let body = input.trim();
    let body = body
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("cookie:"))
        .map(|_| body[7..].trim())
        .unwrap_or(body);
    if body.len() > MAX_COOKIE_BYTES || body.chars().any(char::is_control) {
        return Err("Cookie 必须是单行文本，不能包含控制字符".into());
    }
    if body.is_empty() {
        return Err("Cookie 不能为空".into());
    }
    let mut bduss = None;
    for part in body.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("BDUSS") {
            if bduss.is_some() {
                return Err("Cookie 包含重复 BDUSS".into());
            }
            if value.trim().is_empty() {
                return Err("Cookie 的 BDUSS 不能为空".into());
            }
            bduss = Some(value.trim().to_string());
        }
    }
    if bduss.is_none() {
        return Err("Cookie 缺少 BDUSS".into());
    }
    Ok(body.to_string())
}

pub fn bduss_of(cookie: &str) -> Option<&str> {
    cookie
        .split(';')
        .filter_map(|p| p.split_once('='))
        .find_map(|(k, v)| k.trim().eq_ignore_ascii_case("BDUSS").then_some(v.trim()))
        .filter(|v| !v.is_empty())
}

pub fn account_id(cookie: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(bduss_of(cookie).unwrap_or(cookie).as_bytes());
    format!("dm-{}", &hex(&hash.finalize())[..12])
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn mask_cookie(cookie: &str) -> String {
    let Some(bduss) = bduss_of(cookie) else {
        return "已保存".into();
    };
    let chars: Vec<char> = bduss.chars().collect();
    if chars.len() <= 8 {
        return "BDUSS=****".into();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("BDUSS={head}****{tail}")
}

pub fn save_cookie(data_dir: &Path, id: &str, cookie: &str) -> Result<(), String> {
    let cookie = validate_cookie(cookie)?;
    crate::vault::ns_set(data_dir, VAULT_NS, id, &serde_json::json!(cookie))
}

pub fn load_cookie(data_dir: &Path, id: &str) -> Option<String> {
    crate::vault::ns_get(data_dir, VAULT_NS, id)
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|c| validate_cookie(c).is_ok())
}

pub fn remove_cookie(data_dir: &Path, id: &str) -> Result<(), String> {
    crate::vault::ns_remove_checked(data_dir, VAULT_NS, id)
}

pub fn load_pool(data_dir: &Path) -> Result<Vec<DuMateAccount>, String> {
    load_pool_doc(data_dir).map(|d| d.accounts)
}

fn load_pool_doc(data_dir: &Path) -> Result<PoolDoc, String> {
    let raw = crate::store::db(data_dir).kv_get_raw_checked(POOL_KEY)?;
    match raw {
        None => Ok(PoolDoc::default()),
        Some(raw) if raw.trim().is_empty() => Ok(PoolDoc::default()),
        Some(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("DuMate 账号文档损坏，拒绝覆盖（{e}）；请先备份修复")),
    }
}

pub fn save_pool(data_dir: &Path, accounts: &[DuMateAccount]) -> Result<(), String> {
    crate::store::db(data_dir).kv_set(
        POOL_KEY,
        &PoolDoc {
            accounts: accounts.to_vec(),
        },
    )
}

pub fn load_usable_accounts(data_dir: &Path) -> Vec<DuMateAccount> {
    let Ok(mut pool) = load_pool(data_dir) else {
        return Vec::new();
    };
    pool.retain_mut(|a| {
        a.has_credential = load_cookie(data_dir, &a.id).is_some();
        a.has_credential
    });
    pool
}

pub fn has_usable_accounts(data_dir: &Path) -> bool {
    load_usable_accounts(data_dir).iter().any(|a| a.enabled)
}

pub fn account_ids(data_dir: &Path) -> HashSet<String> {
    load_pool(data_dir)
        .map(|pool| pool.into_iter().map(|a| a.id).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: &str = "BDUSS=synthetic-bduss-value; STOKEN=synthetic-stoken";

    #[test]
    fn cookie_validation_preserves_payload_and_rejects_bad_shapes() {
        assert_eq!(
            validate_cookie(" Cookie: BDUSS=fake-value; STOKEN=x ").unwrap(),
            "BDUSS=fake-value; STOKEN=x"
        );
        assert!(validate_cookie("BDUSS=x\r\nInjected: y").is_err());
        assert!(validate_cookie("STOKEN=x").is_err());
        assert!(validate_cookie("BDUSS=; STOKEN=x").is_err());
        assert!(validate_cookie("BDUSS=x; bduss=y").is_err());
        assert!(validate_cookie("BDUSS=x\0y").is_err());
    }

    #[test]
    fn ids_are_stable_and_views_never_contain_cookie() {
        let a = account_id(FAKE);
        assert!(a.starts_with("dm-"));
        assert_eq!(a, account_id("BDUSS=synthetic-bduss-value; STOKEN=rotated"));
        assert_ne!(a, account_id("BDUSS=another-fake"));
        let masked = mask_cookie(FAKE);
        assert!(!masked.contains("synthetic-bduss-value"));
        assert!(!masked.contains("synthetic-stoken"));
        let view = DuMateAccountView::from(DuMateAccount {
            id: a,
            name: "test".into(),
            cookie_masked: masked,
            ..Default::default()
        });
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("synthetic-bduss-value"));
        assert!(!json.contains("synthetic-stoken"));
    }
}
