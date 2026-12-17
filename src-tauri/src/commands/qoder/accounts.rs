//! Qoder 账号域（F-80 M1）：账号列表/改名/移除/PAT 导入。
//!
//! 导入通道（§5.4）：M1 实装 **PAT 手工录入**（M0 R-3 侦察结论：CLI token 不明文落盘，
//! IDE 存储本机未生成，PAT 是最可靠且官方认可的通道）。
//! IDE 存储发现（L1）在 R-2/R-8 闭合后接入；MITM（L2）随 device_proxy M2 接入。

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Manager, State};

use crate::fs_utils;
use crate::state::AppState;

use super::common::{account_id_of, load_pool, with_pool_mut, QoderAccount};
use crate::tasks::qoder_common::{self, QoderCreds};

#[derive(Serialize, Clone)]
pub struct QoderAccountView {
    pub id: String,
    pub uid: String,
    pub nickname: String,
    pub phone_masked: String,
    pub plan: String,
    pub credential_source: String,
    pub token_expires_at: Option<i64>,
    pub needs_relogin: bool,
    pub relogin_reason: String,
    pub group_id: String,
    pub note: String,
    pub credits_balance: Option<f64>,
    pub credits_fetched_at: Option<String>,
    /// 最早积分包到期时间（Unix 秒；issue #102 调度口径，随视图下发供前端
    /// 池健康汇总做 expired 归因）
    pub credits_expire_at: Option<i64>,
    /// token store 中有可用凭证
    pub has_credential: bool,
    /// token 种类徽标：pat | client | unknown（脱敏，不含 token 本体）
    pub token_kind: String,
    /// 设备指纹徽标（§5.10：machine_id 前 8 位；None = 尚未回填）
    pub fingerprint: Option<String>,
    /// 完整设备指纹（§5.10；指纹查看弹框数据源）
    pub device_profile: Option<crate::tasks::qoder_device::QoderDeviceProfile>,
    /// IDE 端登录态快照存在（profiles_qoder/<id>/）
    pub has_snapshot: bool,
    /// Qoder Work 端登录态快照存在（profiles_qoder_work/<id>/）
    pub has_snapshot_work: bool,
    /// IDE 快照保存时间 / 最近一次切换未确认登录时间（ms）
    pub snapshot_saved_at_ms: Option<i64>,
    pub snapshot_verify_failed_at_ms: Option<i64>,
    /// Work 快照保存时间 / 最近一次切换未确认登录时间（ms）
    pub snapshot_saved_at_work_ms: Option<i64>,
    pub snapshot_verify_failed_work_at_ms: Option<i64>,
    /// 共享标签 tag id 列表（account_tags 表联表填充，不改账号持久化结构，D3）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

fn account_tags_for(state: &AppState, id: &str) -> Vec<String> {
    tag_map_cached(state).get(id).cloned().unwrap_or_default()
}

/// 全量 uid → tag_ids 映射（一次拉取；列表组装须复用此 map，禁止每账号重查——
/// shared-groups-tags-design.md 风险表明确防 N+1）
fn tag_map_cached(state: &AppState) -> std::collections::HashMap<String, Vec<String>> {
    crate::store::docs::account_tags_map(&crate::store::db(&state.data_dir))
}

fn view_of(
    state: &AppState,
    a: &QoderAccount,
    tokens: &Value,
    tags: Vec<String>,
) -> QoderAccountView {
    let rec = tokens
        .get("tokens")
        .and_then(|t| t.get(&a.id));
    let has_token = rec
        .and_then(|r| r.get("access_token").or_else(|| r.get("accessToken")))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let kind = rec
        .and_then(|r| r.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    // 双端快照健康：IDE 走 icube sidecar，Work 走 electron-root snapshot_meta.json
    let profiles_ide = crate::switcher::profile::profile_for(
        crate::switcher::TargetApp::Qoder,
        &state.data_dir,
    )
    .profiles_dir;
    let profiles_work = crate::switcher::profile::profile_for(
        crate::switcher::TargetApp::QoderWork,
        &state.data_dir,
    )
    .profiles_dir;
    let (snapshot_saved_at_ms, snapshot_verify_failed_at_ms) = {
        let (s, f) = crate::switcher::icube::read_snapshot_sidecar(&profiles_ide, &a.id);
        if s.is_none() && f.is_none() {
            // 3.8.5 审查修复（L2）：主槽 sidecar 缺失时回退 .bak 代际——与 Work 端
            // （下方 96-106）及 has_snapshot 口径对齐，「仅 .bak 存在」时徽标不再静默丢失。
            // 写入侧闭环：icube::mark_snapshot_verify_failed 主槽缺失时回退写
            // `{id}.bak.meta.json`（sidecar 不随 rotate_bak 轮转，经 .bak 恢复场景
            // 的标记必须落回退文件），读取侧此处对称回退
            crate::switcher::icube::read_snapshot_sidecar(
                &profiles_ide,
                &format!("{}.bak", a.id),
            )
        } else {
            (s, f)
        }
    };
    let (snapshot_saved_at_work_ms, snapshot_verify_failed_work_at_ms) = {
        let (s, f) = crate::switcher::electron_root::read_snapshot_meta(&profiles_work, &a.id);
        if s.is_none() && f.is_none() {
            crate::switcher::electron_root::read_snapshot_meta(
                &profiles_work,
                &format!("{}.bak", a.id),
            )
        } else {
            (s, f)
        }
    };
    QoderAccountView {
        id: a.id.clone(),
        uid: a.uid.clone(),
        nickname: a.nickname.clone(),
        phone_masked: a.phone_masked.clone(),
        plan: a.plan.clone(),
        credential_source: a.credential_source.clone(),
        token_expires_at: a.token_expires_at,
        needs_relogin: a.needs_relogin,
        relogin_reason: a.relogin_reason.clone(),
        group_id: a.group_id.clone(),
        note: a.note.clone(),
        credits_balance: a.credits_balance,
        credits_fetched_at: a.credits_fetched_at.clone(),
        // 第四轮审查（D-待核实1→落实）：最早积分包到期时间随视图下发（issue #102
        // 调度口径，池健康汇总前端此前恒按无到期处理）——与 credits_balance 同批
        // 回写，无额外 IO
        credits_expire_at: a.credits_expire_at,
        has_credential: has_token,
        token_kind: kind,
        fingerprint: a
            .device_profile
            .as_ref()
            .filter(|p| !p.machine_id.is_empty())
            // I12：按字符截取，防非 ASCII machine_id 触发字节切片 panic
            .map(|p| p.machine_id.chars().take(8).collect::<String>()),
        device_profile: a.device_profile.clone(),
        has_snapshot: profiles_ide.join(&a.id).is_dir()
            || profiles_ide.join(format!("{}.bak", a.id)).is_dir(),
        has_snapshot_work: profiles_work.join(&a.id).is_dir()
            || profiles_work.join(format!("{}.bak", a.id)).is_dir(),
        snapshot_saved_at_ms,
        snapshot_verify_failed_at_ms,
        snapshot_saved_at_work_ms,
        snapshot_verify_failed_work_at_ms,
        tags,
    }
}

/// 账号列表（含凭证状态；脱敏：只回 kind 徽标不回 token）。
/// 列表前惰性回填设备指纹（§5.10：存量账号幂等补齐，已有不覆盖）。
/// 审查 P3 修复：ensure_pool_profiles（磁盘 IO + RNG）与 vault 回填整体移入
/// spawn_blocking——不占 async worker、不阻塞 UI 线程
#[tauri::command]
pub async fn qoder_accounts_list(state: State<'_, AppState>) -> Result<Vec<QoderAccountView>, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        // P2 审查修复：指纹回填为增强性操作，失败仅记日志降级继续——
        // 只读列表不应被回填失败连带拖垮（I14 同款留痕惯例）
        if let Err(e) = crate::tasks::qoder_device::ensure_pool_profiles(&st) {
            fs_utils::app_log(&st.data_dir, &format!("Qoder 指纹回填失败（已降级，列表继续）: {e}"));
        }
        let accounts = load_pool(&st);
        let tokens = qoder_common::load_token_store(&st);
        // 标签映射一次拉取复用（防 N+1：account_tags_for 逐账号重查全表为审查发现项）
        let tag_map = tag_map_cached(&st);
        Ok(accounts
            .iter()
            .map(|a| view_of(&st, a, &tokens, tag_map.get(&a.id).cloned().unwrap_or_default()))
            .collect())
    })
    .await
    .map_err(|e| format!("账号列表任务失败: {e}"))?
}

/// 改名/备注（nickname 即展示名，可编辑覆盖 userinfo 值）。
/// 账号变更联动网关池热重载（与 Trae 侧 accounts.rs 同惯例；服务未运行时 no-op）。
/// 审查 P3：池 JSON 读改写为磁盘 IO，移入 spawn_blocking 不占 async worker
#[tauri::command]
pub async fn qoder_account_save(
    app: AppHandle,
    state: State<'_, AppState>,
    user_id: String,
    name: Option<String>,
    note: Option<String>,
) -> Result<(), String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        qoder_account_save_impl(&st, &app, user_id, name, note)
    })
    .await
    .map_err(|e| format!("账号保存任务失败: {e}"))?
}

fn qoder_account_save_impl(
    state: &AppState,
    app: &AppHandle,
    user_id: String,
    name: Option<String>,
    note: Option<String>,
) -> Result<(), String> {
    // I09：持锁读-改-写，防并发整池覆盖丢更新。
    // 疑点③ 脏检查：值未实际变更时跳过落库后的网关池热重载——改名/改备注
    // 不影响网关调度（网关池消费的是凭证与分组，不消费 nickname/note），
    // 无变更重载会在调度进行中无谓打断并重建池连接
    let changed = with_pool_mut(state, |accounts| {
        let Some(a) = accounts.iter_mut().find(|a| a.id == user_id) else {
            return Err(format!("账号不在池中: {user_id}"));
        };
        let mut changed = false;
        if let Some(n) = name {
            let n = n.trim().to_string();
            if a.nickname != n {
                a.nickname = n;
                changed = true;
            }
        }
        if let Some(n) = note {
            if a.note != n {
                a.note = n;
                changed = true;
            }
        }
        Ok(changed)
    })?;
    if !changed {
        return Ok(());
    }
    let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    crate::commands::api_server::reload_pools_if_running(state, rt.inner());
    Ok(())
}

/// 移除账号（同步清理 token store 记录，防悬空凭证残留）。
/// 审查修复：① 池中无条目但 token store 有记录（导入中断产生的孤儿凭证）时
/// 仍执行凭证清理——此前直接拒绝，孤儿真实凭证在 vault 中无任何 UI 清理出口；
/// ② 凭证清理失败上抛 Err 透出（此前仅落日志返回 Ok，用户对凭证残留无感知）；
/// ③ 账号变更联动网关池热重载（删除的账号即时退出调度，服务未运行时 no-op）。
/// 审查 P3：vault 读写为磁盘 IO，移入 spawn_blocking 不占 async worker
#[tauri::command]
pub async fn qoder_account_remove(
    app: AppHandle,
    state: State<'_, AppState>,
    user_id: String,
) -> Result<(), String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || qoder_account_remove_impl(&st, &app, user_id))
        .await
        .map_err(|e| format!("账号移除任务失败: {e}"))?
}

fn qoder_account_remove_impl(state: &AppState, app: &AppHandle, user_id: String) -> Result<(), String> {
    fs_utils::ensure_uid_safe(&user_id)?;
    // 池外孤儿判定：token store 有记录即可清理（池删除接口对孤儿凭证是唯一出口）
    let has_token = qoder_common::load_token_store(state)
        .get("tokens")
        .and_then(|t| t.get(&user_id))
        .is_some();
    // I09：持锁读-改-写
    let removed = with_pool_mut(state, |accounts| {
        let before = accounts.len();
        accounts.retain(|a| a.id != user_id);
        Ok(before != accounts.len())
    })?;
    if !removed && !has_token {
        return Err(format!("账号不在池中: {user_id}"));
    }
    // 共享标签绑定清理（审查修复，同 Trae/WB 删除路径）+ 成员/绑定变化失效 org 展开索引
    if let Err(e) = crate::store::docs::account_tags_remove_account(&crate::store::db(&state.data_dir), &user_id) {
        fs_utils::app_log(&state.data_dir, &format!("Qoder 账号 {user_id} 标签绑定清理失败: {e}"));
    }
    crate::api_server::org_index::invalidate(&state.data_dir);
    let rt = app.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
    // I14：清理失败上抛（原先静默吞掉，悬空凭证难排查且用户无感知）
    if let Err(e) = qoder_common::remove_token(state, &user_id) {
        fs_utils::app_log(&state.data_dir, &format!("Qoder 账号 {user_id} 凭证清理失败: {e}"));
        let msg = if removed {
            format!("账号已从池中移除，但凭证清理失败：{e}（重新导入同一凭证后再次移除可重试）")
        } else {
            format!("孤儿凭证清理失败：{e}")
        };
        // 池移除已生效：无论凭证清理成败都必须热重载，网关侧即时剔除该账号
        //（否则残留账号凭 vault 旧凭证仍可被调度至下一次生命周期事件/重启）
        crate::commands::api_server::reload_pools_if_running(state, rt.inner());
        return Err(msg);
    }
    // Q3：主动回收该账号的全局刷新锁条目（仅摘表项无 DB 读；并发持有者的 Arc 由
    // 引用计数自然释放，若与并发刷新竞争，新到的 ensure_fresh 会重建条目，语义不变）
    qoder_common::refresh_lock_remove(&user_id);
    fs_utils::app_log(&state.data_dir, &format!("Qoder 账号已移除: {user_id}"));
    crate::commands::api_server::reload_pools_if_running(state, rt.inner());
    Ok(())
}

/// PAT 手工导入（M1 最可靠凭证通道；幂等：同 token 稳定同 id，重复导入=更新）。
/// 导入时尝试 /api/v1/userinfo 回填 uid/昵称（失败容错不阻塞——userinfo 对 PAT 的
/// 兼容性 R-6 待验证）。返回导入后的账号视图。
#[tauri::command]
pub async fn qoder_account_import_pat(
    app: AppHandle,
    state: State<'_, AppState>,
    name: Option<String>,
    pat: String,
) -> Result<QoderAccountView, String> {
    let pat = pat.trim().to_string();
    if pat.is_empty() {
        return Err("PAT 不能为空".into());
    }
    if !pat.starts_with("pt-") && !pat.starts_with("jt-") {
        return Err("凭证格式不识别：应为 qoder.com.cn/account/integrations 创建的 PAT（pt-）或客户端抓包获取的 job token（jt-）".into());
    }
    let id = account_id_of(&pat);
    // spawn_blocking：fetch_userinfo/fetch_plan 为阻塞 ureq 网络请求（15s 超时），
    // async 命令体内直接执行会占用 async worker 线程
    let pat2 = pat.clone();
    let (uid, nickname, plan) = tauri::async_runtime::spawn_blocking(move || {
        let agent = crate::tasks::http_agent(15);
        let creds = QoderCreds {
            access_token: pat2,
            kind: "pat".into(),
            ..Default::default()
        };
        let (uid, nickname) = qoder_common::fetch_userinfo(&agent, &creds);
        // 套餐回填（R-7 抓包固化：GET /api/v2/user/plan → plan_tier_name，如 "Pro Trial"；失败容错）
        let (tier, _user_type, _end) = qoder_common::fetch_plan(&agent, &creds);
        (uid.unwrap_or_default(), nickname.unwrap_or_default(), tier.unwrap_or_default())
    })
    .await
    .map_err(|e| format!("PAT 账号探测任务失败: {e}"))?;
    // 幂等入池：同 id 保留旧 uid/nickname（userinfo 失败时不覆盖既有信息）；持锁读-改-写（I09）
    let display = name
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());
    // 审查 P3 修复：入池（池锁 + SQLite）+ 凭证落库（TOKEN_STORE_LOCK + vault 慢 IO）
    // + 热重载整段移入 spawn_blocking——不占 async worker、不放大池锁互斥窗口
    let st = state.inner().clone();
    let app2 = app.clone();
    let id2 = id.clone();
    let pat3 = pat;
    tauri::async_runtime::spawn_blocking(move || -> Result<QoderAccountView, String> {
        let (display, uid, nickname, plan) = (display, uid, nickname, plan);
        // P2 审查修复：入池匹配补 uid 兜底（对齐 oauth import_device_creds / data_io
        // merge_account 的 uid 优先语义）——同账号先经 OAuth/IDE 扫描入池（token 派生
        // id 不同）后再导入 PAT 时，uid 命中保留原 id，防同 uid 重复账号
        let effective_id = with_pool_mut(&st, |accounts| {
            if let Some(a) = accounts
                .iter_mut()
                .find(|a| a.id == id2 || (!uid.is_empty() && a.uid == uid))
            {
                if let Some(d) = display {
                    a.nickname = d;
                } else if a.nickname.is_empty() && !nickname.is_empty() {
                    // I13：显式传名仍覆盖；否则仅在池中昵称为空时补 userinfo 值，
                    // 防重复导入把用户改过的名覆盖回去（对照 ide_store.rs 守卫）
                    a.nickname = nickname.clone();
                }
                if a.uid.is_empty() && !uid.is_empty() {
                    a.uid = uid.clone();
                }
                if !plan.is_empty() {
                    a.plan = plan.clone();
                }
                // P2 审查修复：credential_source 保守更新——id 命中即同 token、凭证本体
                // 未变，仅来源字段为空时回填；uid 兜底命中且派生 id 不同 = 换了新凭证
                // （OAuth/IDE → PAT），徽标随之更新（对齐 oauth.rs 同款判据）
                if a.credential_source.is_empty() || a.id != id2 {
                    a.credential_source = "pat".into();
                }
                a.needs_relogin = false;
                a.relogin_reason = String::new();
                // 指纹回填（幂等：已有稳定绑定不覆盖，§5.10）
                if a.device_profile.is_none() {
                    a.device_profile = Some(crate::tasks::qoder_device::QoderDeviceProfile::generate());
                }
                Ok(a.id.clone())
            } else {
                accounts.push(QoderAccount {
                    id: id2.clone(),
                    uid: uid.clone(),
                    nickname: display.or_else(|| if nickname.is_empty() { None } else { Some(nickname.clone()) })
                        .unwrap_or_else(|| format!("Qoder {}", &id2[3..9])),
                    plan,
                    credential_source: "pat".into(),
                    // 入池即生成稳定指纹（§5.10：一次生成永不轮换）
                    device_profile: Some(crate::tasks::qoder_device::QoderDeviceProfile::generate()),
                    ..Default::default()
                });
                Ok(id2.clone())
            }
        })?;
        // 凭证入 token store（M1 单源）。
        // jt- 前缀（审查 L-jt）：同时写入 pat 字段——ensure_fresh 的 PAT 重换通道以
        // has_pat（pat 字段非空）触发，仅落 access_token 时 jt- 走不进重换路径，
        // 24h 过期后直接 refresh_failed 需手工重导
        let creds = QoderCreds {
            pat: pat3.clone(),
            access_token: pat3,
            kind: "pat".into(),
            uid: uid.clone(),
            nickname: nickname.clone(),
            ..Default::default()
        };
        // 凭证按生效 id 落库（uid 兜底命中时为池内既有 id），与池条目对齐——
        // 若按派生 id 落库则凭证与池条目错位，后续扫描/导入按 id 查不到新凭证
        qoder_common::save_token_store(&st, &effective_id, &creds)?;
        // 疑点②：清除旧设备流凭证残留（refresh_token 等）——该账号此前经
        // OAuth/IDE 扫描入池时留下的 RT 对 PAT 通道完全无用，且 save_token_store
        // 非空字段合并不清除旧值；失败不阻断导入（仅残留未清），落日志可感知
        if let Err(e) = qoder_common::clear_device_flow_creds(&st, &effective_id) {
            fs_utils::app_log(
                &st.data_dir,
                &format!("Qoder 账号 {effective_id} 旧设备流凭证残留清理失败: {e}"),
            );
        }
        fs_utils::app_log(&st.data_dir, &format!("Qoder PAT 账号已导入: {effective_id}"));
        // 新账号/凭证变更联动网关池热重载（fail-open 新账号即时入池调度；服务未运行时 no-op）
        let rt = app2.state::<std::sync::Mutex<Option<crate::commands::api_server::ApiServerRuntime>>>();
        crate::commands::api_server::reload_pools_if_running(&st, rt.inner());
        let accounts = load_pool(&st);
        let tokens = qoder_common::load_token_store(&st);
        accounts
            .iter()
            .find(|a| a.id == effective_id)
            .map(|a| view_of(&st, a, &tokens, account_tags_for(&st, &a.id)))
            .ok_or_else(|| "导入后读取账号失败".into())
    })
    .await
    .map_err(|e| format!("PAT 账号落库任务失败: {e}"))?
}

/// 单账号凭证续期（手动按钮，对照 workbuddy_refresh_token 同语义）：
/// force 恒刷（lazy_hours=i64::MAX 走 ensure_fresh 无条件重换路径，PAT 通道重换
/// 作业令牌、客户端通道 deviceToken/refresh 续期）；每账号互斥由 refresh_lock_for
/// 兜底（并发触发同账号串行排队，后到者命中「他人已刷新落库」二次检查直接复用）。
/// 成功回读视图（到期时间/登录态即时刷新）；失败按 ensure_fresh note 分类中文归因。
#[tauri::command]
pub async fn qoder_account_refresh_token(
    state: State<'_, AppState>,
    account_id: String,
) -> Result<QoderAccountView, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if load_pool(&st).iter().all(|a| a.id != account_id) {
            return Err(format!("账号不在池中: {account_id}"));
        }
        let agent = crate::tasks::http_agent(30);
        // 跨进程互斥（审查 P2，对齐 qoder_checkin/refresh 的 CrossProcLock 模式）：
        // 手动续期 ensure_fresh(i64::MAX) 恒走刷新通道，若 schtasks CLI/调度器进程
        // 正在刷新同账号，双进程并发以同一 refresh_token 发起刷新——服务端一次性
        // 轮换下后到者误标 needs_relogin。**scope 必须与 qoder-refresh 任务一致
        // （"refresh"）**——终审修复：原 "refresh-account" 与任务锁不同名互不互斥，
        // 注释声称的防护场景实际未防住。短暂等待（2s）后仍取不到锁则友好报错，
        // 不触碰账号状态；guard RAII 且作用域收窄到 ensure_fresh——返回即释放，
        // 不覆盖其后的池回写/回读路径
        let (creds, _did, note) = {
            let (_cross, lock_fail) =
                qoder_common::CrossProcLock::try_acquire(&st.data_dir, "refresh", 2_000);
            let Some(_cross) = _cross else {
                let reason = lock_fail.as_ref().map(|f| f.describe()).unwrap_or_default();
                fs_utils::app_log(
                    &st.data_dir,
                    &format!("[qoder] 手动续期未执行（{reason}）: {account_id}"),
                );
                // 文案按失败类型区分：Busy=他方占用；CreateFailed/WaitFailed=机制故障
                //（对齐 qoder_refresh.rs 的 P3 文案分类修复）
                let busy = matches!(
                    lock_fail.as_ref(),
                    Some(qoder_common::CrossProcLockFail::Busy)
                );
                return Err(if busy {
                    // 审查 #10：锁 scope 为 "refresh"（全账号共享，与 qoder-refresh 任务
                    // 一致），被占用时可能是其它账号在刷新——不指名「该账号」误导
                    "另一进程正在执行凭证刷新，请稍后重试".to_string()
                } else {
                    format!("续期保护锁不可用（{reason}），请稍后重试")
                });
            };
            qoder_common::ensure_fresh(&st, &agent, &account_id, i64::MAX)
        };
        match note {
            // 成功路径（本次刷新 / 本已新鲜被复用）→ 回读最新视图
            "refreshed" | "fresh" => {
                // 续期后回写池到期时间/登录态再回读——ensure_fresh 自身不回写池
                // （高频惰性路径的开销考量，回写由签到/余额刷新/手动续期等调用方
                // 负责），缺这步则视图 token_expires_at 停留旧值（PAT 账号恒
                // 「长期有效」），前端到期时间点续期后不刷新
                qoder_common::sync_pool_expiry(&st, &account_id, &creds);
                let accounts = load_pool(&st);
                let tokens = qoder_common::load_token_store(&st);
                accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .map(|a| view_of(&st, a, &tokens, account_tags_for(&st, &a.id)))
                    .ok_or_else(|| "续期后回读失败".to_string())
            }
            "no_credential" => Err("该账号无可用凭证，请先导入 PAT 或重新登录".into()),
            // 暂态：vault 系统性故障凭证读空（issue #153 修复 2）——故障恢复后
            // 凭证仍在，可重试；不得提示「无凭证」误导用户重新导入
            "vault_down" => Err("凭证加密存储暂时不可用（vault 故障），请检查日志后重试".into()),
            // 暂态：账号级刷新锁被他进程/线程持有（ensure_fresh 沿用现有凭证返回）
            // ——可稍后重试；英文 note 不得透传用户
            "refresh_busy" => Err("续期未执行：该账号正在另一任务中刷新，请稍后重试".into()),
            // 暂态失败（网络/服务端抖动）：可重试
            "refresh_failed" => Err("续期失败：网络或服务端异常，请稍后重试".into()),
            // 刷新成功但落库失败（refresh_token 一次性轮换，旧 RT 已作废）：
            // 新凭证仅本轮内存有效，重启后须重新导入/续期——如实告知不谎报成功
            "refreshed_unsaved" => {
                Err("续期已执行但落库失败（重启后需重新续期），请检查磁盘空间后重试".into())
            }
            "pat_rejected" => Err("续期失败：PAT 已被拒绝，请更新 PAT 后重试".into()),
            // 临期但仍有效且无刷新令牌（2026-10-05 审查修复）：凭证未失效，不再
            // 误报「已失效」；如实告知无法自动续期、需在过期前重登
            "near_expiry_no_refresh" => {
                Err("凭证当前仍在有效期内，但无刷新令牌无法自动续期；请在过期前重新登录客户端或更新 PAT".into())
            }
            // 永久失败：ensure_fresh 内已回写池 needs_relogin，视图随之展示
            "expired_needs_relogin" | "auth_dead" => {
                Err("凭证已失效且无法自动续期，请重新登录客户端或更新 PAT".into())
            }
            other => Err(format!("续期未执行（{other}）")),
        }
    })
    .await
    .map_err(|e| format!("凭证续期任务失败: {e}"))?
}
