use serde::Serialize;
use tauri::State;

use crate::fs_utils;
use crate::jwt;
use crate::models::{
    AccountView, AccountsFile, DeviceMap, DeviceEntry, GroupsFile, RawAccount,
    CreditsFile, CreditsDailyFile, CreditsDailySnapshot, CheckinSummary, RemainingCreditsFile, AccountCooldownsFile,
    CreditDetail, CreditPackDetail,
};

use crate::state::AppState;

// ---------------- 双 HTTP Client 设计 ----------------

/// 短请求 Agent：总超时 120s，用于签到/积分查询/Token 刷新等 JSON 请求
/// （项目未启用 ureq 的 proxy-from-env feature，Agent 默认直连，不会被本地代理拦截）
fn short_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(120))
        .max_idle_connections(20)
        .max_idle_connections_per_host(20)
        .build()
}

/// 流式 Agent：无整体超时，读超时 300s（容忍长间隔 token 并防上游挂起），
/// 用于 SSE 流式对话。预留给 Phase 3 OpenAI 兼容 API 使用
#[allow(dead_code)]
fn streaming_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_read(std::time::Duration::from_secs(300))
        .max_idle_connections(20)
        .max_idle_connections_per_host(20)
        .build()
}

/// 按账号 uid 确定性派生字节流（对齐 auto_checkin.py `_seeded_stream`：
/// SHA-256("salt:uid" + 4 字节大端计数器) 级联），保证 Rust 与签到脚本
/// 对同一账号生成完全一致的设备标识。
fn seeded_stream(seed: &str, salt: &str, nbytes: usize) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let prefix = format!("{}:{}", salt, seed).into_bytes();
    let mut out = Vec::with_capacity(nbytes + 32);
    let mut counter: u32 = 0;
    while out.len() < nbytes {
        let mut h = Sha256::new();
        h.update(&prefix);
        h.update(counter.to_be_bytes());
        out.extend_from_slice(&h.finalize());
        counter = counter.wrapping_add(1);
    }
    out.truncate(nbytes);
    out
}

/// 由 uid 派生设备三元组（算法对齐 auto_checkin.py `get_device_for` gen=2）
pub fn derive_device(uid: &str) -> DeviceEntry {
    let device_id: String = seeded_stream(uid, "devid", 15)
        .iter()
        .map(|b| char::from(b'0' + b % 10))
        .collect();
    let session_id: String = seeded_stream(uid, "sess", 32)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    let mut m = seeded_stream(uid, "market", 16);
    m[6] = (m[6] & 0x0F) | 0x40; // UUID v4 版本位
    m[8] = (m[8] & 0x3F) | 0x80; // UUID v4 变体位
    let market_user_id = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7], m[8], m[9], m[10], m[11], m[12], m[13], m[14], m[15]
    );
    DeviceEntry {
        device_id,
        market_user_id: Some(market_user_id),
        session_id: Some(session_id),
    }
}

/// 解析账号设备标识：device_map.json 已有条目（代理捕获/切换流程写入）优先，
/// 否则按 uid 确定性派生（与签到脚本同算法，无需写盘）。
/// 参数为 &AppState（tauri State 经 Deref 自动传入，测试也可直接构造）
pub fn resolve_device(state: &crate::state::AppState, uid: &str) -> DeviceEntry {
    let map: DeviceMap = crate::store::docs::device_map_load(&crate::store::db(&state.data_dir));
    map.get(uid)
        .cloned()
        .unwrap_or_else(|| derive_device(uid))
}

/// 套餐查询 Agent：总超时 60s（原 query_pay_status 用的独立短超时 agent）
pub fn pay_status_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(60))
        .build()
}

/// IDE 查询类 POST 统一入口（积分/套餐等 api.trae.cn 接口）：
/// 挂完整客户端指纹头（对齐 auto_checkin.py `_build_headers`）。
/// 2026-09 实测：重新登录签发的新 JWT 会校验设备指纹，仅带 authorization 会 401；
/// 老账号 JWT 宽容放行，因此此前仅 3 个头的请求部分账号可正常返回。
pub fn ide_query_post(
    agent: &ureq::Agent,
    url: &str,
    jwt: &str,
    dev: &DeviceEntry,
    body: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let auth = if jwt.starts_with("Cloud-IDE-JWT ") {
        jwt.to_string()
    } else {
        format!("Cloud-IDE-JWT {}", jwt.trim())
    };
    let request_id = crate::commands::oauth::random_hex(32);
    let trace_id = format!("00-{}-01", crate::commands::oauth::random_hex(16));
    let mut req = agent
        .post(url)
        .set("accept", "*/*")
        .set("accept-language", "zh-CN")
        .set("authorization", &auth)
        .set("content-type", "application/json")
        .set("user-agent", "VSCode 1.107.1 (TRAE SOLO CN)")
        .set("x-market-client-id", "VSCode 1.107.1")
        .set("x-market-user-id", dev.market_user_id.as_deref().unwrap_or(""))
        .set("x-user-region", "CN")
        .set("x-device-id", &dev.device_id)
        .set("x-lgw-req-sdk-type", "3")
        .set("package-type", "stable_cn")
        .set("x-request-id", &request_id)
        .set("x-lscbd-aid", "787976")
        .set("x-lscbd-platform", "windows")
        .set("app-version", "0.1.45")
        .set("x-tt-trace-id", &trace_id)
        .set("sec-fetch-dest", "empty")
        .set("sec-fetch-mode", "no-cors")
        .set("sec-fetch-site", "none");
    if let Some(sid) = dev.session_id.as_deref() {
        if !sid.is_empty() {
            req = req.set("vscode-sessionid", sid);
        }
    }
    let resp = req.send_json(body).map_err(|e| match e {
        // HTTP 错误：读出响应体附带服务端错误码（区分 token 过期/吊销/风控）
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            format!("API 请求失败: status code {}，响应: {}", code, snippet)
        }
        other => format!("API 请求失败: {}", other),
    })?;
    resp.into_json().map_err(|e| format!("解析响应失败: {}", e))
}

#[tauri::command]
pub fn accounts_list(state: State<AppState>) -> Vec<AccountView> {
    build_account_views(&state)
}

/// 导出账号原始数据，字段名对齐参考 JSON（camelCase），供前端一键导出使用。
/// `ids=None` 导出全部；`ids=Some(...)` 仅导出指定 user_id（空数组导出空账号列表）。
#[tauri::command]
pub fn accounts_export_raw(
    state: State<AppState>,
    ids: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    accounts_export_raw_impl(&state, ids)
}

/// 实现体拆出（与 renew_due_accounts_impl 同模式）：State 解引用后纯 &AppState，
/// 供单测直接构造临时目录调用（ids 过滤回归锁定）。
fn accounts_export_raw_impl(
    state: &AppState,
    ids: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let accounts = crate::vault::load_accounts(&state);
    let groups: GroupsFile = crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
    let device_map: DeviceMap = crate::store::docs::device_map_load(&crate::store::db(&state.data_dir));
    let views = build_account_views(&state);
    let selected: Option<std::collections::HashSet<String>> = ids.map(|list| list.into_iter().collect());
    let include_account = |uid: &str| -> bool {
        selected.as_ref().map_or(true, |set| set.contains(uid))
    };

    let merged: Vec<serde_json::Value> = views
        .iter()
        .filter(|v| include_account(&v.user_id))
        .map(|v| {
            let raw = accounts
                .accounts
                .iter()
                .find(|a| a.user_id.as_deref() == Some(&v.user_id));
            let refresh_token = raw
                .and_then(|a| a.refresh_token.clone())
                .unwrap_or_default();
            let has_rt = !refresh_token.is_empty();
            // 导出必须给完整 JWT：视图 jwt 字段已改为掩码（防下发），此处从原始账号取
            let jwt_full = raw.map(|a| a.jwt.clone()).unwrap_or_default();

            let device_id = device_map
                .get(&v.user_id)
                .map(|d| d.device_id.clone())
                .unwrap_or_default();

            let jwt_source = if has_rt { "session" } else { "manual" };

            serde_json::json!({
                "name": v.name,
                "cloudIdeJwt": jwt_full,
                "deviceId": device_id,
                "jwtExp": v.jwt_exp_timestamp,
                "balance": v.credits,
                "refreshToken": refresh_token,
                "jwtSource": jwt_source,
                "userId": v.user_id,
                "dcId": raw.and_then(|a| a.dc_id.clone()),
                "groupId": v.group_id,
                "addedAt": raw.and_then(|a| a.added_at.clone()),
                "jwtExpHours": v.jwt_exp_hours,
                "checkedToday": v.checked_today,
                "remainingCredits": v.remaining_credits,
                "deviceIdMasked": v.device_id_masked,
                "cooldownType": v.cooldown_type,
                "cooldownUntil": v.cooldown_until,
                "cooldownReason": v.cooldown_reason,
                "hasRefreshToken": v.has_refresh_token,
                "jwtAutoRefresh": v.jwt_auto_refresh,
                "creditsExpireAt": v.credits_expire_at,
                // 共享标签绑定（tag id 数组；导出文件不携带标签定义本身——
                // 标签定义属全局数据，导入方以本机标签体系为准）
                "tags": v.tags,
            })
        })
        .collect();

    // 兜底：视图未覆盖的原始账号（如既无 user_id 又无有效 JWT 的坏行）也导出，保证数据不丢
    let view_uids: std::collections::HashSet<&str> =
        views.iter().map(|v| v.user_id.as_str()).collect();
    let extras: Vec<serde_json::Value> = accounts
        .accounts
        .iter()
        .filter(|a| {
            let uid = a.user_id.as_deref().unwrap_or("");
            include_account(uid) && !view_uids.contains(uid)
        })
        .map(|a| {
            serde_json::json!({
                "name": a.name,
                "cloudIdeJwt": a.jwt,
                "refreshToken": a.refresh_token.clone().unwrap_or_default(),
                "userId": a.user_id,
                "dcId": a.dc_id,
                "addedAt": a.added_at,
            })
        })
        .collect();

    let groups_arr: Vec<serde_json::Value> = groups
        .groups
        .iter()
        .map(|g| {
            serde_json::json!({
                "id": g.id,
                "name": g.name,
                "color": g.color,
                "order": g.order,
            })
        })
        .collect();

    let mut all_accounts = merged;
    all_accounts.extend(extras);

    Ok(serde_json::json!({
        "exportedAt": fs_utils::now_iso(),
        "appVersion": env!("CARGO_PKG_VERSION"),
        "accountCount": all_accounts.len(),
        "accounts": all_accounts,
        "groups": groups_arr,
    }))
}

/// 导入结果报告
#[derive(serde::Serialize)]
pub struct ImportReport {
    /// 文件中的账号总数
    pub total: usize,
    /// 实际新增数量
    pub added: usize,
    /// 跳过（重复）数量
    pub skipped: usize,
    /// 跳过的账号标识（uid 或名称），用于前端提示
    pub skipped_names: Vec<String>,
    /// 新增分组数量
    pub groups_added: usize,
    /// 恢复的标签绑定条数（仅本机已存在的 tag id）
    #[serde(default)]
    pub tags_restored: usize,
    /// 导入文件中本机不存在的 tag id 数量（忽略不自动创建，提示用户）
    #[serde(default)]
    pub tags_ignored: usize,
}

/// 从字段取第一个非空字符串值（兼容导出格式与原始格式两套键名）
fn pick_str(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(*k))
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 导入账号：兼容三种格式 ——
/// 1. 本应用导出格式 `{accounts:[{userId, cloudIdeJwt, refreshToken, dcId, groupId,...}], groups:[...]}`
/// 2. 原始账号池格式 `{accounts:[{name, UserID, jwt, refresh_token?, dc_id?}]}`
/// 3. 裸数组 `[{...}]`
/// 按 uid（user_id 字段或 JWT 解析）去重；分组按 id 合并，不存在则新增。
/// `only`：F-46 按索引导入——仅导入指定下标的账号（下标为文件中 accounts 数组顺序）。
#[tauri::command]
pub fn accounts_import(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    content: String,
    only: Option<Vec<usize>>,
) -> Result<ImportReport, String> {
    // 整函数持 group_defs_lock（对齐 account_move 模板）：分组合并、membership
    // 变更与 groups+group_members 整删全写（groups_save）全程互斥，防与并发分组
    // 增删/移动/导入互相覆盖丢更新。内部标签落库保持 raw account_tags_set 调用——
    // 不得改走 account_tags_set_inner（其内部再取 group_defs_lock，同线程重入
    // 死锁）；raw 调用仅嵌套 docs 层 org_defs_lock，锁序单向
    let _defs_guard = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (accounts_arr, groups_arr) = parse_import_file(&content)?;

    let mut accounts = crate::vault::load_accounts(&state);
    // 严格版（审查修复）：导入后经 groups_save 整删全写回，宽松版读失败折空 Default
    // 会把空基线当导入结果写回清空全部分组——Err 上抛放弃本次导入
    let mut groups: GroupsFile =
        crate::store::docs::groups_load_checked(&crate::store::db(&state.data_dir))?;

    // 已有 uid 集合（user_id 字段 + JWT 解析），与自动发现共用同一去重口径
    let mut known: std::collections::HashSet<String> = build_known_uids(&accounts);

    // 合并分组：按 id 去重，缺失即新增
    let mut groups_added = 0usize;
    let existing_group_ids: std::collections::HashSet<String> =
        groups.groups.iter().map(|g| g.id.clone()).collect();
    for g in &groups_arr {
        let Some(id) = pick_str(g, &["id"]).or_else(|| pick_str(g, &["Id"])) else {
            continue;
        };
        if existing_group_ids.contains(&id) {
            continue;
        }
        groups.groups.push(crate::models::Group {
            id: id.clone(),
            // 按字符截断（字节切片在多字节 UTF-8 边界处会 panic）
            name: pick_str(g, &["name"]).unwrap_or_else(|| {
                format!("分组 {}", id.chars().take(4).collect::<String>())
            }),
            color: pick_str(g, &["color"]).unwrap_or_else(|| "#6366f1".into()),
            order: g.get("order").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        });
        groups_added += 1;
    }
    let group_ids: std::collections::HashSet<String> =
        groups.groups.iter().map(|g| g.id.clone()).collect();

    // F-46：按索引过滤——only 为 None 时导入全部
    let selected: Vec<(usize, &serde_json::Value)> = match &only {
        Some(indexes) => accounts_arr
            .iter()
            .enumerate()
            .filter(|(i, _)| indexes.contains(i))
            .collect(),
        None => accounts_arr.iter().enumerate().collect(),
    };

    let mut report = ImportReport {
        total: selected.len(),
        added: 0,
        skipped: 0,
        skipped_names: Vec::new(),
        groups_added,
        tags_restored: 0,
        tags_ignored: 0,
    };

    // 标签定义循环外一次加载（校验 tag id 存在用；导入过程不修改 tags 表，语义等价）。
    // 注：本读取与下方 account_tags_set 落绑定均在同一 group_defs_lock 锁段内，
    // 等价 tags::account_tags_set_inner 的「持锁校验→落库」——不可改调 inner
    // （std Mutex 不可重入，外层已持同锁会自死锁）。
    let tag_defs = crate::store::docs::tags_load(&crate::store::db(&state.data_dir));
    // 标签绑定暂存：循环内只收集，主体落库成功后统一批量写（见循环后）
    let mut pending_tags: Vec<(String, Vec<String>)> = Vec::new();
    for (_, entry) in selected {
        // 兼容导出格式(userId/cloudIdeJwt/dcId)与原始格式(UserID/jwt/dc_id)
        let user_id = pick_str(entry, &["userId", "UserID", "user_id", "uid"]);
        let jwt = pick_str(entry, &["cloudIdeJwt", "jwt"]).unwrap_or_default();
        // 无 user_id 字段时尝试从 JWT 解析
        let uid = match user_id {
            Some(u) => Some(u),
            None if !jwt.trim().is_empty() => jwt::parse(&jwt).user_id,
            _ => None,
        };
        let Some(uid) = uid else {
            report.skipped += 1;
            report
                .skipped_names
                .push(pick_str(entry, &["name"]).unwrap_or_else(|| "(无 ID)".into()));
            continue;
        };
        if known.contains(&uid) {
            report.skipped += 1;
            report
                .skipped_names
                .push(pick_str(entry, &["name"]).unwrap_or_else(|| uid.clone()));
            continue;
        }
        known.insert(uid.clone());

        let name = pick_str(entry, &["name"]).unwrap_or_else(|| {
            // 按字符取尾部（字节切片在多字节 UTF-8 边界处会 panic）
            let tail: String = uid.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
            format!("导入-…{tail}")
        });
        // 分组映射：仅当目标分组存在（原有或本次导入）才记录
        let group_id = pick_str(entry, &["groupId", "group_id"]).filter(|gid| group_ids.contains(gid));
        if let Some(gid) = &group_id {
            groups.membership.insert(uid.clone(), gid.clone());
        }
        // 标签绑定恢复（P2 需求③）：仅恢复本机已存在的 tag id，未知 id 忽略
        // （不自动创建标签，避免导入方标签体系污染本机；忽略数量记 app_log）。
        // 收集逻辑走 commands::tags 共享函数（原为内联同构实现，三池去重）。
        // 只收集不落库：主体（账号+分组）落库成功后统一批量写（2026-10-12 审查
        // 修复：原循环内写库带 ?，单条失败中断导入且部分绑定已落库成半成品）
        let mut ignored = 0usize;
        crate::commands::tags::collect_import_tags(entry, &uid, &tag_defs, &mut pending_tags, &mut ignored);
        report.tags_ignored += ignored;
        accounts.accounts.push(RawAccount {
            name,
            user_id: Some(uid),
            jwt,
            refresh_token: pick_str(entry, &["refreshToken", "refresh_token"]),
            added_at: Some(fs_utils::now_iso()),
            updated_at: Some(fs_utils::now_iso()),
            dc_id: pick_str(entry, &["dcId", "DcID", "dc_id"]),
            // refresh_token 生命周期字段（F-78 批次 3）：导入账号从零计数
            refresh_token_expires_at: None,
            refresh_token_fails: 0,
            refresh_token_invalid: false,
            auth_saved_at: Some(fs_utils::now_iso()),
        });
        report.added += 1;
    }

    if report.added > 0 || report.groups_added > 0 {
        crate::vault::save_accounts(&state, &mut accounts)?;
        crate::store::docs::groups_save(&crate::store::db(&state.data_dir), &groups)?;
        // 标签绑定延迟批量写（主体已落库）：单条失败聚合进日志不中断导入，
        // tags_restored 只计成功写入；失败绑定重新导入可补齐
        let store = crate::store::db(&state.data_dir);
        let mut tag_fail = 0usize;
        for (tag_uid, valid) in &pending_tags {
            match crate::store::docs::account_tags_set(&store, tag_uid, valid) {
                Ok(()) => report.tags_restored += valid.len(),
                Err(e) => {
                    tag_fail += 1;
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!("导入账号: 标签绑定落库失败 uid={tag_uid}: {e}（重新导入可补齐）"),
                    );
                }
            }
        }
        if tag_fail > 0 {
            fs_utils::app_log(
                &state.data_dir,
                &format!("导入账号: 标签绑定落库失败 {} 条（账号已入池，重新导入可补齐）", tag_fail),
            );
        }
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "导入账号: 新增 {} 跳过 {} 新增分组 {}；标签绑定恢复 {}（未知标签忽略 {}）",
                report.added, report.skipped, report.groups_added, report.tags_restored, report.tags_ignored
            ),
        );
        crate::api_server::org_index::invalidate(&state.data_dir);
        // 凭据变更联动：运行中 API 池热重载（导入账号已在池白名单内时立即生效）
        if report.added > 0 {
            crate::commands::api_server::reload_pools_if_running(&state, &runtime);
        }
    }
    Ok(report)
}

// ── F-46 残余：导入前 JSON 预览 + 按索引导入 ──────────────────────────────

/// 解析导入文件：返回 (账号数组, 分组数组)，兼容三种格式（所有者为返回值，便于按索引过滤）
fn parse_import_file(
    content: &str,
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), String> {
    let root: serde_json::Value =
        serde_json::from_str(content).map_err(|e| format!("JSON 解析失败: {e}"))?;
    let accounts_arr: Vec<serde_json::Value> = match &root {
        serde_json::Value::Array(arr) => arr.clone(),
        serde_json::Value::Object(obj) => obj
            .get("accounts")
            .and_then(|v| v.as_array())
            .ok_or("缺少 accounts 数组：请使用本应用导出的 JSON 文件")?
            .clone(),
        _ => return Err("无法识别的导入格式：需要对象或数组".into()),
    };
    let groups_arr: Vec<serde_json::Value> = root
        .get("groups")
        .and_then(|v| v.as_array())
        .map(|a| a.clone())
        .unwrap_or_default();
    Ok((accounts_arr, groups_arr))
}

/// 账号池已有 uid 集合（user_id 字段 + JWT 解析）
fn build_known_uids(accounts: &AccountsFile) -> std::collections::HashSet<String> {
    accounts
        .accounts
        .iter()
        .flat_map(|a| {
            let mut ids = Vec::new();
            if let Some(uid) = a.user_id.clone().filter(|s| !s.is_empty()) {
                ids.push(uid);
            }
            if !a.jwt.trim().is_empty() {
                if let Some(uid) = jwt::parse(&a.jwt).user_id {
                    ids.push(uid);
                }
            }
            ids
        })
        .collect()
}

/// 预览条目：index 为文件中 accounts 数组下标，供按索引导入回传
/// 注意：项目 DTO 约定为蛇形命名上线（与前端 types.ts 对齐），勿加 camelCase 改名
#[derive(serde::Serialize)]
pub struct ImportPreviewAccount {
    pub index: usize,
    pub user_id: Option<String>,
    /// 展示名：name 字段 > uid > "(无 ID)"
    pub name: String,
    pub has_jwt: bool,
    pub group_id: Option<String>,
    /// uid 已存在于账号池（默认不勾选）
    pub exists: bool,
}

/// 导入预览报告（蛇形命名上线，与前端 types.ts 对齐）
#[derive(serde::Serialize)]
pub struct ImportPreview {
    pub total: usize,
    pub accounts: Vec<ImportPreviewAccount>,
    /// 将新增的分组（不在现有分组中）
    pub new_groups: Vec<crate::models::Group>,
}

/// 导入前预览：解析文件内容，标记每个账号的 uid / 是否已存在，不写盘
#[tauri::command]
pub fn accounts_import_preview(
    state: State<AppState>,
    content: String,
) -> Result<ImportPreview, String> {
    let (accounts_arr, groups_arr) = parse_import_file(&content)?;
    let accounts = crate::vault::load_accounts(&state);
    let known = build_known_uids(&accounts);
    let groups: GroupsFile = crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
    let existing_group_ids: std::collections::HashSet<String> =
        groups.groups.iter().map(|g| g.id.clone()).collect();

    // 待新增分组（与 accounts_import 的合并逻辑口径一致）
    let new_groups: Vec<crate::models::Group> = groups_arr
        .iter()
        .filter_map(|g| {
            let id = pick_str(g, &["id"]).or_else(|| pick_str(g, &["Id"]))?;
            if existing_group_ids.contains(&id) {
                return None;
            }
            Some(crate::models::Group {
                name: pick_str(g, &["name"]).unwrap_or_else(|| {
                    format!("分组 {}", id.chars().take(4).collect::<String>())
                }),
                id,
                color: pick_str(g, &["color"]).unwrap_or_else(|| "#6366f1".into()),
                order: g.get("order").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            })
        })
        .collect();

    let items = accounts_arr
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let user_id = pick_str(entry, &["userId", "UserID", "user_id", "uid"]);
            let jwt = pick_str(entry, &["cloudIdeJwt", "jwt"]).unwrap_or_default();
            let uid = match user_id {
                Some(u) => Some(u),
                None if !jwt.trim().is_empty() => jwt::parse(&jwt).user_id,
                _ => None,
            };
            let exists = uid.as_ref().map(|u| known.contains(u)).unwrap_or(false);
            ImportPreviewAccount {
                index,
                name: pick_str(entry, &["name"])
                    .or_else(|| uid.clone())
                    .unwrap_or_else(|| "(无 ID)".into()),
                user_id: uid,
                has_jwt: !jwt.trim().is_empty(),
                group_id: pick_str(entry, &["groupId", "group_id"]),
                exists,
            }
        })
        .collect();

    Ok(ImportPreview {
        total: accounts_arr.len(),
        accounts: items,
        new_groups,
    })
}

#[tauri::command]
pub fn account_add_manual(
    state: State<AppState>,
    runtime: State<
        '_,
        std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>,
    >,
    name: String,
    jwt: String,
    group_id: Option<String>,
) -> Result<(), String> {
    let info = jwt::parse(&jwt);
    let uid = info.user_id.ok_or("无法从 JWT 解析 UserID，请检查格式")?;
    let mut accounts = crate::vault::load_accounts(&state);
    if accounts
        .accounts
        .iter()
        .any(|a| a.user_id.as_deref() == Some(&uid))
    {
        return Err("该账号已存在".into());
    }
    accounts.accounts.push(RawAccount {
        name: name.clone(),
        user_id: Some(uid.clone()),
        jwt,
        refresh_token: None,
        added_at: Some(fs_utils::now_iso()),
        updated_at: Some(fs_utils::now_iso()),
        dc_id: None,
        refresh_token_expires_at: None,
        refresh_token_fails: 0,
        refresh_token_invalid: false,
        auth_saved_at: Some(fs_utils::now_iso()),
    });
    crate::vault::save_accounts(&state, &mut accounts)?;
    if let Some(g) = group_id {
        // 持 group_defs_lock：membership RMW（load→改→save）与并发分组增删/导入
        // 互斥防丢更新（groups_save 为 groups+group_members 整删全写）；
        // invalidate 在锁 drop 后执行
        let _defs = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
        // 严格版（审查修复）：groups_save 为两表整删全写，宽松版读失败折空 Default
        // 或损坏行丢弃后写回会把分组定义与成员关系整体清空——Err 上抛放弃本次写
        let mut groups: GroupsFile =
            crate::store::docs::groups_load_checked(&crate::store::db(&state.data_dir))?;
        groups.membership.insert(uid, g);
        crate::store::docs::groups_save(&crate::store::db(&state.data_dir), &groups)?;
        drop(_defs);
        // 成员关系变更 → Key 组/标签展开索引失效（与其余全部写路径对齐）
        crate::api_server::org_index::invalidate(&state.data_dir);
    }
    // 新增账号影响池装配 → 运行中热重载（服务未运行时 no-op）
    crate::commands::api_server::reload_pools_if_running(&state, runtime.inner());
    Ok(())
}

#[tauri::command]
pub fn account_delete(
    state: State<AppState>,
    user_id: String,
    delete_profile: bool,
) -> Result<(), String> {
    let mut accounts = crate::vault::load_accounts(&state);
    accounts
        .accounts
        .retain(|a| a.user_id.as_deref() != Some(user_id.as_str()));
    crate::vault::save_accounts(&state, &mut accounts)?;
    // 同步清理 vault 中的凭据记录（失败仅记录日志，不阻断删除）
    crate::vault::remove_secret(&state, &user_id);

    // 设备指纹随账号生命周期删除（移植 docker_main PR #101）：清 device_map 条目
    // 与 per-uid synthetic 身份（issue #110）。孤儿条目会污染 load_or_create_oauth_device
    // 的兜底设备基准（取字典序最小条目），且重新导入同 uid 账号会静默复用已删账号
    // 的旧设备绑定；删除后重新 OAuth 即按轮转规则得到全新设备。
    {
        let store = crate::store::db(&state.data_dir);
        // C3（审查）：整表 load→save 持 DEVICE_MAP_LOCK（叶子锁）——与签到
        // get_device_for / OAuth writeback_oauth_device 写方互斥防丢更新
        let _g = crate::store::docs::DEVICE_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 严格版 fail-closed（2026-12 审查 M-2）：读失败真正跳过「设备指纹清理」
        // 这一步——此前 Err 分支落日志后又宽松回退继续读改写，单行损坏形态下
        // 会基于「部分基线」整表覆写（坏行静默丢弃），与日志宣称的「跳过清理」
        // 相悖。仅跳过本清理块，后续 synthetic 身份/分组/标签/池清理照常执行
        //（账号本体已在上方 vault 步骤删除，提前 return 会残留成员关系）
        match crate::store::docs::device_map_load_checked(&store) {
            Err(_) => {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!(
                        "账号 {user_id} 设备指纹清理前 device_map 读取失败，本次跳过设备条目清理（其余账号条目不受影响，留待人工修复）"
                    ),
                );
            }
            Ok(mut map) => {
                if map.remove(&user_id).is_some() {
                    // 保存失败仅落日志不阻断删除（数据卫生问题，对齐下方标签清理口径；
                    // 孤儿条目影响兜底设备基准，留痕便于人工修复 device_map.json）
                    if let Err(e) = crate::store::docs::device_map_save(&store, &map) {
                        fs_utils::app_log(
                            &state.data_dir,
                            &format!("账号 {user_id} 设备指纹清理失败: {e}"),
                        );
                    }
                }
            }
        }
    }
    // per-uid synthetic 身份同步删除（失败静默：device_map 条目已删后孤儿键
    // 永远不会被反查命中，仅占存储）
    crate::commands::oauth::remove_account_synthetic_device(&state, &user_id);

    // 持 group_defs_lock：membership RMW（load→改→save）与并发分组增删/导入
    // 互斥防丢更新；invalidate 在锁 drop 后执行
    {
        let _defs = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
        // 严格版（审查修复）：读失败/损坏行 Err 上抛放弃成员清理（防空基线整删全写
        // 清空全部分组），Err 中断账号删除流程——账号本体已删但分组绑定保留为
        // 孤儿绑定（良性：重新导入同 uid 会被覆盖，删除可重试）
        let mut groups: GroupsFile =
            crate::store::docs::groups_load_checked(&crate::store::db(&state.data_dir))?;
        groups.membership.remove(&user_id);
        crate::store::docs::groups_save(&crate::store::db(&state.data_dir), &groups)?;
    }

    // 共享标签绑定清理（审查修复）：防幽灵绑定污染标签计数与 Key 组/标签展开；
    // 失败不阻断删除（数据卫生问题，落日志可重试）
    if let Err(e) = crate::store::docs::account_tags_remove_account(&crate::store::db(&state.data_dir), &user_id) {
        fs_utils::app_log(&state.data_dir, &format!("账号 {user_id} 标签绑定清理失败: {e}"));
    }
    crate::api_server::org_index::invalidate(&state.data_dir);

    if delete_profile {
        // P0 防目录逃逸：user_id 直接拼进 profiles/ 路径并整目录删除，先做字符集白名单校验
        fs_utils::ensure_uid_safe(&user_id)?;
        let p = state.path("profiles").join(&user_id);
        // M11/审查修复（M13）：登录态快照属敏感数据，删除失败（Windows 文件被客户端
        // 占用是常态）必须留痕——用户「以为已删其实还在」的安全语义不能静默
        if let Err(e) = std::fs::remove_dir_all(&p) {
            fs_utils::app_log(
                &state.data_dir,
                &format!("账号 {user_id} 登录态快照目录删除失败（请手动检查 {}）: {e}", p.display()),
            );
        }
    }
    Ok(())
}

/// 按 UserID 查询单账号完整 JWT（编辑弹框按需回填；列表接口只返回掩码，凭据不下发全量列表）。
/// 顶层参数命名遵循仓库约定：Rust 签名 user_id，前端 invoke 传 userId 自动映射。
#[tauri::command(async)]
pub fn account_get_jwt(state: State<AppState>, user_id: String) -> Result<String, String> {
    fs_utils::ensure_uid_safe(&user_id)?;
    let accounts = crate::vault::load_accounts(&state);
    let account = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id.as_str()))
        .ok_or_else(|| format!("账号 {user_id} 不在账号池中"))?;
    let jwt = account.jwt.trim();
    if jwt.is_empty() {
        return Err(format!("账号 {user_id} 无有效 JWT（可能未被 vault 解密回填）"));
    }
    Ok(jwt.to_string())
}

#[tauri::command]
pub fn account_update(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    user_id: String,
    name: Option<String>,
    jwt: Option<String>,
) -> Result<(), String> {
    let mut accounts = crate::vault::load_accounts(&state);
    let a = accounts
        .accounts
        .iter_mut()
        .find(|a| a.user_id.as_deref() == Some(user_id.as_str()))
        .ok_or("账号不存在")?;

    if let Some(n) = name {
        let n = n.trim().to_string();
        if !n.is_empty() {
            a.name = n;
        }
    }
    let mut jwt_updated = false;
    if let Some(j) = jwt {
        let j = j.trim().to_string();
        if !j.is_empty() {
            // 更新 JWT 后同步 user_id（JWT 可能换了账号）
            let info = crate::jwt::parse(&j);
            if let Some(uid) = info.user_id {
                a.user_id = Some(uid);
            }
            a.jwt = j;
            jwt_updated = true;
        }
    }
    a.updated_at = Some(fs_utils::now_iso());
    crate::vault::save_accounts(&state, &mut accounts)?;
    // 凭据变更联动：运行中 API 池热重载（手动粘贴 JWT 后立即参与调度，无需重启）
    if jwt_updated {
        crate::commands::api_server::reload_pools_if_running(&state, &runtime);
    }
    Ok(())
}

// ---------------- 分组 ----------------

#[derive(Serialize)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    pub color: String,
    pub order: i32,
    pub count: usize,
    /// 组内账号 uid 列表（供账号池分组筛选实时预览，T10）
    pub uids: Vec<String>,
}

#[tauri::command]
pub fn groups_list(state: State<AppState>) -> Vec<GroupView> {
    let groups: GroupsFile = crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
    groups
        .groups
        .iter()
        .map(|g| {
            let uids: Vec<String> = groups
                .membership
                .iter()
                .filter(|(_, v)| *v == &g.id)
                .map(|(k, _)| k.clone())
                .collect();
            let count = uids.len();
            GroupView {
                id: g.id.clone(),
                name: g.name.clone(),
                color: g.color.clone(),
                order: g.order,
                count,
                uids,
            }
        })
        .collect()
}

/// 创建分组（薄封装转发统一共享分组命令：shg_ 新 ID + 全局重名校验，P0 需求①）
#[tauri::command]
pub fn group_create(state: State<AppState>, name: String, color: String) -> Result<String, String> {
    super::shared_groups::create_inner(&state, name, color)
}

/// 更新分组（薄封装转发统一共享分组命令）
#[tauri::command]
pub fn group_update(
    state: State<AppState>,
    id: String,
    name: Option<String>,
    color: Option<String>,
    order: Option<i32>,
) -> Result<(), String> {
    super::shared_groups::update_inner(&state, id, name, color, order)
}

/// 删除分组（薄封装转发统一共享分组命令：三池成员回落 + 清 api_pool/api_keys
/// 引用 + 热重载；旧实现仅删 Trae 侧定义与 membership）
#[tauri::command]
pub fn group_delete(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    id: String,
) -> Result<(), String> {
    super::shared_groups::delete_inner(&state, runtime.inner(), &id)
}

/// 移动 Trae 账号到分组（成员关系保持 group_members 表机制，D1）。
/// 联动网关池热重载（对齐 qoder_account_move 惯例）：api_pool.group_ids 按组过滤，
/// 运行时移动跨组不重载则网关仍按旧组过滤调度。
#[tauri::command]
pub fn group_move(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    user_id: String,
    group_id: Option<String>,
) -> Result<(), String> {
    // 持 group_defs_lock：目标分组校验与 membership 写入同一临界区——
    // ① 防 TOCTOU（校验通过后分组被并发 delete_inner 删除 → membership 指向
    //   已删分组的幽灵绑定，对齐 workbuddy_account_move / qoder_account_move 的
    //   「锁内复检」语义）；
    // ② 防丢更新：membership「load→save」与持同一把锁的并发写方
    //   （accounts_import / oauth_login / account_delete）整体互斥，
    //   否则旧快照整文档覆盖会丢失他人刚写入的成员关系
    let _guard = state.group_defs_lock.lock().unwrap_or_else(|e| e.into_inner());
    // 目标分组校验：group_id 传了非空值但共享分组已删除/不存在时直接拒绝，防幽灵分组
    if let Some(gid) = group_id.as_deref().filter(|g| !g.is_empty()) {
        if !super::shared_groups::defs_load(&state).iter().any(|g| g.id == gid) {
            return Err(format!("目标分组不存在: {gid}"));
        }
    }
    // 严格版（审查修复）：防读失败折空基线整删全写清空全部分组
    let mut groups: GroupsFile =
        crate::store::docs::groups_load_checked(&crate::store::db(&state.data_dir))?;
    match group_id {
        Some(g) => {
            groups.membership.insert(user_id, g);
        }
        None => {
            groups.membership.remove(&user_id);
        }
    }
    crate::store::docs::groups_save(&crate::store::db(&state.data_dir), &groups)?;
    // 先释放 defs 锁再做索引失效 / 热重载（锁序纪律：defs 为叶子锁，不跨 reload 持有）
    drop(_guard);
    crate::api_server::org_index::invalidate(&state.data_dir);
    crate::commands::api_server::reload_pools_if_running(&state, runtime.inner());
    Ok(())
}

// ---------------- 可用积分 ----------------

/// 积分统计结果（区分通用积分 / Work 积分）
///
/// 官方积分体系（2026-09 实测）：
/// - product_id 208 = 通用积分（IDE 使用）、209 = Work 积分（SOLO Agent 使用），
///   其余带 credits_limit 的包（如 221 每月登录积分）归入通用积分。
/// - 注意：签到积分归属会变动——2026-09-04 前签到发 209（Work，200/天），
///   之后改为发 208（通用，150/天），分类必须按 product_id 动态判断，不可写死来源。
/// - 积分来源（pack 顶层 group_name / display_desc / group_type）：
///   每日签到（group_type=1）、每月登录（group_type=3）、
///   会员/购买（charge_amount>0）、兑换等。
struct CreditStats {
    /// 全部可用积分（通用 + Work）
    total: f64,
    /// 通用积分剩余
    general: f64,
    /// Work 积分剩余
    work: f64,
    /// 本周期积分包总额度（有效积分包 credits_limit 合计；到期日历「剩余 X / 总 Y」）
    total_limit: f64,
    /// 最近一个仍未用完且未过期的积分包过期时间（Unix 秒，含 Work 包；UI 展示/签到排序口径）
    earliest_expire: Option<i64>,
    /// 通用积分（product_id != 209）最早到期时间（Unix 秒，不含 Work 包）；
    /// API 网关调度口径（网关只扣通用积分），issue #28
    general_earliest_expire: Option<i64>,
    /// 各日期新开积分包额度聚合（键=北京时间日期）：
    /// entitlement_base_info.start_time 即积分包 CycleStartTime（如
    /// "2026-09-14 15:52:38"），某日获得积分 = 该日新开全部积分包 credits_limit
    /// 合计（签到包与购买包均计）；覆盖范围受 API 返回的包历史限制
    pack_earned_daily: std::collections::BTreeMap<String, f64>,
    /// 可用积分包明细（剩余 > 0 且未过期，按到期时间升序）：到期日历与
    /// 7 天内到期 KPI 按包口径计算的数据源（对齐 Buddy packages[]）
    packs: Vec<CreditPackDetail>,
    /// 会员套餐到期时间（Unix 秒，如「会员 Lite 连续包月」包的 end_time）
    membership_expire: Option<i64>,
    /// 会员套餐下次自动续费扣款时间（Unix 秒，next_billing_time）
    membership_next_billing: Option<i64>,
}

/// 调用 TRAE API 拉取积分包列表
fn query_ent_packs(jwt: &str, dev: &DeviceEntry) -> Result<Vec<serde_json::Value>, String> {
    let body = ide_query_post(
        &short_agent(),
        "https://api.trae.cn/trae/api/v2/pay/ide_user_ent_usage",
        jwt,
        dev,
        ureq::json!({"require_usage": true, "req_source": 2}),
    )?;

    // F-49 宽容解析：字段可能被 data 等包裹键包裹，dig 自动下钻
    crate::fs_utils::dig(&body, &["user_entitlement_pack_list"])
        .and_then(|v| v.as_array().cloned())
        .ok_or_else(|| "响应中缺少 user_entitlement_pack_list".to_string())
}

/// TRAE 切换/一键打开前预检：账号池中该 uid 的 JWT 在服务端是否仍有效。
/// JWT 服务端探活三态结论（审查修复：二值 Result 无法区分「判活」与「网络故障
/// fail-open」，而两者对调用方语义不同——切换预检两者都放行；续期预检仅「判活」
/// 才应中止，网络故障放行切换至多白切一场，误报「JWT 仍有效」才是错误指引）。
pub(crate) enum JwtAliveVerdict {
    /// 服务端确认 JWT 鉴权通过
    Alive,
    /// 服务端确认 JWT 已吊销/失效（附判死说明）
    Dead(String),
    /// 无法判定（网络故障/账号不在池/无 JWT）——调用方按各自 fail-open 口径处理
    Indeterminate,
}

/// 背景（issue #9，2026-09-11 诊断）：TRAE 服务端会吊销 JWT（该账号在别处重新登录被顶替、
/// IDE 内退出登录、风控等），本地快照文件完好但服务端已判死——切换恢复后 IDE 一联网即被
/// 强制登出，表现为「切换成功但账号没变/未登录」。调签到 status 轻量只读接口探活：
/// HTTP 401 判死 → 中止切换并给补救指引；无 JWT/网络故障/其他错误一律 fail-open 不阻断
/// （与豆包 probe_slot_session_alive 策略对齐）。
pub(crate) fn probe_trae_jwt_alive_detail(state: &AppState, user_id: &str) -> JwtAliveVerdict {
    let accounts = crate::vault::load_accounts(state);
    let Some(account) = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id))
    else {
        return JwtAliveVerdict::Indeterminate; // 账号池无此账号（纯快照场景）→ 不预检，交给快照管线
    };
    if account.jwt.trim().is_empty() {
        return JwtAliveVerdict::Indeterminate; // 无 JWT 无法探活 → fail-open
    }
    // 预检专用短超时（15s）：网络故障时 fail-open 快速放行，不让用户点切换后白等
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let dev = resolve_device(state, user_id);
    // 判死文案：name(user_id) 双标识——toast 面向用户用账号名可读，日志保留 uid 便于排查。
    // 注意：Dead 仅在「判死」时产生（网络故障/无 JWT/不在池均为 Indeterminate），调用方据此
    // 放行切换并把本条作为警示写入进度流——切回该账号重新登录正是恢复手段，硬拒绝会形成
    // 死结（签到 401 → SessionDead 的账号预检必判死 → 用户永远无法通过「切换」找回该账号）。
    let dead_msg = format!(
        "账号 {}({}) 的登录已失效（JWT 被服务端吊销，常见原因：该账号在别处重新登录、在 IDE 内退出登录或触发风控）。\
         将照常切换到该账号：请在 TRAE 启动后重新登录 → 点击「保存当前登录态」保留新登录，\
         并开启代理点「续期 JWT」重新捕获凭证（新凭证捕获成功会自动解除失效标记），签到即可恢复",
        account.name, user_id
    );
    match ide_query_post(
        &agent,
        "https://api.trae.cn/trae/api/v2/ug/checkin_credits/status",
        &account.jwt,
        &dev,
        ureq::json!({}),
    ) {
        Ok(body) => {
            // 不能仅凭 HTTP 200 判活：服务端对吊销 JWT 也可能回 200 + 顶层通用鉴权失败码 1001
            // （docs/product-design.md 记录的形态；对齐 Python status_check 顶层取 code 的口径，
            // 不用 dig 深挖以免误伤嵌套业务对象里的 code）。其余业务码（如 1005 套餐限额）
            // 说明 JWT 鉴权仍通过 → 放行
            // 短语命中优先于 code==1001 判死（审查修复 M1）：#128 形态的拒绝响应
            // 可能同时携带顶层 1001，若先判死则 Indeterminate 降级分支不可达
            if body
                .get("message")
                .and_then(|v| v.as_str())
                .is_some_and(crate::tasks::trae_checkin::is_auth_rejected_error)
            {
                // #128 形态（HTTP 200 + 业务码拒绝短语）：status 与 claim 风控链路
                // 不同源，无法确认判活——降级 Indeterminate 放行续期（续期/重捕获
                // 正是 AuthRejected 的恢复路径），对齐 #126「无法判定不阻断」意图
                JwtAliveVerdict::Indeterminate
            } else if body.get("code").and_then(|v| v.as_i64()) == Some(1001) {
                JwtAliveVerdict::Dead(dead_msg)
            } else {
                JwtAliveVerdict::Alive
            }
        }
        Err(e) if e.contains("status code 401") => JwtAliveVerdict::Dead(dead_msg),
        Err(_) => JwtAliveVerdict::Indeterminate, // 网络故障/其他错误无法判定，不阻断切换
    }
}

/// 二值口径薄包装（switch.rs 切换预检专用契约，审查修复：保留原语义——Err 仅在
/// 「判死」时产生，网络故障/无 JWT/不在池一律 fail-open 为 Ok；续期预检请改用
/// probe_trae_jwt_alive_detail 三态版区分「判活」与「网络故障」，见 renew_jwt_preflight）
pub(crate) fn probe_trae_jwt_alive(state: &AppState, user_id: &str) -> Result<(), String> {
    match probe_trae_jwt_alive_detail(state, user_id) {
        JwtAliveVerdict::Dead(msg) => Err(msg),
        JwtAliveVerdict::Alive | JwtAliveVerdict::Indeterminate => Ok(()),
    }
}

/// 归一化积分包来源标签（明细悬浮展示用）
///
/// 识别规则（按优先级）：
/// 1. charge_amount > 0 → 付费获得（会员连续包月赠送 / 购买）
/// 2. group_name / display_desc 关键词匹配 → 每日签到、每月登录、兑换
/// 3. fallback：原样展示 group_name → display_desc → "积分包"
fn classify_source(pack: &serde_json::Value) -> String {
    let charge = pack
        .get("entitlement_base_info")
        .and_then(|e| e.get("charge_amount"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let group_name = pack
        .get("group_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let display_desc = pack
        .get("display_desc")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let combined = format!("{}{}", group_name, display_desc);

    if charge > 0 {
        // 付费包：会员连续包月赠送、直接购买
        return "会员/购买".to_string();
    }
    if combined.contains("签到") {
        return "每日签到".to_string();
    }
    if combined.contains("登录") {
        return "每月登录".to_string();
    }
    if combined.contains("兑换") || combined.contains("redeem") {
        return "兑换".to_string();
    }
    if !group_name.is_empty() {
        return group_name.to_string();
    }
    if !display_desc.is_empty() {
        return display_desc.to_string();
    }
    "积分包".to_string()
}

/// 单个积分包 → 明细条目（parse_credit_stats 与 fetch_credit_detail 共用口径）：
/// 仅剩余 > 0 且未过期的包产生明细；无 expire_time 视为长期有效，
/// 以 2100-01-01 哨兵时间戳 4102444800 参与排序/落盘，前端识别显示「长期有效」
fn pack_to_detail(pack: &serde_json::Value, limit: f64, remaining: f64, now_ts: i64) -> Option<CreditPackDetail> {
    if remaining <= 0.0 {
        return None;
    }
    let expire_time = pack
        .get("expire_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(4102444800);
    if expire_time <= now_ts {
        return None;
    }
    let product_id = pack
        .get("entitlement_base_info")
        .and_then(|e| e.get("product_id"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    Some(CreditPackDetail {
        kind: if product_id == 209 { "Work" } else { "通用" }.to_string(),
        source: classify_source(pack),
        remaining: (remaining * 100.0).round() / 100.0,
        total: (limit * 100.0).round() / 100.0,
        expire_time,
    })
}

/// 计算剩余积分（区分通用 / Work）
///
/// 计算逻辑：遍历 user_entitlement_pack_list，仅对 quota.credits_limit 存在的包，
/// 剩余 = credits_limit - usage.credits_amount（usage 为空则已用=0），按 product_id 分类求和。
fn calc_remaining_credits(jwt: &str, dev: &DeviceEntry) -> Result<CreditStats, String> {
    let packs = query_ent_packs(jwt, dev)?;
    let now_ts = chrono::Utc::now().timestamp();
    Ok(parse_credit_stats(&packs, now_ts))
}

/// 解析积分包列表 → 统计（纯函数，便于单测；分类口径见 CreditStats 注释）
fn parse_credit_stats(packs: &[serde_json::Value], now_ts: i64) -> CreditStats {
    let mut total: f64 = 0.0;
    let mut general: f64 = 0.0;
    let mut work: f64 = 0.0;
    let mut total_limit: f64 = 0.0;
    let mut earliest_expire: Option<i64> = None;
    let mut general_earliest_expire: Option<i64> = None;
    let mut pack_earned_daily: std::collections::BTreeMap<String, f64> = Default::default();
    let mut detail_packs: Vec<CreditPackDetail> = Vec::new();
    let mut membership_expire: Option<i64> = None;
    let mut membership_next_billing: Option<i64> = None;

    // 使用固定 UTC+8 偏移，不依赖 chrono::Local（某些 Windows 环境下可能误判时区）
    let cst = chrono::FixedOffset::east_opt(8 * 3600).unwrap();

    for pack in packs {
        // ---- 会员套餐到期时间（不限积分包，扫描全部权益包）----
        // 实测（2026-09）：连续包月会员包 display_desc="会员 Lite 连续包月"、
        // group_name="会员积分"，end_time/expire_time=到期日，next_billing_time=下次扣款日。
        let group_name = pack.get("group_name").and_then(|v| v.as_str()).unwrap_or("");
        let display_desc = pack.get("display_desc").and_then(|v| v.as_str()).unwrap_or("");
        if group_name.contains("会员") || display_desc.contains("会员") {
            let end = pack
                .get("entitlement_base_info")
                .and_then(|e| e.get("end_time"))
                .and_then(|v| v.as_i64())
                .or_else(|| pack.get("expire_time").and_then(|v| v.as_i64()));
            if let Some(end) = end {
                if membership_expire.map_or(true, |cur| end > cur) {
                    membership_expire = Some(end);
                    // next_billing_time：0 / 1970 时间戳表示无自动续费
                    let nb = pack
                        .get("next_billing_time")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    membership_next_billing = if nb > 86400 { Some(nb) } else { None };
                }
            }
        }

        // 仅对有 credits_limit 的包计入统计
        let credits_limit = pack
            .get("entitlement_base_info")
            .and_then(|e| e.get("quota"))
            .and_then(|q| q.get("credits_limit"))
            .and_then(|v| v.as_f64());
        if let Some(limit) = credits_limit {
            // usage 在 pack 顶层，不在 entitlement_base_info 内
            let used = pack
                .get("usage")
                .and_then(|u| u.get("credits_amount"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let remaining = (limit - used).max(0.0);
            total += remaining;
            // 本周期总额度：与剩余同口径（有 credits_limit 的包）求和
            total_limit += limit;

            // 包明细（到期日历 / 7 天内到期按包口径；过滤口径与 fetch_credit_detail 一致）
            if let Some(d) = pack_to_detail(pack, limit, remaining, now_ts) {
                detail_packs.push(d);
            }

            // product_id == 209 → Work 积分，其余归入通用积分
            let product_id = pack
                .get("entitlement_base_info")
                .and_then(|e| e.get("product_id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if product_id == 209 {
                work += remaining;
            } else {
                general += remaining;
            }

            // expire_time 在 pack 顶层，取最近的（仅统计仍有剩余且未过期的包）
            let expire = pack
                .get("expire_time")
                .and_then(|v| v.as_i64());
            if let Some(exp) = expire {
                if exp > now_ts && remaining > 0.0 {
                    earliest_expire = Some(earliest_expire.map_or(exp, |e| e.min(exp)));
                    // 调度口径（issue #28）：网关只扣通用积分，Work 包到期不参与
                    if product_id != 209 {
                        general_earliest_expire =
                            Some(general_earliest_expire.map_or(exp, |e| e.min(exp)));
                    }
                }
            }

            // 获得积分归日（积分包 CycleStartTime 口径）：
            // entitlement_base_info.start_time 即该包 CycleStartTime，某日获得积分 =
            // 该日新开全部积分包的 credits_limit 合计。签到包（charge_amount=0）与
            // 购买包（>0）均计入——不能按「签到 delta 合计」算（漏购买），也不能按
            // 「total - 昨日total + consumed」恒等式反推（包过期/消耗波动虚增，
            // 实测昨日 earned 虚增至 1300）。
            let start_time = pack
                .get("entitlement_base_info")
                .and_then(|e| e.get("start_time"))
                .and_then(|v| v.as_i64());
            if let Some(st) = start_time {
                // start_time 为 UTC 秒，按固定 UTC+8 归日
                let date = chrono::TimeZone::timestamp_opt(&chrono::Utc, st, 0)
                    .single()
                    .map(|dt| dt.with_timezone(&cst).date_naive().to_string());
                if let Some(date) = date {
                    *pack_earned_daily.entry(date).or_insert(0.0) += limit;
                }
            }
        }
    }

    // 保留 2 位小数；结果为 0 时归一为 +0.0，避免序列化成 -0.0 导致前端显示 "-0"
    let r2 = |v: f64| {
        let r = (v * 100.0).round() / 100.0;
        if r == 0.0 { 0.0 } else { r }
    };
    // 明细按到期时间升序（长期有效哨兵排最后）
    detail_packs.sort_by_key(|p| p.expire_time);
    CreditStats {
        total: r2(total),
        general: r2(general),
        work: r2(work),
        total_limit: r2(total_limit),
        earliest_expire,
        general_earliest_expire,
        pack_earned_daily,
        packs: detail_packs,
        membership_expire,
        membership_next_billing,
    }
}

/// 获取单账号积分明细（悬浮展示用）：
/// 仅返回剩余 > 0 且未过期的积分包，按过期时间升序。
/// async 派发：内部走网络请求（最长 120s），同步命令跑主线程会冻住 UI。
#[tauri::command(async)]
pub fn fetch_credit_detail(state: State<AppState>, user_id: String) -> Result<CreditDetail, String> {
    let accounts = crate::vault::load_accounts(&state);
    let account = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id.as_str()))
        .ok_or("账号不存在")?;
    let dev = resolve_device(&state, &user_id);
    let packs = query_ent_packs(&account.jwt, &dev)?;

    let now_ts = chrono::Utc::now().timestamp();
    let mut detail_packs: Vec<CreditPackDetail> = Vec::new();
    for pack in &packs {
        let limit = pack
            .get("entitlement_base_info")
            .and_then(|e| e.get("quota"))
            .and_then(|q| q.get("credits_limit"))
            .and_then(|v| v.as_f64());
        let Some(limit) = limit else { continue };
        let used = pack
            .get("usage")
            .and_then(|u| u.get("credits_amount"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        // 剩余 > 0 且未过期才展示（口径统一收敛到 pack_to_detail，与积分看板包明细一致）
        if let Some(d) = pack_to_detail(pack, limit, (limit - used).max(0.0), now_ts) {
            detail_packs.push(d);
        }
    }
    detail_packs.sort_by_key(|p| p.expire_time);

    let general: f64 = detail_packs
        .iter()
        .filter(|p| p.kind == "通用")
        .map(|p| p.remaining)
        .sum();
    let work: f64 = detail_packs
        .iter()
        .filter(|p| p.kind == "Work")
        .map(|p| p.remaining)
        .sum();
    // 保留 2 位小数；结果为 0 时归一为 +0.0，避免序列化成 -0.0 导致前端显示 "-0"
    let r2 = |v: f64| {
        let r = (v * 100.0).round() / 100.0;
        if r == 0.0 { 0.0 } else { r }
    };
    let general = r2(general);
    let work = r2(work);
    Ok(CreditDetail {
        general,
        work,
        total: r2(general + work),
        packs: detail_packs,
    })
}

/// 获取单个账号的剩余积分（实时请求 API）
/// async 派发：内部走网络请求（最长 120s），同步命令跑主线程会冻住 UI。
#[tauri::command(async)]
pub fn fetch_remaining_credits(state: State<AppState>, user_id: String) -> Result<f64, String> {
    // 快照刷新互斥（审查问题2c/2e）：本函数同为 remaining_credits 的「整表
    // load → 改 → 整表 save」写者（写者实为四个：批量 impl / 本单账号 /
    // CLI `--task-run refresh-credits` 与 `--task-run trae-credits-snapshot`
    // ——后两者为 schtasks 跨进程写者，进程内锁覆盖不到，属已知缺口，
    // 闭合方案留作改进项）。不持锁时与分钟级批量扫描并发：单账号回写以旧
    // 基线整表覆盖，窗口内批量写入的其他账号快照会被旧值覆盖丢更新。
    // try_lock fail-fast（Low 附带项）：批量扫描持锁可达分钟级，阻塞式 lock
    // 会把 UI 单账号刷新冻住同样时长——抢不到锁立即报错让用户稍后再试，
    // 不排入等待队列。poisoned 与 Busy 分开判定（审查 R2）：TryLockError::Poisoned
    // 说明前持锁方 panic（毒化后 try_lock 永远 Err，不作区分会把一次性 panic
    // 固化成「单账号刷新永久失败」且文案误导为批量刷新进行中）——poisoned 走
    // into_inner 复用锁（对齐 refresh_remaining_credits_impl 的恢复纪律，
    // 该路径并发窗口风险可接受：毒化是罕见异常态），仅 Busy 才 fail-fast
    let _refresh_guard = {
        let m = REFRESH_CREDITS_LOCK.get_or_init(|| std::sync::Mutex::new(()));
        match m.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err("积分快照批量刷新进行中，请稍后再试".to_string());
            }
        }
    };
    let accounts = crate::vault::load_accounts(&state);
    let account = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id.as_str()))
        .ok_or("账号不存在")?;
    let jwt = &account.jwt;
    let dev = resolve_device(&state, &user_id);
    let stats = calc_remaining_credits(jwt, &dev)?;
    // 写入缓存（严格版读基线，审查问题2b）：本函数是整表 save 写者，宽松版
    // 读失败折 Default 空基线会把全部账号积分快照清空——读失败必须上抛
    // 放弃本次写入（快照缺失仅影响单账号展示新鲜度，可重试自愈）
    let mut rc: RemainingCreditsFile =
        crate::store::docs::remaining_credits_load_checked(&crate::store::db(&state.data_dir))
            .map_err(|e| format!("积分快照读取失败，放弃本次写入: {e}"))?;
    rc.credits.insert(user_id.clone(), stats.total);
    rc.general.insert(user_id.clone(), stats.general);
    rc.work.insert(user_id.clone(), stats.work);
    rc.total_limit.insert(user_id.clone(), stats.total_limit);
    // 包明细：成功即以最新为准整体覆盖（空数组 = 无可用包），避免 stale 残留
    rc.packs.insert(user_id.clone(), stats.packs.clone());
    if let Some(exp) = stats.earliest_expire {
        rc.expire_times.insert(user_id.clone(), exp);
    }
    // 通用积分到期（API 网关调度口径，issue #28）：None → 清除，
    // 避免 Work 包污染回退或包耗尽/长期有效后残留 stale 老值误伤调度
    match stats.general_earliest_expire {
        Some(exp) => {
            rc.general_expire_times.insert(user_id.clone(), exp);
        }
        None => {
            rc.general_expire_times.remove(&user_id);
        }
    }
    match stats.membership_expire {
        Some(v) => {
            rc.membership_expire.insert(user_id.clone(), v);
        }
        None => {
            rc.membership_expire.remove(&user_id);
        }
    }
    match stats.membership_next_billing {
        Some(v) => {
            rc.membership_next_billing.insert(user_id.clone(), v);
        }
        None => {
            rc.membership_next_billing.remove(&user_id);
        }
    }
    rc.updated_at = Some(fs_utils::now_iso());
    crate::store::docs::remaining_credits_save(&crate::store::db(&state.data_dir), &rc)?;
    Ok(stats.total)
}

/// 刷新所有账号的剩余积分（批量请求 API），返回成功数量。
/// 刷新所有账号剩余积分（管理页/积分页刷新按钮入口）。
/// 同时执行自动解冻：有积分（credits > 0）且冷却类型不属于 SessionDead/AuthRejected/
/// DeviceSigned（凭证级与设备级失效不因积分可查而解除，见 refresh_remaining_credits_impl）→ 清除冷却。
#[tauri::command(async)]
pub fn refresh_remaining_credits(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
) -> Result<usize, String> {
    refresh_remaining_credits_impl(&state, Some(runtime.inner()))
}

/// 快照刷新互斥（2026-12 审查 C-M3）：本函数为「整表 load → 逐账号分钟级扫描 →
/// 整表 save」，调度器定时任务 / 签到后刷新（3.9.12 新增）/ UI 刷新可并发——
/// 后写者用旧基线整表覆盖会丢窗口内他方写入（账号增删、他方 per-uid 更新），
/// 并对上游重复全量扫描。写者实为四个（2026-12 审查问题2d 修正「三调用面」漏数）：
/// 批量 impl（调度器/UI/签到后/预估钩子四入口）、fetch_remaining_credits 单账号
/// （Tauri invoke，已持本锁）、CLI `--task-run refresh-credits` 与
/// `--task-run trae-credits-snapshot`——后两者为 schtasks 拉起的独立 CLI 进程，
/// 属跨进程写者，本进程内锁覆盖不到（写入面与 GUI 并发时仍有旧基线覆盖缺口，
/// 闭合需跨进程文件锁/库级事务，留作改进项如实披露）。
static REFRESH_CREDITS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

/// 刷新实现（供 Tauri 命令与 `--task-run refresh-credits` CLI 任务共用）：
/// 逐账号查询积分包 → 回写 remaining_credits.json → 按 CycleStartTime 归日口径
/// 重算 credits_daily.json 快照（今日 earned + API 可见历史修正）。
/// `runtime` 非空（GUI 进程内调用）时网关运行中会把新积分回写池内条目
/// （issue #67：只写库不回写池会导致秃号内存 credits>0 永远 selectable）。
pub fn refresh_remaining_credits_impl(
    state: &AppState,
    runtime: Option<&std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
) -> Result<usize, String> {
    let _refresh_guard = REFRESH_CREDITS_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 等锁窗口披露（审查 M4，行为不变）：单账号刷新持锁可达 120s（逐账号网络
    // 查询），本函数为阻塞式 lock——调度器 async 任务在此最长卡 120s 等锁（tokio
    // worker 阻塞，非线程池任务会被占用）；改 try_lock 幂等跳过属行为变更（本轮
    // 刷新整体丢弃），留作改进项。GUI 侧（fetch_remaining_credits）已 try_lock
    // fail-fast 不受此窗口影响
    let accounts = crate::vault::load_accounts(state);
    // 严格版读基线（审查问题2b）：本函数是 remaining_credits 的整表 save 写者，
    // 宽松版读失败折 Default 空基线会整表覆写清空全部账号积分快照——读失败
    // 必须上抛放弃本次刷新（fail-closed；调度器侧 Err 交 30 分钟冷却重试自愈）
    let mut rc: RemainingCreditsFile = crate::store::docs::remaining_credits_load_checked(&crate::store::db(&state.data_dir))
        .map_err(|e| format!("积分快照读取失败，放弃本次批量刷新: {e}"))?;
    // C4（审查）：本快照仅作解冻判定只读源（不持锁、不回写）；解冻回写改两阶段，
    // 落库前锁内重读最新表（见函数尾部），防查询窗口内他方写入的冷却条目被覆盖
    let cd: AccountCooldownsFile = crate::store::docs::account_cooldowns_load(&crate::store::db(&state.data_dir));
    let mut ok_count = 0usize;
    // (uid, 快照条目)：回写阶段仅移除与快照一致的条目，防扫描窗口内他方重写的新冷却被误清（见函数尾部）
    let mut thawed_uids: Vec<(String, crate::models::CooldownEntry)> = Vec::new();
    // issue #82 问题4-1：按账号保留 pack_earned_daily（uid → date → earned），
    // 供 credits_daily 快照写入逐账号维度；跨账号合并由 record_daily_snapshot 完成
    let mut pack_earned_by_uid: std::collections::BTreeMap<String, std::collections::BTreeMap<String, f64>> =
        Default::default();
    // issue #82 审查修复 C：本轮成功扫描的 uid 集合（Err 分支缺席），
    // 供今日快照区分「成功且无 earned」与「失败未见」，防误清上轮明细
    let mut synced_uids: std::collections::BTreeSet<String> = Default::default();
    // 本轮实际尝试过的全部 uid（含失败）：今日快照据此清掉已移除账号的残留明细
    let mut attempted_uids: std::collections::BTreeSet<String> = Default::default();
    for a in &accounts.accounts {
        let uid = a
            .user_id
            .clone()
            .or_else(|| jwt::parse(&a.jwt).user_id.clone())
            .unwrap_or_default();
        if uid.is_empty() {
            continue;
        }
        attempted_uids.insert(uid.clone());
        let dev = resolve_device(&state, &uid);
        match calc_remaining_credits(&a.jwt, &dev) {
            Ok(stats) => {
                rc.credits.insert(uid.clone(), stats.total);
                rc.general.insert(uid.clone(), stats.general);
                rc.work.insert(uid.clone(), stats.work);
                rc.total_limit.insert(uid.clone(), stats.total_limit);
                // 包明细：成功即以最新为准整体覆盖（空数组 = 无可用包），避免 stale 残留
                rc.packs.insert(uid.clone(), stats.packs.clone());
                if let Some(exp) = stats.earliest_expire {
                    rc.expire_times.insert(uid.clone(), exp);
                }
                // 通用积分到期（调度口径）：None → 清除，与单账号刷新同语义
                match stats.general_earliest_expire {
                    Some(exp) => {
                        rc.general_expire_times.insert(uid.clone(), exp);
                    }
                    None => {
                        rc.general_expire_times.remove(&uid);
                    }
                }
                match stats.membership_expire {
                    Some(v) => {
                        rc.membership_expire.insert(uid.clone(), v);
                    }
                    None => {
                        rc.membership_expire.remove(&uid);
                    }
                }
                match stats.membership_next_billing {
                    Some(v) => {
                        rc.membership_next_billing.insert(uid.clone(), v);
                    }
                    None => {
                        rc.membership_next_billing.remove(&uid);
                    }
                }
                // 逐账号保留包起始日聚合（uid → date → earned，同日多包累加）
                if !stats.pack_earned_daily.is_empty() {
                    let per_uid = pack_earned_by_uid.entry(uid.clone()).or_default();
                    for (d, e) in &stats.pack_earned_daily {
                        *per_uid.entry(d.clone()).or_insert(0.0) += e;
                    }
                }
                ok_count += 1;
                synced_uids.insert(uid.clone());
                // 自动解冻：有积分 + 冷却类型不属于「积分查询成功不能解除」的三类 → 清除。
                // SessionDead/AuthRejected 是凭证级失效、DeviceSigned 是设备级当日去重——
                // 积分域查询与签到 claim 链路风控不同源，这类账号余额照常可查，若随积分
                // 刷新解冻会形成「解冻→重试→再冷却」横跳，抵消永久/当日冷却语义（#128/#110）。
                // 合法解除路径：签到成功 clear、JWT 刷新成功 remove、代理捕获 remove、手动清理
                if stats.total > 0.0 {
                    let thaw = cd.cooldowns.get(&uid).and_then(|e| {
                        if !matches!(
                            e.error_type.as_str(),
                            "SessionDead" | "AuthRejected" | "DeviceSigned"
                        ) && !e.error_type.is_empty()
                        {
                            Some((e.error_type.clone(), e.clone()))
                        } else {
                            None
                        }
                    });
                    if let Some((et, snap)) = thaw {
                        thawed_uids.push((uid.clone(), snap));
                        crate::fs_utils::app_log(
                            &state.data_dir,
                            &format!("自动解冻 [{}]: 类型={} 积分={}", a.name, et, stats.total),
                        );
                    }
                }
            }
            Err(e) => {
                // 设备绑定超限负面标记接线（2026-12 审查 C-M1）：积分查询是设备
                // 超限最先暴露的路径（23:40 快照/UI 刷新/签到后刷新），此前仅签到
                // 流程标记——超限后轮转继续误选已满凭证直到下次签到。与 trae_checkin
                // 同口径：原始 message 判定（humanize 之前），命中即标记该请求设备
                if crate::tasks::trae_checkin::is_device_limit_message(&e) {
                    crate::commands::oauth::note_device_limit_hit(state, &dev.device_id, &e);
                }
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!("获取剩余积分失败 [{}]: {}", a.name, e),
                );
            }
        }
    }
    // 快照新鲜度信号收敛（2026-12 审查 B-M1）：仅本轮至少一个账号采集成功才刷新
    // updated_at——全失败刷新会给陈旧余额「续命」24h，reserve 过滤与前端新鲜度
    // 判定（credits_fetched_at 同源）共受污染信号，设备/网络故障期间快照陈旧
    // 却被判新鲜，保留积分防线形同虚设
    if ok_count > 0 {
        rc.updated_at = Some(fs_utils::now_iso());
    }
    crate::store::docs::remaining_credits_save(&crate::store::db(&state.data_dir), &rc)?;

    // issue #67：网关运行中把新积分快照回写池内条目（expire_first 等策略
    // 读取的是池内快照；只写库不回写池 → 秃号持续被选中）。
    // 收进 ok_count > 0 门（审查问题1）+ 逐 uid 门控（R2 裁决项①，失败集合
    // synced_uids 现成可用）：池侧 update_credits_snapshot 对每个 uid 无条件拨
    // 新 credits_fetched_at——部分成功轮次把失败账号也判「新鲜」、reserve 过滤
    // fail-open，与上方 updated_at 的保鲜门控同口径（全失败轮次回写恒空集）
    if ok_count > 0 {
        if let Some(rt) = runtime {
            crate::commands::api_server::push_credits_if_running(
                state,
                rt,
                Some(&synced_uids),
            );
        }
    }

    // 记录每日积分快照（total / earned / consumed + 逐账号 earned 维度）
    record_daily_snapshot(state, &rc, &pack_earned_by_uid, &synced_uids, &attempted_uids);

    if !thawed_uids.is_empty() {
        // C4（审查）：解冻回写两阶段第二段——锁内重读最新表、仅移除本次解冻的
        // uid（查询流程不持锁；他方窗口期写入的其他条目原样保留）
        let _g = crate::store::docs::ACCOUNT_COOLDOWNS_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 严格版（审查修复）：读失败上抛放弃回写——宽松版空基线覆写会整表
        // 丢失冷却条目（已冷却账号被重新探测、对上游连打）
        let mut cd = crate::store::docs::account_cooldowns_load_checked(&crate::store::db(&state.data_dir))
            .map_err(|e| format!("解冻回写前 account_cooldowns 读取失败: {e}"))?;
        for (uid, snap) in &thawed_uids {
            // 竞态防护：扫描窗口内调度签到/手动操作重写的新冷却（until/计数等已变化）
            // 不得误清——仅移除与快照完全一致的条目；条目已消失（他方已清）则跳过
            let unchanged_since_snap = cd.cooldowns.get(uid).map_or(true, |e| {
                e.error_type == snap.error_type
                    && e.until == snap.until
                    && e.reason == snap.reason
                    && e.error_count == snap.error_count
            });
            if unchanged_since_snap {
                cd.cooldowns.remove(uid);
            }
        }
        cd.updated_at = Some(fs_utils::now_iso());
        crate::store::docs::account_cooldowns_save(&crate::store::db(&state.data_dir), &cd)?;
    }
    Ok(ok_count)
}

/// 记录每日积分快照（每次刷新剩余积分时计算）：
/// - total = 所有账号剩余积分之和
/// - earned = 积分包 CycleStartTime 归日口径：某日获得积分 = 该日新开积分包
///   （entitlement_base_info.start_time 落在该日）的 credits_limit 合计，签到包与
///   购买包均计。不能按签到 delta 合计（获得也可能来自购买），也不能按
///   「total - 昨日total + consumed」恒等式反推——包过期/消耗波动都会被塞进
///   earned 造成虚增（实测昨日 earned 虚增至 1300）。API 返回历史包时，
///   可见范围内的历史快照 earned 一并修正。
/// - consumed 优先取 Trae Work 用量接口今日合计（usage_history.json 的 credits_float，
///   实际消耗口径，见 commands/usage_history.rs）；无接口数据时由余额式推算
fn record_daily_snapshot(
    state: &AppState,
    rc: &RemainingCreditsFile,
    pack_earned_by_uid: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, f64>>,
    synced_uids: &std::collections::BTreeSet<String>,
    attempted_uids: &std::collections::BTreeSet<String>,
) {
    // 逐账号 earned（uid → date → earned）展平为 date → uid → earned（供今日/历史 accounts 维度写入）
    let mut pack_earned_by_date: std::collections::BTreeMap<String, std::collections::BTreeMap<String, f64>> =
        Default::default();
    for (uid, per_date) in pack_earned_by_uid {
        for (d, e) in per_date {
            pack_earned_by_date
                .entry(d.clone())
                .or_default()
                .insert(uid.clone(), *e);
        }
    }
    let today = fs_utils::today_prefix(); // "YYYY-MM-DD"
    let total: f64 = rc.credits.values().sum();
    let total = (total * 100.0).round() / 100.0;

    let mut file: CreditsDailyFile = crate::store::docs::credits_daily_load(&crate::store::db(&state.data_dir));

    // 昨日积分总数：取 today 之前最近一条快照
    let yesterday_total = file
        .snapshots
        .iter()
        .filter(|s| s.date < today)
        .last()
        .map(|s| s.total)
        .unwrap_or(0.0);

    // 优先口径：consumed = 用量接口今日合计；earned = total - 昨日total + consumed
    let usage_cache: serde_json::Value =
        crate::store::docs::usage_history_load(&crate::store::db(&state.data_dir));
    let mut usage_consumed: Option<f64> = None;
    if let Some(accs) = usage_cache.get("accounts").and_then(|v| v.as_object()) {
        let mut sum = 0.0;
        let mut has = false;
        for (_, acc) in accs {
            if let Some(c) = acc
                .get("daily")
                .and_then(|d| d.get(&today))
                .and_then(|d| d.get("credits"))
                .and_then(|v| v.as_f64())
            {
                sum += c;
                has = true;
            }
        }
        if has {
            usage_consumed = Some((sum * 100.0).round() / 100.0);
        }
    }

    let r2 = |v: f64| {
        let r = (v * 100.0).round() / 100.0;
        if r == 0.0 { 0.0 } else { r }
    };

    // 今日逐账号维度：按本轮成功集合合并旧值（issue #82 审查修复 C——失败/无可见包的
    // 账号保留上轮明细，成功账号以本轮为准），全局 earned 取合并后求和，
    // 保证今日行恒等式 Σaccounts = earned
    let today_by_uid = {
        let fresh = pack_earned_by_date.remove(&today).unwrap_or_default();
        let mut merged: std::collections::BTreeMap<String, f64> = file
            .snapshots
            .iter()
            .find(|s| s.date == today)
            .map(|s| s.accounts.clone())
            .unwrap_or_default();
        for uid in synced_uids {
            merged.remove(uid);
        }
        // 本轮不再尝试的账号（已移除）残留明细清掉，防止按账号筛选求和虚高
        merged.retain(|uid, _| attempted_uids.contains(uid));
        for (uid, e) in fresh {
            merged.insert(uid, e);
        }
        merged
    };

    // earned：今日新开积分包额度合计（CycleStartTime 归今日；今日无新包则为 0）
    let earned = r2(today_by_uid.values().sum::<f64>());

    let consumed = match usage_consumed {
        Some(consumed) => consumed,
        None => {
            // 回退口径（用量接口无今日数据时）：余额式推算 |昨日total + earned - total|
            let consumed = (yesterday_total + earned - total).abs();
            r2(consumed)
        }
    };

    // 如果今天已有快照，更新全部字段（非首次记录也需刷新 earned/consumed）
    if let Some(existing) = file.snapshots.iter_mut().find(|s| s.date == today) {
        existing.total = total;
        existing.earned = earned;
        existing.consumed = consumed;
        // 今日逐账号维度：上方已按成功集合合并（审查修复 C）
        existing.accounts = today_by_uid;
    } else {
        file.snapshots.push(CreditsDailySnapshot {
            date: today.clone(),
            total,
            earned,
            consumed,
            accounts: today_by_uid,
        });
    }

    // 历史修正：API 可见范围内的历史日期（如昨日已入账的签到/购买包），
    // 用 CycleStartTime 归日口径覆盖旧 earned（旧值多为恒等式反推的失真数据，
    // 实测昨日 1300）；无快照的日期不补建（total/consumed 无数据源）。
    // 逐账号维度仅在旧行缺失时补写、不覆盖（历史行可能只扫描到部分账号，
    // 若把新 uid 加进 accounts 会让「Σaccounts > earned」，按账号筛选求和会超出全局 earned）
    for (date, by_uid) in pack_earned_by_date {
        if date == today {
            continue;
        }
        if let Some(snap) = file.snapshots.iter_mut().find(|s| s.date == date) {
            snap.earned = r2(by_uid.values().sum::<f64>());
            if snap.accounts.is_empty() {
                snap.accounts = by_uid;
            }
        }
    }

    // 保留 90 天
    let cutoff = {
        let now = chrono::Utc::now();
        let cutoff_date = now - chrono::Duration::days(90);
        cutoff_date.format("%Y-%m-%d").to_string()
    };
    file.snapshots.retain(|s| s.date >= cutoff);

    let _ = crate::store::docs::credits_daily_save(&crate::store::db(&state.data_dir), &file);
}

/// 获取每日积分快照列表
#[tauri::command]
pub fn credits_daily_list(state: State<AppState>) -> Vec<CreditsDailySnapshot> {
    let file: CreditsDailyFile = crate::store::docs::credits_daily_load(&crate::store::db(&state.data_dir));
    file.snapshots
}

/// 手动清除指定账号的冷却状态
#[tauri::command]
pub fn cooldown_clear(state: State<AppState>, user_id: String) -> Result<(), String> {
    // C8（审查）：写库前持 ACCOUNT_COOLDOWNS_LOCK（叶子锁），与签到写方
    //（save_cooldown）互斥，防整表读改写互相覆盖
    let _g = crate::store::docs::ACCOUNT_COOLDOWNS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 严格版（审查修复）：读失败上抛放弃写——宽松版空基线覆写会整表丢失冷却条目
    let mut cd: AccountCooldownsFile =
        crate::store::docs::account_cooldowns_load_checked(&crate::store::db(&state.data_dir))?;
    if cd.cooldowns.remove(&user_id).is_some() {
        cd.updated_at = Some(fs_utils::now_iso());
        crate::store::docs::account_cooldowns_save(&crate::store::db(&state.data_dir), &cd)?;
    }
    Ok(())
}

/// 一键清除所有账号的冷却状态（用于所有账号被冷却导致 503 的场景）
/// 同时清除 JSON 文件中的持久化冷却记录和运行中 API 池的内存冷却状态
#[tauri::command]
pub fn cooldown_clear_all(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
) -> Result<usize, String> {
    // C8（审查）：文件部分持 ACCOUNT_COOLDOWNS_LOCK（叶子锁）写库；内存池清理
    //（clear_cooldowns 内部持池锁）在锁外执行——叶子锁不得嵌套其他锁
    let file_count = {
        let _g = crate::store::docs::ACCOUNT_COOLDOWNS_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 严格版（审查修复）：读失败上抛放弃清空——防空基线整表覆写形态外的
        // 误清空（读失败时无法区分空表与损坏表，宁可失败留待重试）
        let mut cd: AccountCooldownsFile =
            crate::store::docs::account_cooldowns_load_checked(&crate::store::db(&state.data_dir))?;
        let n = cd.cooldowns.len();
        if n > 0 {
            cd.cooldowns.clear();
            cd.updated_at = Some(fs_utils::now_iso());
            crate::store::docs::account_cooldowns_save(&crate::store::db(&state.data_dir), &cd)?;
        }
        n
    };

    // 同时清除运行中 API 池的内存冷却状态
    // 审查修复（2026-11-20，Medium）：原只清 Trae 池——#206 引入的账号×模型冷却
    // 与 WB/BuddyAi 池账号级冷却、两池模型级冷却均不在覆盖面，用户点「清除冷却」
    // 后 429 冷却的账号×模型对依然生效（只能等 TTL 最长 7 天或重启网关）
    let mem_count = {
        let guard = runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(rt) => {
                let mut n = rt.shared.pool.clear_cooldowns();
                n += rt.shared.wb_pool.clear_cooldowns();
                n += rt.shared.buddy_ai_pool.clear_cooldowns();
                // P2 审查修复：Qoder 专用池此前遗漏——qoder_route 的 note_error
                // 账号级冷却同样由本命令负责清空，遗漏会让用户点「清除冷却」后
                // Qoder 池 429 冷却账号继续被跳过（只能等 TTL 或重启网关）
                n += rt.shared.qoder_pool.clear_cooldowns();
                // Qoder 模型级冷却（进程级静态表）：Server 类 5xx 渐进冷却最长
                // 480s，清理后仍生效会让「清除冷却」对该池不完整
                n += crate::api_server::qoder_route::clear_all_model_cooldowns();
                // CodeArts 池内存冷却同口径清理（CodeArts 资源调度页「清除冷却」覆盖六池）
                n += rt.shared.codearts_pool.clear_cooldowns();
                // CodeArts 模型级冷却静态表同口径清理（与 Qoder 同构，HEAD 侧完备性延伸）
                n += crate::api_server::codearts_route::clear_all_model_cooldowns();
                // 模型级冷却两表（F-34，CN/Intl 独立实例）
                for tbl in [
                    &rt.shared.model_cooldowns,
                    &rt.shared.buddy_ai_model_cooldowns,
                ] {
                    let mut m = tbl.lock().unwrap_or_else(|e| e.into_inner());
                    n += m.len();
                    m.clear();
                }
                // 账号×模型冷却两表（issue #206，CN/Intl 独立实例）
                for tbl in [
                    &rt.shared.wb_account_model_cooldowns,
                    &rt.shared.buddy_ai_account_model_cooldowns,
                ] {
                    let mut m = tbl.lock().unwrap_or_else(|e| e.into_inner());
                    n += m.len();
                    m.clear();
                }
                n
            }
            None => 0,
        }
    };

    Ok(file_count.max(mem_count))
}

/// 使用 refresh_token 刷新 JWT（ExchangeToken）
/// 成功后原子写回新 accessToken + refresh_token，返回新 JWT。
/// force=false（默认）时惰性：JWT 剩余有效期充足则跳过（防无谓 refresh_token 轮换——
/// 轮换会使 TRAE IDE 侧旧凭证失效，是双端互踢冲突的直接诱因）；
/// force=true 强制刷新（手动按钮/测试探针使用）。
// async：内含 ExchangeToken 网络请求（最长 120s），同步命令会冻结 UI（审查修复）
#[tauri::command(async)]
pub fn refresh_jwt(
    state: State<AppState>,
    runtime: State<'_, std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>,
    user_id: String,
    force: Option<bool>,
) -> Result<String, String> {
    let result = refresh_jwt_impl(&state, &user_id, force.unwrap_or(false));
    // 运行中 API 池联动：成功 → 全量热重载（新 JWT 落池 + 解除失效/SessionDead 禁用快照，
    // 单点 note_refresh_success 覆盖不了禁用/冷却/积分陈旧快照）；
    // 失败且已判定 refresh_token 失效 → 池内同步禁用（entry 按 uid 命中，双池双查无害）
    match &result {
        Ok(_) => crate::commands::api_server::reload_pools_if_running(&state, &runtime),
        Err(_) => {
            let accounts = crate::vault::load_accounts(&state);
            if accounts
                .accounts
                .iter()
                .any(|a| a.user_id.as_deref() == Some(user_id.as_str()) && a.refresh_token_invalid)
            {
                let guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_ref() {
                    rt.shared.pool.note_refresh_invalid(&user_id);
                    rt.shared.wb_pool.note_refresh_invalid(&user_id);
                }
            }
        }
    }
    result
}

/// issue #126 续期前置判活：钥匙按钮（renewJwt = 启动代理 + 切换账号被动捕获）
/// 只在该账号 JWT 已失效、TRAE IDE 重新鉴权时才能捕获到新凭证——JWT 服务端仍存活时
/// IDE 静默复用旧 token，切换跑完什么也抓不到（用户感知为「续期没有效果」）。
/// 发起切换前探活：存活 → Err(带出路指引，前端直接提示并中止，省一轮 30-90s 白切换)；
/// 判死 / 本地已过期 / 账号不在池（纯快照场景）/ 网络故障（fail-open）→ Ok(照常切换捕获)。
#[tauri::command(async)]
pub fn renew_jwt_preflight(state: State<AppState>, user_id: String) -> Result<(), String> {
    let accounts = crate::vault::load_accounts(&state);
    let Some(acct) = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id.as_str()))
    else {
        return Ok(()); // 账号池无此账号（纯快照场景）→ 不预检，交给快照管线
    };
    let remain_h = jwt::parse(&acct.jwt)
        .exp_timestamp
        .map(|exp| (exp - chrono::Utc::now().timestamp()) as f64 / 3600.0);
    // 本地已过期 / exp 缺失无法解析：不用探测，判死放行（切换+捕获正是恢复手段）
    if remain_h.map(|h| h <= 0.0).unwrap_or(true) {
        return Ok(());
    }
    // 冷却表仲裁（审查修复 H2）：claim 风控链路（AuthRejected/SessionDead 永久冷却）
    // 与 status 探活不同源——冷却中的账号即使 status 答活，也放行续期/重捕获
    //（正是其恢复路径），否则下方 Alive 中止会堵死恢复入口
    let cred_cooldown_active = {
        let cd = crate::store::docs::account_cooldowns_load(&crate::store::db(&state.data_dir));
        cd.cooldowns.get(user_id.as_str()).map_or(false, |e| {
            matches!(e.error_type.as_str(), "SessionDead" | "AuthRejected") && e.until > 0
        })
    };
    // 三态探活（审查修复）：仅「服务端确认判活」才中止——网络故障 Indeterminate 放行
    // （至多白切一场），不得误报「JWT 仍有效」误导用户；判死 Dead 放行（切换+捕获正是恢复手段）
    if !cred_cooldown_active
        && matches!(
        probe_trae_jwt_alive_detail(&state, &user_id),
        JwtAliveVerdict::Alive
    ) {
        crate::fs_utils::app_log(
            &state.data_dir,
            &format!(
                "续期预检中止 [{}]({}): JWT 服务端仍有效（剩余 {:.1}h），重新捕获不会产生新凭证",
                acct.name,
                user_id,
                remain_h.unwrap_or(0.0)
            ),
        );
        let has_rt = acct
            .refresh_token
            .as_ref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let tail = if has_rt {
            "本账号有 refresh_token：请使用「刷新 JWT」按钮直接换发新凭证（约 13 天全新有效期）"
        } else {
            "本账号无 refresh_token：请保持代理开启与 TRAE 运行，JWT 过期后 TRAE 会自动重新登录并自动捕获新凭证；或对该账号重新 OAuth 登录"
        };
        return Err(format!(
            "JWT 仍有效（剩余 {:.1} 小时），TRAE 不会重新鉴权，切换+捕获不会产生新 JWT。{}",
            remain_h.unwrap_or(0.0),
            tail
        ));
    }
    Ok(())
}

/// refresh 失败短冷却（D，60s）：同账号刷新失败后 60s 内直接拒绝重试，
/// 消除重试风暴与 vault 写放大（app.log 实证 19s 内 4 连败 + 4 次全量加密写盘）。
/// 进程内态即可：重启清零无害，冷却目的仅是限频。
static REFRESH_COOLDOWN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
const REFRESH_COOLDOWN_SECS: u64 = 60;
/// 401 自愈并发去重窗：force 刷新成功后记录时刻，窗内同账号 force 直接复用 vault 现有 JWT
const FORCE_REFRESH_DEDUP_SECS: u64 = 5;
static LAST_SUCCESS_REFRESH: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 惰性刷新门阈值（优化 2）：JWT 剩余有效期超过 48h（且 refresh_token 未临近过期）
/// 时不发 ExchangeToken。JWT 全量寿命约 13 天——把刷新压到最后 48h，每次刷新都是
/// refresh_token 轮换（IDE 侧旧凭证随之失效），减少轮换次数 = 缩小双端互踢冲突面。
const TRAE_LAZY_REFRESH_MIN_SECS: i64 = 48 * 3600;

/// 惰性刷新判定（优化 2，纯函数化便于单测）：false = 可跳过刷新。
/// 跳过 = JWT 剩余 > 48h 且 refresh_token 未临近过期（剩余 ≥48h）。
/// JWT exp 缺失（空串/解析失败）→ 需要刷新（保守放行）；
/// refresh_token 缺失 → 不因 rt 提前触发刷新。
fn lazy_refresh_needed(jwt: &str, refresh_token_expires_at: Option<i64>, now_ts: i64) -> bool {
    let jwt_fresh = jwt::parse(jwt)
        .exp_timestamp
        .map(|exp| exp - now_ts > TRAE_LAZY_REFRESH_MIN_SECS)
        .unwrap_or(false);
    let rt_expiring = refresh_token_expires_at
        .map(|exp| exp - now_ts < TRAE_LAZY_REFRESH_MIN_SECS)
        .unwrap_or(false);
    !jwt_fresh || rt_expiring
}

/// refresh_token 已失效时，尝试从 TRAE IDE 本地登录态恢复（优化 1，Windows only）：
/// 解密本地 Chromium Cookies + leveldb 提取最新 JWT/refresh_token 写回 accounts 表。
/// 恢复判定：捕获后该账号 JWT 或 refresh_token 与捕获前不同 → 视为拿到新登录态
///（capture 通路不清理 invalid 标记，此处补齐解除），返回 true；
/// 无变化 / 捕获失败（密钥不可得等）→ 返回 false（调用方维持「需重新 OAuth 登录」）。
/// 调用方持有 jwt_refresh_lock，无并发写竞争。
fn try_recover_from_local(state: &AppState, user_id: &str) -> bool {
    let before = crate::vault::load_accounts(state);
    let Some(acct) = before
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id))
    else {
        return false;
    };
    let (old_jwt, old_rt) = (acct.jwt.clone(), acct.refresh_token.clone());

    let res = crate::device_proxy::local_capture::capture_from_local(state);
    if res.is_err() {
        return false; // 非 Windows 或解密失败：维持原语义
    }
    let reloaded = crate::vault::load_accounts(state);
    let Some(acct) = reloaded
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id))
    else {
        return false;
    };
    if acct.jwt == old_jwt && acct.refresh_token == old_rt {
        return false; // 本地登录态无更新：refresh_token 确实失效
    }
    let mut fixed = reloaded;
    if let Some(a) = fixed
        .accounts
        .iter_mut()
        .find(|a| a.user_id.as_deref() == Some(user_id))
    {
        a.refresh_token_invalid = false;
        a.refresh_token_fails = 0;
        a.updated_at = Some(fs_utils::now_iso());
    }
    if crate::vault::save_accounts(state, &mut fixed).is_err() {
        return false;
    }
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!(
            "refresh_token 已失效，但从 TRAE IDE 本地登录态恢复成功 [uid={}]（用户很可能已在 IDE 重新登录）",
            user_id.chars().take(8).collect::<String>()
        ),
    );
    true
}

/// refresh_jwt 核心逻辑（&AppState，供命令与测试探针共用）
pub fn refresh_jwt_impl(state: &AppState, user_id: &str, force: bool) -> Result<String, String> {
    // 并发安全：持锁防止多个并发请求同时 ExchangeToken
    // C7（审查）：into_inner 恢复毒化锁——持锁线程 panic 一次后其余线程仍可继续
    //（map_err 拒绝式处理会让所有账号 JWT 刷新永久失败直到重启）
    let _lock = state
        .jwt_refresh_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // D 短冷却：失败后 60s 内拒绝重试（持锁检查，防并发穿透）
    {
        let cd = REFRESH_COOLDOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = cd.get(user_id) {
            if until.elapsed() < std::time::Duration::from_secs(REFRESH_COOLDOWN_SECS) {
                return Err(format!(
                    "该账号刷新处于冷却期（{}s 内失败过，请稍后重试）",
                    REFRESH_COOLDOWN_SECS
                ));
            }
        }
    }

    // Double-check：持锁后重新读取文件，防止其他线程已刷新
    let mut accounts = crate::vault::load_accounts(state);

    // 401 自愈并发去重（force 路径）：去重窗内该账号刚成功刷新过 → vault 中即最新 JWT，
    // 直接复用不再重复轮换——并发 401 会串行进锁，每次真实轮换都作废上一轮凭证
    if force {
        let recent = LAST_SUCCESS_REFRESH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(user_id)
            .map(|t: &std::time::Instant| t.elapsed());
        if matches!(recent, Some(e) if e < std::time::Duration::from_secs(FORCE_REFRESH_DEDUP_SECS)) {
            if let Some(acct) = accounts
                .accounts
                .iter()
                .find(|a| a.user_id.as_deref() == Some(user_id))
            {
                return Ok(acct.jwt.clone());
            }
        }
    }

    // C 入口拦截：已判定 refresh_token 失效的账号不再发网络请求
    // （此前无效标记仅影响调度，手动/自动刷新仍会持续探测——app.log 实证
    // 「已标记失效」后 19s 内仍 4 连败 + 每次触发 vault 全量加密写盘）
    // 优化 1：失效 ≠ 死亡——先尝试从 TRAE IDE 本地登录态恢复（用户可能已在 IDE
    // 重新登录），恢复成功则清 invalid 继续正常刷新；否则维持原错误。
    let account = {
        let acct = accounts
            .accounts
            .iter()
            .find(|a| a.user_id.as_deref() == Some(user_id))
            .ok_or("账号不存在")?;
        if acct.refresh_token_invalid {
            if try_recover_from_local(state, user_id) {
                // 恢复成功：重读账号数据（invalid 已解除），继续下方惰性门 + 刷新流程
                accounts = crate::vault::load_accounts(state);
                accounts
                    .accounts
                    .iter()
                    .find(|a| a.user_id.as_deref() == Some(user_id))
                    .ok_or("账号不存在")?
            } else {
                return Err(
                    "refresh_token 已失效，需重新 OAuth 登录（已尝试从 TRAE 客户端本地登录态恢复，未找到更新的登录态）"
                        .to_string(),
                );
            }
        } else {
            acct
        }
    };

    // 惰性刷新门（优化 2，force=false 时生效）：判定抽为纯函数 lazy_refresh_needed
    //（含边界语义：exp 缺失放行、rt 临期续命）。ExchangeToken 会轮换 refresh_token，
    // 工具侧续期即会使 TRAE IDE 持有的旧凭证失效——减少无谓轮换 = 缩小双端互踢冲突面。
    // JWT 已被服务端提前吊销（exp 仍远）时此门放不住，需由调用方传 force=true；
    // 手动刷新按钮保持强制语义。
    if !force
        && !lazy_refresh_needed(
            &account.jwt,
            account.refresh_token_expires_at,
            chrono::Utc::now().timestamp(),
        )
    {
        let remain_h = jwt::parse(&account.jwt)
            .exp_timestamp
            .map(|exp| (exp - chrono::Utc::now().timestamp()) as f64 / 3600.0)
            .unwrap_or(0.0);
        return Err(format!(
            "JWT 剩余有效期 {:.1} 小时，暂无需刷新（如需立即刷新请使用手动刷新按钮）",
            remain_h
        ));
    }

    // 预对齐（issue #201）：发起 ExchangeToken 前，先从 TRAE IDE 本地登录态捕获最新 JWT。
    // 背景：IDE 自身会定期续期并轮换 refresh_token（issue #126 复盘），IDE 每轮换一次，
    // vault 中的旧 rt 即被服务端作废——这正是「48h 窗口内刷新失败(20101)」的主因。
    // capture 通路只回写 JWT 不带 rt（update_account_jwt 不传 refresh_token），因此做两层补救：
    //   a) IDE JWT 更新且余量 >48h：直接沿用 IDE 凭证，免 ExchangeToken 免轮换（缩小互踢冲突面）；
    //   b) IDE JWT 更新但余量 ≤48h：vault 至少持有 IDE 最新 JWT（可继续服务签到），
    //      再尝试 ExchangeToken（rt「可能轮换」，试了才知道；失败则如实置 invalid，
    //      交由 try_recover_from_local / 重新 OAuth 登录恢复）。
    // 防降级由 update_account_jwt_and_refresh 内置（新 exp ≤ 旧 exp 跳过 JWT），不会写回更旧凭证。
    // 预对齐可能整体替换 accounts（capture 已回写 IDE 最新 JWT），需在借用结束后写回；
    // adopted（沿用免轮换）则提前 return，不触碰内存 accounts。
    // 结构说明（issue #201 复审#5）：post_capture 延迟写回是借用约束必需（account
    // 借用自 accounts，存活期不能重赋值）；日志数据在分支内直接取用，不设载体变量
    let mut adopted_jwt: Option<String> = None;
    let mut post_capture: Option<AccountsFile> = None;
    let capture_result = crate::device_proxy::local_capture::capture_from_local(state);
    if let Err(e) = &capture_result {
        // 复审#3：capture 失败不再静默（Windows 内部目录失败仅进 proxy.log，非 Windows
        // 恒 Err），app.log 补一条，排障时可区分「捕获失败」与「IDE 凭证未更新」
        fs_utils::app_log(&state.data_dir, &format!("预对齐: 本地捕获失败: {e}"));
    }
    if capture_result.is_ok() {
        let fresh = crate::vault::load_accounts(state);
        if let Some(a) = fresh
            .accounts
            .iter()
            .find(|a| a.user_id.as_deref() == Some(user_id))
        {
            let ide_exp = jwt::parse(&a.jwt).exp_timestamp;
            let vault_exp = jwt::parse(&account.jwt).exp_timestamp;
            let ide_newer = match (vault_exp, ide_exp) {
                (Some(old), Some(new)) => new > old,
                (None, Some(_)) => true,
                _ => false,
            };
            if ide_newer {
                let remain_secs = ide_exp.unwrap_or(0) - chrono::Utc::now().timestamp();
                let remain_h = remain_secs as f64 / 3600.0;
                let a_name = a.name.clone();
                let ide_jwt = a.jwt.clone();
                if !force && remain_secs > TRAE_LAZY_REFRESH_MIN_SECS {
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!("预对齐 [{a_name}]: IDE 本地 JWT 更新（余量 {remain_h:.1}h），沿用免轮换（issue #201）"),
                    );
                    adopted_jwt = Some(ide_jwt);
                } else {
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!("预对齐 [{a_name}]: IDE 本地 JWT 更新（余量 {remain_h:.1}h），以 IDE 最新 JWT 继续刷新（issue #201）"),
                    );
                }
            }
        }
        // 审查修复（2026-11-18）：capture 已对全账号回写 IDE 最新 JWT，无论本账号
        // adopted 还是继续 ExchangeToken，都必须以 capture 后的 vault 现值替换
        // pre-capture 快照——否则 ExchangeToken 成功后的整体 save_accounts 会
        // 回滚其他账号的凭证回写（复活 issue #201 要防的旧凭证问题）。
        // capture 自带防降级（新 exp ≤ 旧 exp 跳过 JWT），本账号取 fresh 无回退风险；
        // ide_newer=false 时 fresh 与快照对本账号等价，对其他账号则保住回写。
        post_capture = Some(fresh);
    }
    if let Some(fresh) = post_capture {
        accounts = fresh;
    }
    // adopted（IDE JWT 余量充足沿用免轮换）：提前返回，跳过 ExchangeToken 免轮换。
    // 审查修复（2026-11-18，验证员双确认 major）：沿用路径的 JWT 同样「刚从 IDE 抓取、
    // 必然有效」，完整刷新路径的三件收尾缺一不可——
    //   a) SessionDead 等冷却解冻：renew_due_accounts_impl 对冷却账号不过滤，本路径是
    //      冷却账号的唯一续期出口，不解冻则签到调度永久跳过（401 打上的永久冷却无自救）；
    //   b) refresh_token_fails/invalid/auth_saved_at 复位：capture 通路不清理 invalid
    //      标记（见上方 L1857 注释），不解除则 UI 恒显「已失效」误导用户；
    //   c) LAST_SUCCESS_REFRESH：401 自愈 force 去重窗口依赖，缺失则同窗内重复全量刷新。
    // 三步各自尽力而为（失败仅落日志），不阻断返回：JWT 已抓取成功，回滚无收益
    if let Some(adopted) = adopted_jwt {
        let reset_name = {
            let mut fresh = crate::vault::load_accounts(state);
            let found = fresh
                .accounts
                .iter_mut()
                .find(|a| a.user_id.as_deref() == Some(user_id))
                .map(|a| {
                    a.refresh_token_fails = 0;
                    a.refresh_token_invalid = false;
                    a.auth_saved_at = Some(fs_utils::now_iso());
                    a.name.clone()
                });
            if let Err(e) = crate::vault::save_accounts(state, &mut fresh) {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("预对齐: adopted 状态复位落盘失败: {e}"),
                );
            }
            found
        };
        // 记录成功刷新时刻：供 401 自愈 force 路径并发去重（与完整刷新路径同义）
        LAST_SUCCESS_REFRESH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(user_id.to_string(), std::time::Instant::now());
        // 冷却自动解冻：同完整刷新路径（持 ACCOUNT_COOLDOWNS_LOCK 叶子锁；
        // 失败留痕 app_log 持锁执行——纯文件 IO 不取共享锁，无锁序风险）
        let thaw_entry = {
            let _g = crate::store::docs::ACCOUNT_COOLDOWNS_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut cd: AccountCooldownsFile =
                match crate::store::docs::account_cooldowns_load_checked(&crate::store::db(&state.data_dir)) {
                    Ok(d) => d,
                    Err(e) => {
                        // 严格版 fail-closed（审查修复）：读失败放弃解冻写（宽松版
                        // 空基线覆写会整表丢失冷却条目），仅留痕
                        fs_utils::app_log(
                            &state.data_dir,
                            &format!("预对齐: adopted 冷却解冻前读取失败（{e}），本次跳过"),
                        );
                        return Ok(adopted);
                    }
                };
            let removed = cd.cooldowns.remove(user_id);
            if removed.is_some() {
                cd.updated_at = Some(fs_utils::now_iso());
                if let Err(e) = crate::store::docs::account_cooldowns_save(
                    &crate::store::db(&state.data_dir),
                    &cd,
                ) {
                    fs_utils::app_log(
                        &state.data_dir,
                        &format!("预对齐: adopted 冷却解冻落盘失败: {e}"),
                    );
                }
            }
            removed
        };
        if let (Some(name), Some(entry)) = (reset_name, thaw_entry) {
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "JWT 刷新成功自动解冻 [{}]（原冷却类型={}，IDE JWT 沿用路径）",
                    name, entry.error_type
                ),
            );
        }
        return Ok(adopted);
    }
    // 预对齐可能整体替换了 accounts（capture 已回写 IDE 最新 JWT），重新绑定当前账号
    let account = accounts
        .accounts
        .iter()
        .find(|a| a.user_id.as_deref() == Some(user_id))
        .ok_or("账号不存在")?;

    let refresh_token = account
        .refresh_token
        .as_ref()
        .filter(|s| !s.is_empty())
        .ok_or("该账号无 refresh_token，无法自动刷新")?
        .clone();

    // 调用 ExchangeToken（2026-09-16 协议迁移：固化协议 DeviceProof 主变体 +
    // 旧协议兜底探测；仅旧形态数字 code != 0 判为服务端明确拒绝——
    // 旧实现 unwrap_or(-1) 会把无 code 字段的异构响应误判为拒绝，第 1 次即误标失效）
    // issue #76/#110：按账号绑定设备匹配凭证做 DeviceProof（登录回写 device_map 后
    // 与登录设备同源）；凭证三级匹配（pending → 本机真实凭证 → device_map 反查
    // per-uid synthetic）未命中时不再兜底首个凭证（防设备漂移），走无凭证变体如实
    // 报错——存量共享伪设备账号若三级均未命中，刷新将降级为旧协议变体，建议重新
    // OAuth 登录轮换设备凭证
    let bound_device = resolve_device(state, user_id).device_id;
    let exchange = crate::commands::oauth::exchange_token_refresh(
        state,
        &refresh_token,
        Some(&bound_device),
    );
    let (new_access_token, new_refresh_token, body) = match exchange {
        Ok(t) => t,
        Err(e) => {
            let err = format!("ExchangeToken 失败: {}", e.msg);
            // B 判定收窄：仅服务端明确拒绝才立即置 invalid（旧形态数字 code != 0，
            // 或火山信封 20101「refresh token is invalid」，见 oauth::refresh_token_rejected）；
            // 网络/解析/设备协议级失败走 rejected=false 只计数——**无「连续 N 次升级为
            // invalid」逻辑**（失效判定一律以服务端明确否定为准，避免网络抖动把可用凭证标死）
            record_refresh_failure(state, user_id, e.server_rejected, &err);
            // D 失败进入冷却
            REFRESH_COOLDOWN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(user_id.to_string(), std::time::Instant::now());
            return Err(err);
        }
    };

    // 提取新 refresh_token（可能轮换）——已在 exchange_token_refresh 内宽容提取

    // 验证新 accessToken 的 user_id 一致
    let new_jwt_full = if new_access_token.starts_with("Cloud-IDE-JWT ") {
        new_access_token.to_string()
    } else {
        format!("Cloud-IDE-JWT {}", new_access_token)
    };
    let new_info = jwt::parse(&new_jwt_full);
    if let Some(ref new_uid) = new_info.user_id {
        if new_uid.as_str() != user_id {
            // 换发 token 归属他人：refresh_token 已不可信，立即置 invalid（F-78 批次 3）
            let err = format!(
                "刷新后 user_id 不匹配: 期望={}, 实际={}",
                user_id, new_uid
            );
            record_refresh_failure(state, user_id, true, &err);
            // D：异常 token 同样进入冷却
            REFRESH_COOLDOWN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(user_id.to_string(), std::time::Instant::now());
            return Err(err);
        }
    }

    // 原子写回
    let log_name = {
        let account = accounts
            .accounts
            .iter_mut()
            .find(|a| a.user_id.as_deref() == Some(user_id))
            .ok_or("账号不存在")?;
        account.jwt = new_jwt_full.clone();
        if let Some(rt) = new_refresh_token {
            account.refresh_token = Some(rt);
        }
        account.updated_at = Some(fs_utils::now_iso());
        // 刷新成功：生命周期计数清零、失效标记解除（F-78 批次 3）
        account.refresh_token_fails = 0;
        account.refresh_token_invalid = false;
        account.auth_saved_at = Some(fs_utils::now_iso());
        // 若响应携带 refresh_token 过期时间则更新（兼容秒/毫秒两种时间戳）
        // 审查补充（issue #201 复审#1）：key 列表源自 Buddy/Qoder 类推，dig 未命中时
        // 落一条顶层键清单日志，便于用真实日志实测校准（与 oauth.rs 登录路径同源）
        let rt_exp = crate::fs_utils::dig(
            &body,
            &[
                "RefreshExpireAt",
                "refresh_token_expires_at",
                "refresh_expires_at",
                "refreshTokenExpiresAt",
                "refresh_expires_at_ms",
            ],
        )
        .and_then(|v| v.as_i64());
        if let Some(exp) = rt_exp {
            account.refresh_token_expires_at =
                Some(if exp > 10_000_000_000 { exp / 1000 } else { exp });
        } else if body.is_object() {
            let top_keys: Vec<&str> = body
                .as_object()
                .map(|m| m.keys().map(String::as_str).collect())
                .unwrap_or_default();
            if !top_keys.is_empty() {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!(
                        "[ExchangeToken-exchange键清单] {} 未命中 rt 过期字段，响应顶层键: {top_keys:?}",
                        account.name
                    ),
                );
            }
        }
        account.name.clone()
    };
    // 审查修复（2026-11-20，High，issue #201 窗口补齐）：2026-11-18 修复只覆盖了
    // capture 窗口——`accounts` 在 capture 后重读一次，随后 ExchangeToken（网络调用，
    // 秒级）期间 device_proxy 自动捕获 / OAuth 登录 / 他进程续期仍可能向 vault 写入
    // 其他账号新凭证，整文件保存旧快照会回滚这些写入（旧凭证复活）。
    // 写回前重读最新 vault，仅把本账号刚换发的凭证字段合并进最新视图；
    // 本账号已被并发移除时跳过写回（复活已删除账号无意义）。
    {
        let mut fresh = crate::vault::load_accounts(state);
        let merged = match fresh
            .accounts
            .iter_mut()
            .find(|a| a.user_id.as_deref() == Some(user_id))
        {
            Some(a) => {
                if let Some(cur) = accounts
                    .accounts
                    .iter()
                    .find(|x| x.user_id.as_deref() == Some(user_id))
                {
                    a.jwt = cur.jwt.clone();
                    a.refresh_token = cur.refresh_token.clone();
                    a.updated_at = cur.updated_at.clone();
                    a.refresh_token_fails = cur.refresh_token_fails;
                    a.refresh_token_invalid = cur.refresh_token_invalid;
                    a.auth_saved_at = cur.auth_saved_at.clone();
                    a.refresh_token_expires_at = cur.refresh_token_expires_at;
                }
                true
            }
            None => {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("预对齐/刷新 [{user_id}]: 本账号已被并发移除，跳过凭证写回"),
                );
                false
            }
        };
        if merged {
            crate::vault::save_accounts(&state, &mut fresh)?;
        }
    }
    // 记录成功刷新时刻：供 401 自愈 force 路径并发去重（FORCE_REFRESH_DEDUP_SECS 窗内复用）
    LAST_SUCCESS_REFRESH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(user_id.to_string(), std::time::Instant::now());

    // 自动解冻（含 SessionDead）：新 JWT 刚从 ExchangeToken 换发、必然有效，
    // 此前签到 401 打上的 SessionDead 永久冷却若不清除，调度会永远跳过该账号
    //（积分刷新式自动解冻仅对非凭证/设备级类型生效，排除口径见 refresh_remaining_credits）
    // C4/C8（审查）：冷却整表读改写持 ACCOUNT_COOLDOWNS_LOCK（叶子锁），与
    // 签到写方/手动清理命令互斥；app_log 在锁外执行
    let thaw_entry = {
        let _g = crate::store::docs::ACCOUNT_COOLDOWNS_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 严格版（审查修复，采 main）：读失败上抛放弃解冻写——宽松版空基线覆写会整表丢失冷却
        let mut cd: AccountCooldownsFile =
            crate::store::docs::account_cooldowns_load_checked(&crate::store::db(&state.data_dir))?;
        // DeviceSigned 不解冻（审查修复 M3，保 mac）：设备级当日去重与凭证无关（换发仍用
        // 同一 bound_device），解冻只会形成「解冻→重试→再冷却」横跳，等次日
        // 00:05 自然到期；SessionDead/AuthRejected 为凭证级，续期正是恢复路径
        let is_device_signed = cd
            .cooldowns
            .get(user_id)
            .map_or(false, |e| e.error_type == "DeviceSigned");
        let removed = if is_device_signed {
            None
        } else {
            cd.cooldowns.remove(user_id)
        };
        if removed.is_some() {
            cd.updated_at = Some(fs_utils::now_iso());
            crate::store::docs::account_cooldowns_save(&crate::store::db(&state.data_dir), &cd)?;
        }
        removed
    };
    if let Some(entry) = thaw_entry {
        fs_utils::app_log(
            &state.data_dir,
            &format!("JWT 刷新成功自动解冻 [{}]（原冷却类型={}）", log_name, entry.error_type),
        );
    }

    crate::fs_utils::app_log(
        &state.data_dir,
        &format!(
            "JWT 自动刷新成功 [{}]: 新 exp={}",
            log_name,
            new_info
                .exp_hours
                .map(|h| format!("{:.1}h", h))
                .unwrap_or_else(|| "?".to_string())
        ),
    );

    Ok(new_jwt_full)
}

/// Trae JWT 定时批量续期（issue #27，调度器 `trae-renew` / `--task-run trae-renew` 共用）：
/// 遍历 vault 全账号，对「有 refresh_token 且未判失效且 lazy_refresh_needed（JWT 剩余
/// ≤48h 或 refresh_token 临期）」的账号逐个惰性刷新。复用 refresh_jwt_impl 全部防护
/// （并发锁/冷却/轮换写回/user_id 校验/失效标记），本函数只做批量编排，串行执行。
///
/// 返回计数 JSON；仅当发起过刷新且全部失败时返回 Err（调度器 30 分钟后重试），
/// invalid-only 等永久性失败计 skipped——避免无网络请求的本地错误整日重试刷日志。
pub fn renew_due_accounts_impl(state: &AppState) -> Result<serde_json::Value, String> {
    let accounts = crate::vault::load_accounts(state);
    let now_ts = chrono::Utc::now().timestamp();
    let (mut refreshed, mut skipped, mut no_rt, mut failed) = (0u32, 0u32, 0u32, 0u32);
    let mut details: Vec<String> = Vec::new();
    for a in &accounts.accounts {
        let Some(uid) = a.user_id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let has_rt = a.refresh_token.as_ref().map(|s| !s.is_empty()).unwrap_or(false);
        if !has_rt {
            no_rt += 1; // 本机捕获/导入账号：无刷新前提（UI 已有「无 RT」徽标提示）
            continue;
        }
        // invalid 账号不在此跳过：交给 refresh_jwt_impl 入口拦截处理——其内部先尝试
        // 从 TRAE IDE 本地登录态恢复（用户可能已重新登录），恢复失败才报「已失效」
        //（不发网络请求，仅读本地文件）；renew 按错误文案归入 skipped，无重试风暴
        if !lazy_refresh_needed(&a.jwt, a.refresh_token_expires_at, now_ts) {
            skipped += 1; // JWT 剩余 >48h 且 rt 未临期：不轮换 = 缩小 IDE 互踢冲突面
            continue;
        }
        // force=false：与惰性门双保险（候选与判定之间状态可能变化）
        match refresh_jwt_impl(state, uid, false) {
            Ok(_) => refreshed += 1,
            Err(e) if e.contains("已失效") => {
                skipped += 1;
                details.push(format!("[{}] {}", a.name, e));
            }
            Err(e) => {
                failed += 1;
                details.push(format!("[{}] {}", a.name, e));
            }
        }
    }
    let v = serde_json::json!({
        "ok": failed == 0,
        "refreshed": refreshed,
        "skipped": skipped,
        "no_refresh_token": no_rt,
        "failed": failed,
        "details": details,
    });
    if failed > 0 && refreshed == 0 {
        Err(serde_json::to_string(&v).unwrap_or_default())
    } else {
        Ok(v)
    }
}

/// 记录一次 refresh_token 刷新失败（F-78 批次 3 生命周期管理）：
/// 服务端明确拒绝（code != 0 / user_id 不匹配）→ 递增计数并立即置 refresh_token_invalid=true，
/// 供调度与 UI 提前规避（原实现只能等签到 401 才暴露）；网络/解析类失败仅计数不置失效
///（调度 30 分钟重试会快速累计 3 次，若计入会把一过性网络故障误判为 refresh_token 不可用）。
/// 刷新成功在 refresh_jwt_impl 写回时清零；重新 OAuth 登录亦会重置（commands/oauth.rs）。
/// 调用方持有 jwt_refresh_lock，无并发写竞争。
fn record_refresh_failure(state: &AppState, user_id: &str, rejected: bool, err_msg: &str) {
    let mut accounts = crate::vault::load_accounts(state);
    let Some(acct) = accounts
        .accounts
        .iter_mut()
        .find(|a| a.user_id.as_deref() == Some(user_id))
    else {
        return;
    };
    // 网络/解析类失败（rejected=false）：计数但不触发失效（区分服务端明确拒绝）
    if !rejected {
        acct.refresh_token_fails = acct.refresh_token_fails.saturating_add(1);
        acct.updated_at = Some(fs_utils::now_iso());
        let (name, fails) = (acct.name.clone(), acct.refresh_token_fails);
        if let Err(e) = crate::vault::save_accounts(state, &mut accounts) {
            fs_utils::app_log(&state.data_dir, &format!("refresh_token 失败计数写入失败: {e}"));
        }
        fs_utils::app_log(
            &state.data_dir,
            &format!(
                "[{}] refresh_token 刷新失败（网络类，不计失效）第 {} 次: {}",
                name, fails, err_msg
            ),
        );
        return;
    }
    acct.refresh_token_fails = acct.refresh_token_fails.saturating_add(1);
    acct.refresh_token_invalid = true;
    acct.updated_at = Some(fs_utils::now_iso());
    let (name, fails, invalid) =
        (acct.name.clone(), acct.refresh_token_fails, acct.refresh_token_invalid);
    if let Err(e) = crate::vault::save_accounts(state, &mut accounts) {
        fs_utils::app_log(&state.data_dir, &format!("refresh_token 失败计数写入失败: {e}"));
    }
    fs_utils::app_log(
        &state.data_dir,
        &format!(
            "refresh_token 刷新失败 [{}] 连续第 {} 次{}: {}",
            name,
            fails,
            if invalid {
                "（已标记失效，需重新 OAuth 登录）"
            } else {
                ""
            },
            err_msg
        ),
    );
}

// ---------------- 内部工具 ----------------

/// 构建账号视图（聚合 JWT / 分组 / 设备 / 积分 / 今日签到 / 冷却状态 / 套餐身份）。
pub fn build_account_views(state: &AppState) -> Vec<AccountView> {
    let accounts = crate::vault::load_accounts(&state);
    let groups: GroupsFile = crate::store::docs::groups_load(&crate::store::db(&state.data_dir));
    let device_map: DeviceMap = crate::store::docs::device_map_load(&crate::store::db(&state.data_dir));
    let credits: CreditsFile = crate::store::docs::credits_history_load(&crate::store::db(&state.data_dir));
    let rc: RemainingCreditsFile = crate::store::docs::remaining_credits_load(&crate::store::db(&state.data_dir));
    let cd: AccountCooldownsFile = crate::store::docs::account_cooldowns_load(&crate::store::db(&state.data_dir));
    let pay: crate::commands::trae_apps::PayStatusFile =
        crate::store::docs::pay_status_load(&crate::store::db(&state.data_dir));
    let summary: CheckinSummary = crate::store::db(&state.data_dir).kv_get("checkin_summary");
    let summary_today = summary
        .time
        .as_ref()
        .map(|t| t.starts_with(&fs_utils::today_prefix()))
        .unwrap_or(false);
    // 「今日已签」判定（issue #24）：仅 ok==true（claim_ok / skip_already）算已签。
    // 旧条件 ok || (action != "fail" && !action.is_empty()) 会把失败的 claim 记录
    // （ok=false, action="claim"）误判为已签 → 状态误报 + 手动签到被跳过规则过滤。
    // 匹配键用 user_id（与账号视图同源于 JWT），旧记录缺 user_id 时回退按 name。
    let mut checked_uids: std::collections::HashSet<String> = Default::default();
    let mut checked_names: std::collections::HashSet<String> = Default::default();
    if summary_today {
        for r in &summary.results {
            if !r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            if let Some(u) = r
                .get("user_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                checked_uids.insert(u.to_string());
            }
            if let Some(n) = r.get("name").and_then(|v| v.as_str()) {
                checked_names.insert(n.to_string());
            }
        }
    }

    let now_ts = chrono::Local::now().timestamp();
    // 客户端快照 sidecar（profiles_trae/<uid>.meta.json）：保存时间 + 最近一次切换验证失败
    let profiles_dir = crate::switcher::profile::profile_for(
        crate::switcher::TargetApp::Trae,
        &state.data_dir,
    )
    .profiles_dir;
    let tag_map = crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir));
    // 积分快照文件级采集时间（issue #261）：文件级对全体账号生效且循环内不变，
    // 提升到循环外只解析一次（与池装配同一 parse_ts_loose 宽容解析，
    // 历史无偏移裸串也可解析）；None = 从未刷新过积分快照
    let credits_fetched_at = rc.updated_at.as_deref().and_then(fs_utils::parse_ts_loose);
    let mut out = Vec::new();
    for a in &accounts.accounts {
        let uid = a
            .user_id
            .clone()
            .or_else(|| jwt::parse(&a.jwt).user_id.clone())
            .unwrap_or_default();
        let info = jwt::parse(&a.jwt);
        let group_id = groups.membership.get(&uid).cloned();
        // 取该账号最近日期的积分记录（credits_history.json 按日期追加，可能多条）；
        // 同日期取较大值，跨日期取较新日期，避免展示历史峰值而非当前余额。
        let credits_val = {
            let mut best: Option<(String, i64)> = None;
            for r in &credits.records {
                if r.user_id != uid {
                    continue;
                }
                match &best {
                    None => best = Some((r.date.clone(), r.credits)),
                    Some((d, c)) => {
                        if r.date > *d || (r.date == *d && r.credits > *c) {
                            best = Some((r.date.clone(), r.credits));
                        }
                    }
                }
            }
            best.map(|(_, c)| c)
        };
        let device_mask = device_map
            .get(&uid)
            .map(|d: &DeviceEntry| fs_utils::mask(&d.device_id));
        let checked = if summary_today {
            // 有 uid 严格按 uid 匹配（同名账号不互吞）；uid 为空才回退按 name
            if uid.is_empty() {
                checked_names.contains(&a.name)
            } else {
                checked_uids.contains(&uid)
            }
        } else {
            false
        };
        // 冷却状态：until > now 表示仍在冷却中（SessionDead 的 until=9999999999 始终 > now）
        let (cd_type, cd_until, cd_reason) = if let Some(entry) = cd.cooldowns.get(&uid) {
            if entry.until > now_ts && !entry.error_type.is_empty() {
                (
                    Some(entry.error_type.clone()),
                    Some(entry.until),
                    if entry.reason.is_empty() { None } else { Some(entry.reason.clone()) },
                )
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };
        let has_rt = a
            .refresh_token
            .as_ref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        // 自动刷新条件：有 refresh_token 且 JWT 24h 内过期或已过期
        let need_refresh = has_rt
            && info
                .exp_hours
                .map(|h| h <= 24.0)
                .unwrap_or(true);
        // JWT 归属一致性（issue #55）：user_id 与 JWT data.id 均非空且不同 → 警示。
        // user_id 为空时视图 uid 本就回退 JWT id（既有语义），不算 mismatch
        let raw_user_id = a.user_id.clone().unwrap_or_default();
        let jwt_uid = info.user_id.clone();
        let jwt_uid_mismatch = !raw_user_id.is_empty()
            && jwt_uid
                .as_deref()
                .map(|j| !j.is_empty() && j != raw_user_id)
                .unwrap_or(false);
        // 客户端快照健康度：无 sidecar = 无快照；verifyFailedAtMs = 上次切换未确认登录
        let (snapshot_saved_at_ms, snapshot_verify_failed_at_ms) =
            crate::switcher::icube::read_snapshot_sidecar(&profiles_dir, &uid);
        out.push(AccountView {
            user_id: uid.clone(),
            name: a.name.clone(),
            group_id,
            // 审查 P1：列表/导出视图不再下发完整 JWT，仅掩码展示；
            // 需要完整凭据的场景（编辑回填）走 account_get_jwt 按需获取
            jwt: fs_utils::mask_secret(&a.jwt),
            jwt_exp_hours: info.exp_hours,
            jwt_exp_timestamp: info.exp_timestamp,
            checked_today: Some(checked),
            credits: credits_val,
            remaining_credits: rc.credits.get(&uid).copied(),
            device_id_masked: device_mask,
            cooldown_type: cd_type,
            cooldown_until: cd_until,
            cooldown_reason: cd_reason,
            has_refresh_token: has_rt,
            jwt_auto_refresh: need_refresh,
            credits_expire_at: rc.expire_times.get(&uid).copied(),
            general_credits: rc.general.get(&uid).copied(),
            work_credits: rc.work.get(&uid).copied(),
            total_credits: rc.total_limit.get(&uid).copied(),
            pay_identity: pay
                .statuses
                .get(&uid)
                .map(|p| p.identity_str.clone()),
            membership_expire: rc.membership_expire.get(&uid).copied(),
            membership_next_billing: rc.membership_next_billing.get(&uid).copied(),
            // 积分包明细（无缓存为空数组 → 前端回退账号级汇总口径）
            credit_packs: rc.packs.get(&uid).cloned().unwrap_or_default(),
            // refresh_token 生命周期（F-78 批次 3）：过期时间/连续失败次数/失效标记
            refresh_token_expires_at: a.refresh_token_expires_at,
            refresh_token_fails: a.refresh_token_fails,
            refresh_token_invalid: a.refresh_token_invalid,
            auth_saved_at: a.auth_saved_at.clone(),
            snapshot_saved_at_ms,
            snapshot_verify_failed_at_ms,
            jwt_uid_mismatch,
            jwt_uid,
            // 共享标签（account_tags 表联表填充，不落账号持久化结构，D3）
            tags: tag_map.get(&uid).cloned().unwrap_or_default(),
            credits_fetched_at,
        });
    }
    out
}

/// 根据 scope 解析目标 user_id 列表。
pub fn resolve_user_ids(
    state: &AppState,
    scope: &str,
    selected: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    let views = build_account_views(state);
    match scope {
        "all" => Ok(views.into_iter().map(|v| v.user_id).collect()),
        s if s.starts_with("group:") => {
            let gid = &s["group:".len()..];
            Ok(views
                .into_iter()
                .filter(|v| v.group_id.as_deref() == Some(gid))
                .map(|v| v.user_id)
                .collect())
        }
        "selected" => Ok(selected.unwrap_or_default()),
        _ => Err("未知的执行范围".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// derive_device 必须与 auto_checkin.py `get_device_for`（gen=2）产出完全一致，
    /// 否则 Rust 积分请求与 Python 签到请求的设备指纹漂移，新 JWT 会被服务端 401。
    /// 期望值由 python -c 调用 auto_checkin.get_device_for 实测得出（2026-09-11）。
    #[test]
    fn test_derive_device_matches_python() {
        let dev = derive_device("2117003799429594");
        assert_eq!(dev.device_id, "924145245134852");
        assert_eq!(
            dev.market_user_id.as_deref(),
            Some("6955401e-d035-4d36-94f7-3d747b751147")
        );
        assert_eq!(
            dev.session_id.as_deref(),
            Some("93a43272d6671b20fe2391827aa2954272ccbc253ccc197d9bbae6060dee5b03")
        );
    }

    #[test]
    fn test_derive_device_stable_and_fmt() {
        let a = derive_device("12345");
        let b = derive_device("12345");
        assert_eq!(a.device_id, b.device_id);
        assert_eq!(a.device_id.len(), 15);
        assert!(a.device_id.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(a.session_id.unwrap().len(), 64);
        // UUID v4 格式与版本/变体位
        let mu = a.market_user_id.unwrap();
        assert_eq!(mu.len(), 36);
        assert_eq!(&mu[14..15], "4");
        assert!(matches!(&mu[19..20], "8" | "9" | "a" | "b"));
    }

    // ── parse_credit_stats 通用/Work 到期口径（issue #28）───────────────────

    /// 构造积分包 JSON（credits_limit/usage/product_id/expire_time，字段层级与 API 实测一致）
    fn pack(product_id: i64, limit: f64, used: f64, expire: Option<i64>) -> serde_json::Value {
        serde_json::json!({
            "expire_time": expire,
            "usage": {"credits_amount": used},
            "entitlement_base_info": {
                "product_id": product_id,
                "quota": {"credits_limit": limit}
            }
        })
    }

    const NOW_TS: i64 = 1_800_000_000;

    #[test]
    fn parse_credit_stats_general_expire_ignores_work_pack() {
        // issue #28 核心：Work 包（209）先到期不得污染通用积分调度口径
        let stats = parse_credit_stats(
            &[
                pack(208, 100.0, 10.0, Some(NOW_TS + 86_400)),
                pack(209, 50.0, 0.0, Some(NOW_TS + 3_600)),
            ],
            NOW_TS,
        );
        assert_eq!(stats.earliest_expire, Some(NOW_TS + 3_600));
        assert_eq!(stats.general_earliest_expire, Some(NOW_TS + 86_400));
        assert_eq!(stats.general, 90.0);
        assert_eq!(stats.work, 50.0);
    }

    #[test]
    fn parse_credit_stats_only_work_expiring_leaves_general_none() {
        // 通用包长期有效 + Work 包临期：通用调度口径应为 None（无到期约束）
        let stats = parse_credit_stats(
            &[
                pack(208, 100.0, 10.0, None),
                pack(209, 50.0, 0.0, Some(NOW_TS + 60)),
            ],
            NOW_TS,
        );
        assert_eq!(stats.earliest_expire, Some(NOW_TS + 60));
        assert_eq!(stats.general_earliest_expire, None);
    }

    #[test]
    fn parse_credit_stats_excludes_expired_and_drained_packs() {
        // 已用完/已过期的包不参与两个口径的最早到期统计
        let stats = parse_credit_stats(
            &[
                pack(208, 100.0, 100.0, Some(NOW_TS + 60)),
                pack(208, 100.0, 0.0, Some(NOW_TS - 60)),
                pack(208, 80.0, 20.0, Some(NOW_TS + 120)),
            ],
            NOW_TS,
        );
        assert_eq!(stats.earliest_expire, Some(NOW_TS + 120));
        assert_eq!(stats.general_earliest_expire, Some(NOW_TS + 120));
    }

    #[test]
    fn parse_credit_stats_pack_details_for_expiry_calendar() {
        // 到期日历包级口径：可用包逐包出明细（kind 分类 / 排序 / 长期有效哨兵），
        // 已用完、已过期的包不进明细；7 天内到期 KPI 按包 remaining 累计不再吃账号全量
        let stats = parse_credit_stats(
            &[
                // 长期有效通用包（无 expire_time → 哨兵 4102444800）
                pack(208, 500.0, 100.0, None),
                // 3 天后到期的 Work 包（remaining 30）
                pack(209, 30.0, 0.0, Some(NOW_TS + 3 * 86_400)),
                // 已用完（不进明细）
                pack(208, 100.0, 100.0, Some(NOW_TS + 60)),
                // 已过期（不进明细）
                pack(208, 100.0, 0.0, Some(NOW_TS - 60)),
            ],
            NOW_TS,
        );
        assert_eq!(stats.packs.len(), 2);
        // 按到期时间升序：Work 包在前，长期有效哨兵在后
        assert_eq!(stats.packs[0].kind, "Work");
        assert_eq!(stats.packs[0].remaining, 30.0);
        assert_eq!(stats.packs[0].total, 30.0);
        assert_eq!(stats.packs[0].expire_time, NOW_TS + 3 * 86_400);
        assert_eq!(stats.packs[1].kind, "通用");
        assert_eq!(stats.packs[1].remaining, 400.0);
        assert_eq!(stats.packs[1].total, 500.0);
        assert_eq!(stats.packs[1].expire_time, 4102444800);
        // 来源归类（无 group_name/display_desc → 兜底「积分包」）
        assert_eq!(stats.packs[0].source, "积分包");
    }

    /// 实测探针（默认忽略）：用真实数据目录 + vault 凭据验证积分接口设备指纹修复。
    /// 运行：cargo test probe_credit -- --ignored --nocapture
    /// 注意：应用正在运行时 vault 快照可能被锁，load_accounts 会降级读不到 JWT（探针报错无害）。
    #[test]
    #[ignore]
    fn probe_credit_query_real_accounts() {
        let state = crate::state::AppState::new().expect("构造 AppState 失败");
        let accounts = crate::vault::load_accounts(&state);
        let target = accounts
            .accounts
            .iter()
            .find(|a| a.name == "liu_1676")
            .expect("账号列表中未找到 liu_1676");
        let uid = target.user_id.clone().expect("liu_1676 无 user_id");
        assert!(!target.jwt.trim().is_empty(), "liu_1676 JWT 为空（vault 被锁或未保存）");
        let dev = resolve_device(&state, &uid);
        println!("uid = {}", uid);
        println!("device_id = {} (device_map={})", dev.device_id, state.path("device_map.json").display());
        // 解码 JWT claims（不打印完整 token）：核对 user_id 是否串号、exp 判断时效
        let info = crate::jwt::parse(&target.jwt);
        println!("jwt.user_id = {:?}", info.user_id);
        println!("jwt.exp = {:?}", info.exp_timestamp);
        println!(
            "refresh_token = {}",
            if target.refresh_token.as_deref().map_or(true, |s| s.is_empty()) { "无" } else { "有" }
        );
        match query_ent_packs(&target.jwt, &dev) {
            Ok(list) => println!("RESULT: OK，{} 个积分包（旧 JWT 仍有效）", list.len()),
            Err(e) => {
                println!("STEP1 旧 JWT 查询: FAIL — {}", e);
                // 尝试 refresh_token 自愈：ExchangeToken 换新 JWT 后重试
                match refresh_jwt_impl(&state, &uid, true) {
                    Ok(new_jwt) => {
                        let ni = crate::jwt::parse(&new_jwt);
                        println!(
                            "STEP2 ExchangeToken: OK，新 exp={:?}，重试积分查询...",
                            ni.exp_timestamp
                        );
                        match query_ent_packs(&new_jwt, &dev) {
                            Ok(list) => println!(
                                "RESULT: FIXED — 刷新后查询 OK，{} 个积分包（根因=vault 旧 JWT 被吊销）",
                                list.len()
                            ),
                            Err(e2) => println!("RESULT: STILL FAIL — 刷新后仍失败: {}", e2),
                        }
                    }
                    Err(re) => println!("RESULT: FAIL — refresh_token 也已失效: {}", re),
                }
            }
        }
    }

    // ── 惰性刷新门（lazy_refresh_needed）边界测试 ────────────────────────────
    // 语义：true = 需要刷新；false = 跳过 ExchangeToken（少一次调用 = 少一次
    // refresh_token 轮换 = 缩小双端互踢冲突面）

    /// 基准时刻（固定 now，全部边界相对它推算，不依赖真实时钟）
    const T0: i64 = 1_700_000_000;
    /// 阈值 48h（秒），须与 TRAE_LAZY_REFRESH_MIN_SECS 一致
    const H48: i64 = 48 * 3600;

    /// 构造带指定 exp 的最小 JWT（header.payload.sig 形态；parse 不验签，
    /// payload 为 base64url 无填充编码，含 data.id + exp）
    fn jwt_with_exp(exp: Option<i64>) -> String {
        use base64::Engine as _;
        let payload = match exp {
            Some(e) => format!(r#"{{"data":{{"id":"u-test"}},"exp":{e}}}"#),
            None => r#"{"data":{"id":"u-test"}}"#.to_string(),
        };
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("h.{enc}.s")
    }

    /// JWT 剩余 >48h 且 refresh_token 剩余 >48h：跳过刷新
    #[test]
    fn test_lazy_refresh_needed_fresh_jwt_and_rt_skips() {
        let jwt = jwt_with_exp(Some(T0 + H48 + 3600)); // 剩余 49h
        let rt = Some(T0 + 96 * 3600); // 剩余 96h
        assert!(!lazy_refresh_needed(&jwt, rt, T0));
    }

    /// JWT 剩余恰好 48h：jwt_fresh 为严格大于（> 48h）→ 不算新鲜 → 触发刷新
    #[test]
    fn test_lazy_refresh_needed_jwt_48h_boundary_triggers() {
        let jwt = jwt_with_exp(Some(T0 + H48));
        assert!(lazy_refresh_needed(&jwt, Some(T0 + 96 * 3600), T0));
    }

    /// JWT 剩余不足 48h：触发刷新
    #[test]
    fn test_lazy_refresh_needed_jwt_under_48h_triggers() {
        let jwt = jwt_with_exp(Some(T0 + H48 - 3600)); // 剩余 47h
        assert!(lazy_refresh_needed(&jwt, Some(T0 + 96 * 3600), T0));
    }

    /// JWT 仍新鲜但 refresh_token 临期（< 48h）：提前换发防 rt 失效后无法自愈
    #[test]
    fn test_lazy_refresh_needed_rt_expiring_forces_refresh() {
        let jwt = jwt_with_exp(Some(T0 + 200 * 3600)); // 剩余 200h
        let rt = Some(T0 + H48 - 1); // 剩余 48h - 1s
        assert!(lazy_refresh_needed(&jwt, rt, T0));
    }

    /// refresh_token 剩余恰好 48h：rt_expiring 为严格小于（< 48h）→ 不算临期，不触发
    #[test]
    fn test_lazy_refresh_needed_rt_48h_boundary_no_trigger() {
        let jwt = jwt_with_exp(Some(T0 + 200 * 3600));
        assert!(!lazy_refresh_needed(&jwt, Some(T0 + H48), T0));
    }

    /// JWT exp 缺失或 token 损坏：解析不出 exp_timestamp → 保守触发刷新
    #[test]
    fn test_lazy_refresh_needed_missing_exp_forces_refresh() {
        assert!(lazy_refresh_needed("not-a-jwt", Some(T0 + 96 * 3600), T0));
        assert!(lazy_refresh_needed(&jwt_with_exp(None), Some(T0 + 96 * 3600), T0));
    }

    /// JWT 已过期（exp - now 为负）：触发刷新
    #[test]
    fn test_lazy_refresh_needed_expired_jwt_triggers() {
        let jwt = jwt_with_exp(Some(T0 - 3600)); // 已过期 1h
        assert!(lazy_refresh_needed(&jwt, Some(T0 + 96 * 3600), T0));
    }

    /// 无 refresh_token 的账号（rt 缺失）：只要 JWT 新鲜就不触发——
    /// rt_expiring 对 None 恒 false，不因缺 rt 而提前刷
    #[test]
    fn test_lazy_refresh_needed_no_rt_not_triggered_early() {
        let jwt = jwt_with_exp(Some(T0 + 49 * 3600));
        assert!(!lazy_refresh_needed(&jwt, None, T0));
    }

    // ── renew_due_accounts_impl 批量续期编排测试（issue #27）───────────────
    // 约束：vault 全局缓存 VAULTS 按 data_dir 分条缓存（load/save_accounts 触碰），
    // 「临期触发刷新」分支会发起真实网络请求——故全部断言共用一个临时目录，且只种
    // 可离线判定的账号（无 rt / 已失效 / JWT 新鲜）；网络刷新成功路径不入单测
    // （联调覆盖）。vault_test_guard 与同文件 ids 导出测试互斥串行（全仓仅此两个
    // 测试触碰 VAULTS）。
    #[test]
    fn test_renew_due_accounts_skip_branches_and_counts() {
        let _vault_guard = crate::vault::vault_test_guard();
        let dir = std::env::temp_dir()
            .join(format!("aiwork_renew_orch_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("data"));
        let state = crate::state::AppState {
            data_dir: dir.clone(),
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            doubao_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        };
        let now = chrono::Utc::now().timestamp();
        let acc = |name: &str, uid: Option<&str>, exp: i64, rt: Option<&str>, invalid: bool| {
            RawAccount {
                name: name.into(),
                user_id: uid.map(|s| s.to_string()),
                jwt: jwt_with_exp(Some(exp)),
                refresh_token: rt.map(|s| s.to_string()),
                // rt 过期时间给足 30 天：确保新鲜账号不因 rt 临期误触发
                refresh_token_expires_at: rt.map(|_| now + 30 * 24 * 3600),
                refresh_token_invalid: invalid,
                ..Default::default()
            }
        };
        let mut f = AccountsFile {
            accounts: vec![
                // JWT 剩余 7 天（>48h）且 rt 未临期 → 惰性门跳过
                acc("fresh", Some("uid-fresh"), now + 7 * 24 * 3600, Some("rt-fresh"), false),
                // JWT 已过期但无 refresh_token → 无法刷新，计 no_refresh_token
                acc("nort", Some("uid-nort"), now - 3600, None, false),
                // 已判失效 → 刷新前拦截，计 skipped 并出明细（不发网络请求）
                acc("invalid", Some("uid-invalid"), now - 3600, Some("rt-invalid"), true),
                // 无 user_id → 无法定位设备/刷新，编排层直接忽略
                acc("nouid", None, now - 3600, Some("rt-nouid"), false),
            ],
        };
        crate::vault::save_accounts(&state, &mut f).unwrap();

        let v =
            serde_json::to_value(renew_due_accounts_impl(&state).unwrap()).unwrap();
        assert_eq!(v["refreshed"], 0, "三种可离线分支均不应调用 ExchangeToken");
        assert_eq!(v["skipped"], 2, "新鲜账号 + 已失效账号计入 skipped");
        assert_eq!(v["no_refresh_token"], 1, "无 rt 账号单列计数");
        assert_eq!(v["failed"], 0);
        assert_eq!(v["ok"], true, "零刷新零失败 = 无事可做的成功");
        let details = v["details"].as_array().unwrap();
        assert!(
            details
                .iter()
                .any(|d| d.as_str().unwrap_or("").contains("invalid")),
            "失效账号应出现在明细中（提示重新 OAuth 登录）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── accounts_export_raw ids 过滤回归（批量导出正确性核心）────────────────
    // 三形态：None=整池（旧行为不变）/ Some(空)=空列表 / 部分命中=仅命中账号且
    // 未命中 id 不外流。凭据全空 → vault 无写入路径（save_accounts 零凭据可写），
    // 离线可跑；vault_test_guard 串行互斥隔离 vault 全局缓存，末尾清理临时目录。
    #[test]
    fn accounts_export_raw_ids_filter_none_empty_partial() {
        // 串行互斥（显式声明消除隐式依赖）：本测试触碰 vault 全局缓存 VAULTS，
        // 与其他 vault 测试经 vault_test_guard 串行，不依赖「凭据全空 + 目录
        // pid 唯一」前提；guard 持有至测试结束。
        let _vault_guard = crate::vault::vault_test_guard();
        let dir = std::env::temp_dir()
            .join(format!("aiwork_export_ids_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let state = crate::state::AppState {
            data_dir: dir.clone(),
            jwt_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            qoder_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            codearts_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            wb_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            buddy_ai_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            doubao_pool_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            group_defs_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        };
        let acc = |name: &str, uid: &str| RawAccount {
            name: name.into(),
            user_id: Some(uid.into()),
            ..Default::default()
        };
        let mut f = AccountsFile {
            accounts: vec![acc("a", "uid-a"), acc("b", "uid-b"), acc("c", "uid-c")],
        };
        crate::vault::save_accounts(&state, &mut f).unwrap();

        // ① None → 整池导出
        let v = accounts_export_raw_impl(&state, None).unwrap();
        assert_eq!(v["accountCount"].as_u64(), Some(3), "ids=None 导出全部账号");
        assert_eq!(v["accounts"].as_array().unwrap().len(), 3);

        // ② Some(空) → 空账号列表（显式空选 = 什么都不导）
        let v = accounts_export_raw_impl(&state, Some(vec![])).unwrap();
        assert_eq!(v["accountCount"].as_u64(), Some(0), "ids=Some([]) 导出空列表");
        assert_eq!(v["accounts"].as_array().unwrap().len(), 0);

        // ③ 部分命中 → 仅命中账号；未命中 id 不外流
        let v = accounts_export_raw_impl(
            &state,
            Some(vec!["uid-a".into(), "uid-c".into(), "uid-gone".into()]),
        )
        .unwrap();
        assert_eq!(
            v["accountCount"].as_u64(),
            Some(2),
            "部分命中：陈旧 id（uid-gone）被过滤，仅命中 a/c"
        );
        let uids: Vec<&str> = v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["userId"].as_str().unwrap_or(""))
            .collect();
        assert!(uids.contains(&"uid-a") && uids.contains(&"uid-c"), "命中账号在列: {uids:?}");
        assert!(!uids.contains(&"uid-b") && !uids.contains(&"uid-gone"), "未命中 id 不外流: {uids:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
