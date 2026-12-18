//! 豆包应用账号池（P2）：doubao_accounts.json + 快照槽合并视图 + 当前登录账号探测。
//! 方案依据 doubao-trae-switch-plan.md §2.1（目录级快照）/ §2.3（账号池：保存 = 快照，
//! 账号元数据入 doubao_accounts.json，结构对齐 checkin_accounts.json 理念）。
//!
//! ⚠ serde 命名约定：全部 snake_case，与前端 types.ts 严格对齐；
//!   严禁 rename_all = "camelCase"（曾导致导入预览弹框前端必崩）。
//! P3（会话续期）将在 DoubaoAccount 上追加 sessionid/sid_guard 等字段（serde default，向后兼容）。

use serde::Serialize;
use std::path::PathBuf;
use tauri::{AppHandle, State};

use crate::fs_utils;
use crate::state::{copy_dir_recursive, AppState};

/// doubao_accounts.json 单条账号记录（P2 元数据 + P3 会话续期字段，均 serde default 向后兼容）
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct DoubaoAccount {
    /// 豆包 user_id（与快照槽目录名一致）
    pub user_id: String,
    /// 别名（展示名，默认 = user_id）
    #[serde(default)]
    pub name: String,
    /// 备注
    #[serde(default)]
    pub note: String,
    /// 共享分组 id（shared groups 体系 shg_*；None = 未分组。serde default 向后兼容）
    #[serde(default)]
    pub group_id: Option<String>,
    /// 入池时间（YYYY-MM-DD HH:MM:SS）
    #[serde(default)]
    pub added_at: String,
    /// 最近一次切换/保存登录态时间（展示用，PS 桥写 current_account.txt，这里由前端操作后回填）
    #[serde(default)]
    pub last_active_at: Option<String>,
    // ── P3 会话续期字段（由续期巡检 tasks/doubao_session 写回）──
    /// 明文 sessionid（凭证等同密码：仅存本地文件，前端全程掩码展示）
    #[serde(default)]
    pub session_id: Option<String>,
    /// sid_guard 原文（'sid|create_ts|duration|...'，滑动续期载体）
    #[serde(default)]
    pub sid_guard: Option<String>,
    /// 会话到期时间（由 sid_guard 解析）
    #[serde(default)]
    pub session_expire_at: Option<String>,
    /// 巡检判定：true=过期 / false=有效 / None=未知
    #[serde(default)]
    pub expired: Option<bool>,
    /// 最近一次 cookie 解密同步时间
    #[serde(default)]
    pub cookies_synced_at: Option<String>,
    /// 最近一次续期探活时间
    #[serde(default)]
    pub last_renew_at: Option<String>,
    /// 会话来源：live=当前 User Data / snapshot=快照槽解密
    #[serde(default)]
    pub session_source: Option<String>,
    /// ttwid 设备 Cookie（对话历史 API 登录校验必需；代理抓包或手动录入）
    #[serde(default)]
    pub ttwid: Option<String>,
    // ── P4 会员额度缓存（doubao_quota_fetch 成功后回写，供列表徽标/悬停提示展示）──
    /// 会员等级（None = 免费或未识别）
    #[serde(default)]
    pub quota_level: Option<String>,
    /// 会员到期时间
    #[serde(default)]
    pub quota_expire_at: Option<String>,
    /// 额度状态一句话（如 "图片 80/100 · 视频 3/10"）
    #[serde(default)]
    pub quota_summary: Option<String>,
    /// 最近一次额度查询时间（Some = 已查询过，据此展示免费/会员标识）
    #[serde(default)]
    pub quota_checked_at: Option<String>,
    /// 总额度（campaign detail progress.total_amount，签到巡检成功后回写）
    #[serde(default)]
    pub quota_total: Option<i64>,
    /// 连续签到天数（detail daily_checkin.continuous_days）
    #[serde(default)]
    pub checkin_continuous_days: Option<i64>,
    /// 最近一次成功签到日期（YYYY-MM-DD）
    #[serde(default)]
    pub checkin_last_date: Option<String>,
    /// 最近一次签到巡检运行时间（成功/失败均更新）
    #[serde(default)]
    pub checkin_last_run_at: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub(crate) struct DoubaoAccountPool {
    #[serde(default)]
    pub(crate) accounts: Vec<DoubaoAccount>,
    /// 最近一次 KeepAlive 保活时间（池级：保活由豆包客户端对当前登录会话统一滑动续期）
    #[serde(default)]
    pub last_keepalive_at: Option<String>,
    /// vault 读降级哨兵（2026-12 合并审查 M + docker 批审查同点修复，仅内存不入
    /// 磁盘）：load_pool 任一账号的 vault 凭证读取失败时置位。save_pool 清除分支
    /// 据此拒绝执行——宽松读会把该账号的 session_id 折成 None，而 vault 中真实凭证
    /// 仍在，放行清除分支会把它当「用户显式清空」误删（load/save 双读在 vault 瞬时
    /// 故障下不一致）。
    /// 必须 serde(default) 而非 skip（对抗审查 High 修复）：三条任务回写链
    /// （doubao_checkin persist_outcomes / doubao_quota / doubao_session）经
    /// to_value→from_value 往返池结构——skip 会让哨兵在往返中静默归零，任务链面
    /// 防线整体失效。default 只保证缺键时取 false；to_value 会带上真值，往返保留。
    /// 该字段仅存内存 Value 往返（doubao_pool_save 只落 accounts 行与 meta kv），
    /// 不会持久化到磁盘
    #[serde(default)]
    pub(crate) vault_degraded: bool,
}

/// 前端合并视图：快照槽（profiles_doubao/<uid>/）+ 账号池别名 + 当前账号标记
#[derive(Serialize, Clone)]
pub struct DoubaoAccountView {
    pub user_id: String,
    pub name: String,
    pub note: String,
    /// 共享分组 id（shared groups 体系；None = 未分组）
    pub group_id: Option<String>,
    pub has_snapshot: bool,
    pub size_bytes: u64,
    pub file_count: u64,
    pub last_modified: String,
    pub is_current: bool,
    pub added_at: Option<String>,
    // ── P3 会话状态 ──
    /// ok=有效 / expired=已过期 / unknown=未探活 / none=无 sessionid
    pub session_state: String,
    /// 明文 sessionid（本地应用，编辑弹框回填用）
    pub session_id: Option<String>,
    /// sid_guard 原文（编辑弹框回填用）
    pub sid_guard: Option<String>,
    pub session_expire_at: Option<String>,
    pub cookies_synced_at: Option<String>,
    pub last_renew_at: Option<String>,
    pub session_source: Option<String>,
    pub ttwid: Option<String>,
    // ── P4 会员额度缓存 ──
    pub quota_level: Option<String>,
    pub quota_expire_at: Option<String>,
    pub quota_summary: Option<String>,
    pub quota_checked_at: Option<String>,
    // ── P5 签到/总额度缓存（tasks/doubao_checkin 巡检回写）──
    pub quota_total: Option<i64>,
    pub checkin_continuous_days: Option<i64>,
    pub checkin_last_date: Option<String>,
    pub checkin_last_run_at: Option<String>,
    /// 池级：最近一次 KeepAlive 保活时间（所有行同值，供前端提醒判断）
    pub last_keepalive_at: Option<String>,
}

fn session_state_of(acc: &DoubaoAccount) -> String {
    match (&acc.session_id, acc.expired) {
        (None, _) => "none".to_string(),
        (Some(_), Some(true)) => "expired".to_string(),
        (Some(_), Some(false)) => "ok".to_string(),
        (Some(_), None) => "unknown".to_string(),
    }
}

fn profiles_root(state: &State<AppState>) -> PathBuf {
    state.data_dir.join("data").join("profiles_doubao")
}

/// 读取账号池；文件不存在/损坏时返回空池（损坏仅记日志，避免一个坏文件锁死整页）
/// 读取账号池（SQLite 化 P3：doubao_accounts 表；tasks/* 共用统一入口）。
/// 凭证收敛（P0-1）：session_id/sid_guard/ttwid 明文只存 vault（Stronghold+DPAPI），
/// DB 行一律置 None；读取时统一回填（仅内存）。vault 不可用 → 保持 None（fail-secure，
/// 保活/对话备份按无 sessionid 跳过），编辑弹框可手动重新录入。
pub(crate) fn load_pool(state: &AppState) -> DoubaoAccountPool {
    let mut pool = crate::store::docs::doubao_pool_load(&crate::store::db(&state.data_dir));
    // vault 降级哨兵（docker 批审查修复）：任一账号 vault 读失败置位，save_pool
    // 清除分支见哨兵拒绝执行——防「load 时故障（凭证折 None）、save 时恢复」
    // 窗口内把 vault 中真实凭证误当「用户显式清空」删除
    for a in pool.accounts.iter_mut() {
        // 严格版（2026-12 合并审查 M + docker 批审查同点修复）：区分「无键」与
        // 「读失败」——宽松读把读失败折成 None，session_id 保持空值，下游 save_pool
        // 清除分支会把 vault 中真实凭证当「用户显式清空」误删。读失败置哨兵
        //（fail-secure：该账号保持 None 跳过回填，保活/巡检按无 sessionid 跳过，
        // 与既有 vault 不可用口径一致），save_pool 清除分支见哨兵拒绝执行
        let sec = match crate::vault::ns_get_checked(&state.data_dir, "doubao", &a.user_id) {
            Ok(s) => s,
            Err(e) => {
                pool.vault_degraded = true;
                // app_log_once（第4轮审查 L2）：vault 持续故障时本函数被页面刷新/
                // 保存/保活回写高频调用，逐账号逐调用普通 app_log 会按账号数刷屏；
                // 消息含 uid+错误文本，同账号同错误只落首条，恢复后再故障重新可见
                crate::fs_utils::app_log_once(
                    &state.data_dir,
                    &format!(
                        "doubao:vault_read_fail:{}", a.user_id
                    ),
                    &format!(
                        "[doubao] 账号 {} vault 凭证读取失败（保活/对话备份按无 sessionid 降级，保存前请刷新重载）: {e}",
                        a.user_id
                    ),
                );
                continue;
            }
        };
        let Some(sec) = sec else {
            continue;
        };
        // 仅填空值：DB 明文优先（更新鲜，如迁移残留，待下次保存收敛）
        if a.session_id.as_deref().map_or(true, |s| s.is_empty()) {
            if let Some(v) = sec.get("session_id").and_then(|v| v.as_str()) {
                if !v.is_empty() {
                    a.session_id = Some(v.to_string());
                }
            }
        }
        if a.sid_guard.as_deref().map_or(true, |s| s.is_empty()) {
            if let Some(v) = sec.get("sid_guard").and_then(|v| v.as_str()) {
                if !v.is_empty() {
                    a.sid_guard = Some(v.to_string());
                }
            }
        }
        if a.ttwid.as_deref().map_or(true, |s| s.is_empty()) {
            if let Some(v) = sec.get("ttwid").and_then(|v| v.as_str()) {
                if !v.is_empty() {
                    a.ttwid = Some(v.to_string());
                }
            }
        }
    }
    // vault_degraded 已在读循环内直接置位到 pool.vault_degraded（2026-12 合并审查 M）
    pool
}

/// 保存账号池（SQLite 化 P3：doubao_accounts 表整表替换）。
/// 凭证收敛（P0-1）：非空凭证字段级合并写入 vault，DB 落占位（None）。
/// vault 写失败时**数据库保持原状**（issue #153 修复 1：原「落占位 + 返 Err」会把
/// DB 中未收敛的明文凭证当场清空销毁）——不落库直接返回 Err，凭据仅存内存，
/// 重新录入会话可恢复。
pub(crate) fn save_pool(state: &AppState, pool: &DoubaoAccountPool) -> Result<(), String> {
    // vault 降级哨兵守卫（docker 批审查修复）：本池来自 load_pool 且 vault 读失败过
    // 时，内存池凭证 None 不可信——清除分支会把 vault 中真实凭证误删。拒绝整次保存
    //（数据库不动，凭据安全），调用方重新 load_pool 恢复后重试
    if pool.vault_degraded {
        return Err(
            "豆包账号池来自 vault 读取失败的降级加载（凭证完整性不可保证），已拒绝保存以防止凭证被误清除——请刷新页面重新加载后再保存".to_string(),
        );
    }
    // vault 同键 RMW 互斥（2026-12 三轮审查 P3）：本函数对 vault ns "doubao"/<uid>
    // 做 ns_get→改→ns_set，与代理 campaign 回写（handler.rs 持 DOUBAO_VAULT_LOCK）
    // 写同一键——此前只有代理侧持锁，save_pool 侧裸奔丢更新。锁序 pool→vault 单向，
    // 与 handler 的 vault-only 链无环
    let _vault_guard = crate::device_proxy::handler::doubao_vault_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut secured = pool.clone();
    for a in secured.accounts.iter_mut() {
        // vault 读取区分「无键」与「读失败」（审查补充）：ns_get 内部 .ok() 把两者
        // 合并为 None——读失败时走清除分支会把在 vault 中真实存在的凭证误删
        //（fail-open 丢凭证）。读失败 fail-closed：放弃本账号的 vault 同步与落库，
        // 明文保留在调用方内存池中，下次 save_pool 重试收敛
        let mut entry = match crate::vault::ns_get_checked(&state.data_dir, "doubao", &a.user_id) {
            Ok(e) => e.unwrap_or_else(|| serde_json::json!({})),
            Err(e) => {
                return Err(format!(
                    "豆包凭证加密存储读取失败（数据库未改动，凭据未持久化）: {e}"
                ));
            }
        };
        let mut dirty = false;
        for (field, val) in [
            ("session_id", &a.session_id),
            ("sid_guard", &a.sid_guard),
            ("ttwid", &a.ttwid),
        ] {
            if let Some(v) = val.as_deref().filter(|s| !s.is_empty()) {
                entry[field] = serde_json::json!(v);
                dirty = true;
            } else if entry
                .get(field)
                .and_then(|v| v.as_str())
                .map_or(false, |s| !s.is_empty())
            {
                // 清除分支（2026-12 审查）：DB 值空而 vault 有键 = 用户显式清空凭证
                //（手动编辑清空/移除会话）——同步删 vault 键。否则 load_pool 的
                //「仅填空值」回填会让凭证复活，永远清不掉。
                // 注意：调用方必须传 load_pool 回填版池（vault 值已回填非空，走上方
                // 写入分支）；传原始 DB 读池会把已收敛账号的 vault 凭证误删——
                // vault.rs 启动迁移已对齐（计数用原始读、save_pool 用回填版）。
                // load 降级哨兵（2026-12 合并审查 M）：load_pool 期间 vault 瞬时故障
                // 时，本池的 None 可能是「读失败折空」而非用户清空——fail-closed 拒绝
                // 该账号清除（函数顶部守卫已拒整次保存，此为纵深防御兜底，正常流
                // 不可达；文案口径以顶部守卫为准）
                if pool.vault_degraded {
                    return Err(
                        "豆包凭证加密存储读取降级（load 阶段 vault 瞬时故障），清空判定不可信，本次保存未落库；凭据仅存内存，请重试".to_string(),
                    );
                }
                if let Some(obj) = entry.as_object_mut() {
                    obj.remove(field);
                    dirty = true;
                }
            }
        }
        if dirty {
            if let Err(e) = crate::vault::ns_set(&state.data_dir, "doubao", &a.user_id, &entry) {
                // vault 写失败：数据库保持原状，不落库（issue #153 修复 1）
                crate::fs_utils::app_log(
                    &state.data_dir,
                    &format!(
                        "[doubao] vault 写入失败，账号池未落库（uid={}，凭据未持久化）: {e}",
                        a.user_id
                    ),
                );
                return Err(format!(
                    "豆包凭证加密存储失败（数据库未改动，凭据未持久化，重新录入会话可恢复）: {e}"
                ));
            }
        }
        // vault 已持久化 → 占位（明文唯一驻留地是 vault）
        a.session_id = None;
        a.sid_guard = None;
        a.ttwid = None;
    }
    crate::store::docs::doubao_pool_save(&crate::store::db(&state.data_dir), &secured)
}

/// 读取当前账号（PS 桥 Set-CurrentAccount 写 profiles_doubao/current_account.txt，UTF8 带 BOM）
fn read_current_uid(state: &State<AppState>) -> Option<String> {
    let path = profiles_root(state).join("current_account.txt");
    let raw = std::fs::read_to_string(path).ok()?;
    let uid = raw.trim().trim_start_matches('\u{feff}').trim().to_string();
    if uid.is_empty() { None } else { Some(uid) }
}

/// 豆包账号合并视图：账号池 ∪ 快照槽目录，标注当前账号。
/// 账号池可含无快照的账号（如手动收录待登录）；快照槽也可含未入池账号（如 PS 桥自动备份的 last）。
// async：列表构建含快照目录遍历/目录大小统计，避免 UI 冻结（内部逻辑不变）
#[tauri::command(async)]
pub fn doubao_accounts_list(state: State<AppState>) -> Result<Vec<DoubaoAccountView>, String> {
    let pool = load_pool(&state);
    let current = read_current_uid(&state);
    let root = profiles_root(&state);
    let keepalive_at = pool.last_keepalive_at.clone();

    // 以账号池为基底
    let mut views: Vec<DoubaoAccountView> = pool
        .accounts
        .iter()
        .map(|a| DoubaoAccountView {
            user_id: a.user_id.clone(),
            name: if a.name.is_empty() { a.user_id.clone() } else { a.name.clone() },
            note: a.note.clone(),
            group_id: a.group_id.clone(),
            has_snapshot: false,
            size_bytes: 0,
            file_count: 0,
            last_modified: String::new(),
            is_current: current.as_deref() == Some(a.user_id.as_str()),
            added_at: if a.added_at.is_empty() { None } else { Some(a.added_at.clone()) },
            session_state: session_state_of(a),
            // 审查 P1：凭证等同密码，列表全程掩码展示；完整值走 doubao_account_get_credential 按需获取
            session_id: a.session_id.as_deref().map(fs_utils::mask_secret),
            sid_guard: a.sid_guard.as_deref().map(fs_utils::mask_secret),
            session_expire_at: a.session_expire_at.clone(),
            cookies_synced_at: a.cookies_synced_at.clone(),
            last_renew_at: a.last_renew_at.clone(),
            session_source: a.session_source.clone(),
            ttwid: a.ttwid.as_deref().map(fs_utils::mask_secret),
            quota_level: a.quota_level.clone(),
            quota_expire_at: a.quota_expire_at.clone(),
            quota_summary: a.quota_summary.clone(),
            quota_checked_at: a.quota_checked_at.clone(),
            quota_total: a.quota_total,
            checkin_continuous_days: a.checkin_continuous_days,
            checkin_last_date: a.checkin_last_date.clone(),
            checkin_last_run_at: a.checkin_last_run_at.clone(),
            last_keepalive_at: keepalive_at.clone(),
        })
        .collect();

    // 并入快照槽（last 为 PS 桥安全备份槽，不在账号列表展示）
    if let Ok(entries) = std::fs::read_dir(&root) {
        // 循环前批量水合体积缓存一次（审查 L2）：逐槽位 dir_stats_cached 不再各自
        // 读落盘 kv，整轮命中判定走内存（P3 批量路径同款）
        crate::commands::profile::prime_stats_cache(&state.data_dir);
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let slot = entry.file_name().to_string_lossy().to_string();
            // last = PS 桥安全备份槽；*.bak / *.bak2 = 单/双代回滚代次（Backup-ChromiumProfile
            // 覆盖前的旧快照，rotate_bak 轮换产物）——都是内部回滚数据而非账号，不进账号列表
            //（否则用户会看到一堆 "last.bak2 账号" 误以为多了账号）
            if slot == "last"
                || slot.starts_with("last.")
                || slot.ends_with(".bak")
                || slot.ends_with(".bak2")
            {
                continue;
            }
            let (size_bytes, file_count) =
                crate::commands::profile::dir_stats_cached(&entry.path(), &state.data_dir);
            let last_modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| {
                    let dt = chrono::DateTime::<chrono::Local>::from(std::time::SystemTime::UNIX_EPOCH + d);
                    dt.format("%Y-%m-%d %H:%M:%S").to_string()
                })
                .unwrap_or_default();
            if let Some(v) = views.iter_mut().find(|v| v.user_id == slot) {
                v.has_snapshot = true;
                v.size_bytes = size_bytes;
                v.file_count = file_count;
                v.last_modified = last_modified;
            } else {
                views.push(DoubaoAccountView {
                    user_id: slot.clone(),
                    name: slot,
                    note: String::new(),
                    group_id: None,
                    has_snapshot: true,
                    size_bytes,
                    file_count,
                    last_modified,
                    is_current: current.as_deref() == Some(entry.file_name().to_string_lossy().as_ref()),
                    added_at: None,
                    session_state: "none".to_string(),
                    session_id: None,
                    sid_guard: None,
                    session_expire_at: None,
                    cookies_synced_at: None,
                    last_renew_at: None,
                    session_source: None,
                    ttwid: None,
                    quota_level: None,
                    quota_expire_at: None,
                    quota_summary: None,
                    quota_checked_at: None,
                    quota_total: None,
                    checkin_continuous_days: None,
                    checkin_last_date: None,
                    checkin_last_run_at: None,
                    last_keepalive_at: keepalive_at.clone(),
                });
            }
        }
    }

    // 排序：当前账号 > 有快照 > 无快照；同级按最近活动倒序
    views.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then(b.has_snapshot.cmp(&a.has_snapshot))
            .then(b.last_modified.cmp(&a.last_modified))
    });
    Ok(views)
}

/// 收录/更新账号（upsert 别名/备注/分组；不存在则入池）。
/// group_id 语义对齐 buddy_ai_account_save：Some=设置（trim 后空串 = 清空为未分组），None=保持不变；
/// 分组定义走共享分组体系（shg_*，shared_groups.rs），成员关系各池自理（D1 决策）
#[tauri::command]
pub fn doubao_account_save(
    state: State<AppState>,
    user_id: String,
    name: Option<String>,
    note: Option<String>,
    group_id: Option<String>,
) -> Result<(), String> {
    let user_id = user_id.trim().to_string();
    if user_id.is_empty() {
        return Err("user_id 不能为空".to_string());
    }
    // uid 后续会被拼进快照槽/备份等文件路径，入口统一做字符集白名单校验
    fs_utils::ensure_uid_safe(&user_id)?;
    let group_norm = group_id.map(|g| g.trim().to_string());
    // 读-改-写互斥：罩住 load→改→save 段，防命令/巡检/保活线程旧副本整文档覆盖
    let _guard = state.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(&state);
    if let Some(acc) = pool.accounts.iter_mut().find(|a| a.user_id == user_id) {
        if let Some(n) = name {
            acc.name = n.trim().to_string();
        }
        if let Some(n) = note {
            acc.note = n.trim().to_string();
        }
        if let Some(g) = &group_norm {
            acc.group_id = if g.is_empty() { None } else { Some(g.clone()) };
        }
    } else {
        pool.accounts.push(DoubaoAccount {
            name: name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| user_id.clone()),
            note: note.map(|n| n.trim().to_string()).unwrap_or_default(),
            group_id: group_norm,
            user_id,
            added_at: fs_utils::now_ts(),
            last_active_at: None,
            session_id: None,
            sid_guard: None,
            session_expire_at: None,
            expired: None,
            cookies_synced_at: None,
            last_renew_at: None,
            session_source: None,
            ttwid: None,
            quota_level: None,
            quota_expire_at: None,
            quota_summary: None,
            quota_checked_at: None,
            quota_total: None,
            checkin_continuous_days: None,
            checkin_last_date: None,
            checkin_last_run_at: None,
        });
    }
    save_pool(&state, &pool)
}

/// 从账号池移除（不动快照目录；快照删除走 profile_delete）
#[tauri::command]
pub fn doubao_account_remove(state: State<AppState>, user_id: String) -> Result<(), String> {
    // uid 是快照槽/备份目录名的唯一键，入口先做防路径注入校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    // 读-改-写互斥：罩住 load→retain→save 段，防旧副本整文档覆盖复活已删账号
    let _guard = state.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(&state);
    let before = pool.accounts.len();
    pool.accounts.retain(|a| a.user_id != user_id);
    if pool.accounts.len() == before {
        return Ok(()); // 不存在视为已移除
    }
    crate::vault::ns_remove(&state.data_dir, "doubao", user_id.trim());
    save_pool(&state, &pool)
}

/// 探测豆包当前登录账号。
/// 来源⓪（主）：Local Storage leveldb 的 client_device_info.userId（客户端每次启动自写，
///   不依赖代理；tasks/doubao_chats::detect_uid 解析，内部与抓包文件按时间戳比新鲜度）。
///   注意：同 profile 重新登录后 Local State 的 saman.user_id **不更新**（实测 2026-09-09），
///   抓包文件在代理未开时也不更新——两者都只能作兜底。
/// 来源①（兜底）：抓包凭证文件 uid（multi_sids）→ `%LOCALAPPDATA%\Doubao\User Data\Local State`
///   → `profile.info_cache[*].saman`（取最近活跃 Profile）。
/// 来源②（兜底）：`%APPDATA%\Doubao\public_config.json` 全树递归搜 user_id/uid（text_picker）。
/// 来源③（最后兜底）：profiles_doubao/current_account.txt（PS 桥保存/切换后写入）。
// async：探测链含 leveldb/文件遍历，避免 UI 冻结（内部逻辑不变）
#[tauri::command(async)]
pub fn doubao_detect_uid(state: State<AppState>) -> Result<Option<String>, String> {
    // 切换新鲜度门（2026-10-28 修复）：应用内切换完成时 switch_flow 会写
    // profiles_doubao/current_account.meta.json {"switchedAtMs": epoch_ms}。
    // leveldb client_device_info 只在客户端启动时重写——若其 currentLaunchTime
    // 早于最近一次切换，说明切换后客户端尚未重启（或手动重登未重启），此时
    // leveldb/抓包/Local State 全部只能反映切换前的旧会话，直接采信切换标记。
    let switched_at_ms = std::fs::read_to_string(profiles_root(&state).join("current_account.meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("switchedAtMs").and_then(serde_json::Value::as_i64))
        .unwrap_or(0);
    let ls_probe = crate::tasks::doubao_chats::detect_uid(&state);
    let ls_uid = ls_probe
        .get("user_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // currentLaunchTime 为 epoch ms（与抓包 captured_at 秒级比较处同口径）；非 epoch ms 视为不可比
    let ls_ts_ms = ls_probe.get("launch_ts_ms").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let ls_ts_valid = ls_ts_ms >= 1_000_000_000_000;
    let switch_fresher = switched_at_ms > 0 && (!ls_ts_valid || switched_at_ms > ls_ts_ms);
    if switch_fresher {
        if let Some(cur) = read_current_uid(&state) {
            eprintln!(
                "[detect-uid] 本地探测信号（launch={ls_ts_ms}）不新于最近切换（{switched_at_ms}），采信切换标记"
            );
            return Ok(Some(cur));
        }
    }
    // 首选：豆包客户端 Local Storage 的 client_device_info.userId（客户端每次启动自写，
    // **不依赖代理**；与抓包文件按时间戳比新鲜度取新者）——修复无代理时重新登录识别不到
    // 新账号的问题（Local State 的 saman.user_id 同 profile 重登不更新、抓包文件无代理不更新）
    if let Some(uid) = ls_uid {
        return Ok(Some(uid));
    }
    // 兜底链：抓包 uid → Local State → public_config → current_account.txt
    if let Some(uid) = read_captured_uid(&state) {
        return Ok(Some(uid));
    }
    if let Ok(Some(uid)) = detect_uid_from_local_state() {
        return Ok(Some(uid));
    }
    if let Ok(Some(uid)) = detect_uid_from_public_config() {
        return Ok(Some(uid));
    }
    Ok(read_current_uid(&state))
}

/// 检测某 User Data 目录（Live 或快照槽）的登录会话综合判定（Issue #15 修复）。
/// 原实现只看 Local State `profile.last_used` 指向的活跃 Profile，存在两条误报路径：
/// ① 豆包多 Profile 下登录会话可能不在活跃 Profile（localStorage 的 uid 检测链扫全部
///    Profile，而 Cookie 检查只看活跃 → 弹窗预填了账号但预检误报「未检测到登录会话」）；
/// ② 客户端运行中 Cookies 被独占锁导致活跃 Profile 复制失败，「读不到」被当成「未登录」。
/// 统一口径：任一 Profile 持有非游客登录会话即算已登录（快照含全部 Profile，会话随快照
/// 走，恢复后不会丢）；存在读取失败 → 全貌不可知 → Unavailable 由调用方 fail-open。
#[derive(Debug, PartialEq)]
enum LoginSessionAnalysis {
    /// 存在非游客登录会话（remaining=None 视为最优，否则取剩余最长者所在的 Profile）
    LoggedIn,
    /// 所有 Profile 均读取成功，但仅存在游客/临时会话
    GuestOnly { remaining: i64 },
    /// 所有 Profile 均读取成功且均无 sessionid/sid_guard → 确认未登录（带诊断摘要）
    NoSession { summary: String },
    /// 检测不可用（无 Profile/存在读取失败等，无法确认全貌）→ 调用方 fail-open
    Unavailable,
}

fn analyze_login_sessions(user_data: &std::path::Path) -> LoginSessionAnalysis {
    let v = crate::tasks::doubao_chats::check_login_cookie(user_data);
    let Some(profiles) = v.get("profiles").and_then(serde_json::Value::as_array) else {
        return LoginSessionAnalysis::Unavailable;
    };
    if profiles.is_empty() {
        return LoginSessionAnalysis::Unavailable;
    }
    let active = v
        .get("active_profile")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let mut logged: Option<(Option<i64>, &str)> = None; // 非游客会话：None 剩余优先，其次取最大
    let mut guest: Option<i64> = None;
    let mut any_err = false;
    let mut total_cookies = 0i64;
    for p in profiles {
        let name = p.get("name").and_then(serde_json::Value::as_str).unwrap_or("?");
        let err = p
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        total_cookies += p
            .get("doubao_cookies")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        if !err.is_empty() {
            any_err = true; // 锁占用/无 Cookies 库等：该 Profile 会话状态未知
            continue;
        }
        if !p
            .get("has_session")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let remaining = p
            .get("sessionid_remaining_sec")
            .and_then(serde_json::Value::as_i64);
        match remaining {
            Some(sec) if is_guest_session(Some(sec)) => {
                guest = Some(guest.map_or(sec, |g| g.max(sec)));
            }
            other => {
                let better = match logged {
                    None => true,
                    Some((Some(_), _)) => other.is_none(),
                    Some((None, _)) => false,
                };
                if better {
                    logged = Some((other, name));
                }
            }
        }
    }
    if logged.is_some() {
        return LoginSessionAnalysis::LoggedIn;
    }
    // 无非游客会话且有读取失败 → 可能真登录被锁挡住，不可断言「未登录」
    if any_err {
        return LoginSessionAnalysis::Unavailable;
    }
    if let Some(sec) = guest {
        return LoginSessionAnalysis::GuestOnly { remaining: sec };
    }
    LoginSessionAnalysis::NoSession {
        summary: format!(
            "活跃 Profile {}，共扫描 {} 个 Profile / {} 个 doubao.com Cookie，全部读取成功但均无 sessionid/sid_guard",
            if active.is_empty() { "未知" } else { active },
            profiles.len(),
            total_cookies,
        ),
    }
}

/// 豆包客户端 User Data 目录（Live 态，登录 Cookie/uid 检测用）。
/// 单一事实源 switcher::profile::doubao_data_dir（Windows 带 User Data 层，
/// mac 直挂 ~/Library/Application Support/Doubao——合并审查 #1）
fn doubao_live_user_data_dir() -> Option<PathBuf> {
    let dir = crate::switcher::profile::doubao_data_dir();
    dir.exists().then_some(dir)
}

/// 切换守卫的严格版：检测当前登录 uid，且**必须**在 Live User Data 的 Cookies 里验证到
/// 登录会话（sessionid/sid_guard，任一 Profile）才返回该 uid；无登录会话返回空串。
/// 背景（实测 2026-09-09 16:5x）：客户端恢复某账号快照后未登录，uid 检测链被快照自带的
/// localStorage 残留（client_device_info.userId=旧账号）骗过 → 下次切换时守卫误通过，
/// 把"未登录态"又备份进该账号槽，反复污染。Cookie 存在性无法被残留数据伪造。
pub(crate) fn detect_guard_uid_strict(state: &State<AppState>) -> String {
    let Some(uid) = detect_uid_from_local_storage(state) else {
        return String::new();
    };
    let Some(dir) = doubao_live_user_data_dir() else {
        return String::new();
    };
    match analyze_login_sessions(&dir) {
        // 有真实登录会话（非游客态）才放行回写；游客/确认无会话/检测不可用一律不回写
        //（宁可不备份，不可覆盖错；Unavailable 保守拦截维持原 fail-closed 语义）
        LoginSessionAnalysis::LoggedIn => uid,
        _ => String::new(),
    }
}

/// 退出登录后豆包客户端会残留 **6 小时有效期**的匿名(游客) sessionid，正常登录会话为
/// 30 天。sessionid 剩余有效期低于 12 小时即判为游客/临时会话——仅看"有没有 sessionid"
/// 会把它误认成登录态（实测把游客态存进了 908 槽）。
const GUEST_SESSION_MAX_REMAINING_SEC: i64 = 12 * 3600;

fn is_guest_session(remaining_sec: Option<i64>) -> bool {
    match remaining_sec {
        // 检测不到有效期信息（旧版脚本）不做判定，保持原行为
        None => false,
        Some(sec) => sec < GUEST_SESSION_MAX_REMAINING_SEC,
    }
}

/// 探测通用层：对任意 User Data 目录（Live 或快照槽位）做两段式会话探活
///（原 doubao_renew.py --probe-user-data，Rust 实现在 tasks/doubao_session::probe_slot_session）。
/// 返回最后一行摘要的 status（expired / ok / unknown / error / 空）。
/// 注意：含网络请求，须在 #[tauri::command(async)] 标记的命令中调用，防 UI 冻结。
fn probe_user_data_session_raw(user_data: &std::path::Path, user_id: &str) -> String {
    crate::tasks::doubao_session::probe_slot_session(
        user_data,
        user_id,
        crate::tasks::doubao_session::DEFAULT_PROBE_URL,
    )
    .get("status")
    .and_then(serde_json::Value::as_str)
    .unwrap_or("")
    .to_string()
}

/// 切换/一键打开前预检（仅豆包）：目标槽位存储的会话凭证在服务端是否仍有效。
/// 背景（2026-09-09 实测日志）：在豆包客户端内「退出登录」会向 passport/web/logout 申请吊销
/// 该账号的服务端会话——快照文件全部完好，但里面的会话已被服务端判死（api_probe code=
/// 710012001）；恢复后客户端启动一联网即收到 SESSION_EXPIRED 强制登出，表现为「切换成功但
/// 豆包未登录」，且只有被登出过的账号中招（未被登出的账号一切正常，即实测的不对称现象）。
/// 判 expired 时中止切换并给出补救指引；探测不可用/无法验证 fail-open 不阻断。
pub(crate) fn probe_slot_session_alive(
    data_dir: &std::path::Path,
    user_id: &str,
) -> Result<(), String> {
    let profiles = data_dir.join("data").join("profiles_doubao");
    let main_slot = profiles.join(user_id);
    // 与桥的回退逻辑对齐：主槽缺失时桥会回退 .bak，探测跟随
    let slot = if main_slot.exists() {
        main_slot
    } else {
        let bak = profiles.join(format!("{user_id}.bak"));
        if bak.exists() { bak } else { return Ok(()); } // 无快照 → 交给桥报「无快照」
    };
    if probe_user_data_session_raw(&slot, user_id) == "expired" {
        Err(format!(
            "账号 {user_id} 快照里的登录会话已在服务端失效（常见原因：曾在豆包客户端内对该账号\
             退出登录——客户端会调 passport 接口吊销该会话，此前保存的快照随之中毒）。\
             请在豆包中重新登录该账号，再「保存当前登录态」覆盖保存，之后即可正常切换"
        ))
    } else {
        // ok=有效；unknown/error/空=无法验证（网络故障等）fail-open 不阻断
        Ok(())
    }
}

/// 保存前预检（仅豆包）：Live 客户端当前会话在服务端是否仍有效。
/// 只验证本地 Cookie 存在性不够——会话可能早已被服务端吊销（客户端内退出过/被顶替），
/// 此时「保存当前登录态」存进去的就是死会话，之后每次切换该账号都未登录（实测 A 槽事故）。
/// 判 expired 时拒绝保存并给出补救指引；探测不可用/无法验证 fail-open 不阻断。
pub(crate) fn probe_live_session_alive(user_id: &str) -> Result<(), String> {
    let Some(dir) = doubao_live_user_data_dir() else {
        return Ok(()); // Live 目录不存在由 ensure_live_has_login_session 负责报错
    };
    if probe_user_data_session_raw(&dir, user_id) == "expired" {
        Err(format!(
            "当前豆包客户端的登录会话已在服务端失效（常见原因：曾在客户端内退出登录该账号，\
             或该会话被新登录顶替）——现在保存只会把死会话存进账号 {user_id} 的快照。\
             请先在豆包中重新登录，再保存当前登录态"
        ))
    } else {
        Ok(())
    }
}

/// 保存前预检：Live User Data 必须持有登录会话 Cookie，否则禁止「保存当前登录态」。
/// 返回 Err(原因) = 确认无登录会话/游客态；Ok(()) = 放行（含检测不可用 fail-open）。
pub(crate) fn ensure_live_has_login_session() -> Result<(), String> {
    let Some(dir) = doubao_live_user_data_dir() else {
        return Err("未找到豆包客户端数据目录，请先安装并登录豆包".to_string());
    };
    match analyze_login_sessions(&dir) {
        LoginSessionAnalysis::LoggedIn => Ok(()),
        // 有 sessionid 但剩余有效期 <12h = 退出登录后残留的 6h 游客会话，不是真登录
        LoginSessionAnalysis::GuestOnly { remaining } => Err(format!(
            "当前豆包客户端是游客/未登录状态（sessionid 剩余有效期仅约 {} 小时，\
             为退出登录后残留的临时会话），不能保存为账号登录态。请先在豆包中真正登录账号",
            remaining.max(0) / 3600
        )),
        LoginSessionAnalysis::NoSession { summary } => Err(format!(
            "当前豆包客户端未检测到登录会话（{summary}）——请先在豆包中登录账号再保存，\
             否则会把未登录状态存进账号槽（这正是此前账号快照反复被污染的原因）"
        )),
        // 检测不可用（Cookies 被客户端运行占用等）不阻断，保持旧行为
        LoginSessionAnalysis::Unavailable => Ok(()),
    }
}

/// 读客户端 Local Storage leveldb 的 client_device_info.userId（Rust 实现，原 doubao_chats.py --detect-uid）。
/// 内部已与抓包文件按时间戳比新鲜度（代理开着取抓包、没开取客户端本地记录）。
/// 检测失败/无结果返回 None（不阻断后续兜底链）。
fn detect_uid_from_local_storage(state: &State<AppState>) -> Option<String> {
    let v = crate::tasks::doubao_chats::detect_uid(&state);
    let uid = v.get("user_id")?.as_str()?.trim().to_string();
    (!uid.is_empty()).then_some(uid)
}

/// 从代理抓包凭证读 uid（代理 MITM 层解析 multi_sids 得到；None = 未抓到/旧格式无此字段）。
/// 凭证只进 vault（审查 P2 收敛）：经 vault::doubao_captured_get 优先读 vault ns，
/// 兼容回退旧 kv 一次。
fn read_captured_uid(state: &State<AppState>) -> Option<String> {
    let v = crate::vault::doubao_captured_get(&state.data_dir).unwrap_or(serde_json::Value::Null);
    let uid = v.get("uid")?.as_str()?.trim().to_string();
    (!uid.is_empty()).then_some(uid)
}

/// 来源①：从 User Data/Local State 的 profile.info_cache 取最近活跃 Profile 的 saman.user_id。
/// 文件缺失/无 saman 块/解析失败返回 Ok(None)。
fn detect_uid_from_local_state() -> Result<Option<String>, String> {
    // 单一事实源（合并审查 #1：mac 无 User Data 层，原手拼 join 在 mac 恒 miss）
    let path = crate::switcher::profile::doubao_data_dir().join("Local State");
    if !path.exists() {
        return Ok(None);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Local State 读取失败（忽略）: {e}");
            return Ok(None);
        }
    };
    let v: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Local State 解析失败（忽略）: {e}");
            return Ok(None);
        }
    };
    Ok(pick_uid_from_info_cache(&v))
}

/// 从 Local State JSON 提取最近活跃 Profile 的 saman.user_id（纯函数，便于测试）。
/// 优先 `profile.last_active_profiles` 的最后一个目录名，否则取 active_time 最大的含 saman Profile。
fn pick_uid_from_info_cache(v: &serde_json::Value) -> Option<String> {
    let profile = v.get("profile")?;
    let info_cache = profile.get("info_cache")?.as_object()?;

    // 路径 A：last_active_profiles（数组 of Profile 目录名），取最后一个可解析者
    if let Some(last_active) = profile
        .get("last_active_profiles")
        .and_then(|a| a.as_array())
        .filter(|a| !a.is_empty())
    {
        for dir in last_active.iter().rev() {
            if let Some(dir) = dir.as_str() {
                if let Some(uid) = info_cache
                    .get(dir)
                    .and_then(|e| e.get("saman"))
                    .and_then(|s| s.get("user_id"))
                    .and_then(|u| u.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                {
                    return Some(uid);
                }
            }
        }
    }

    // 路径 B：active_time 最大者（缺失视为 0）
    let mut best: Option<(f64, String)> = None;
    for entry in info_cache.values() {
        let uid = entry
            .get("saman")
            .and_then(|s| s.get("user_id"))
            .and_then(|u| u.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()));
        let Some(uid) = uid else { continue };
        let active = entry
            .get("active_time")
            .and_then(|t| t.as_f64())
            .unwrap_or(0.0);
        if best.as_ref().map(|(t, _)| active > *t).unwrap_or(true) {
            best = Some((active, uid));
        }
    }
    best.map(|(_, uid)| uid)
}

/// 从 public_config.json 全树递归收集 uid 候选并择优。文件缺失/解析失败返回 Ok(None)。
fn detect_uid_from_public_config() -> Result<Option<String>, String> {
    let base = crate::platform::app_support_root()
        .map_err(|e| format!("读取应用数据根目录失败: {e}"))?;
    let path = base.join("Doubao").join("public_config.json");
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("读取 public_config.json 失败: {e}"))?;
    let v: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            // 坏文件不该锁死保存流程：记日志后视为未识别（走 current_account.txt 兜底）
            eprintln!("public_config.json 解析失败（忽略）: {e}");
            return Ok(None);
        }
    };
    let mut candidates: Vec<UidCandidate> = Vec::new();
    collect_uid_candidates(&v, false, &mut candidates);
    candidates.sort_by(|a, b| {
        b.from_current_user
            .cmp(&a.from_current_user)
            .then(b.numeric.cmp(&a.numeric))
            .then(b.action_time.cmp(&a.action_time))
    });
    Ok(candidates.into_iter().next().map(|c| c.user_id))
}

#[derive(Debug)]
struct UidCandidate {
    user_id: String,
    /// 值是否为纯数字（user_id 实测为数字串；用于过滤误命中）
    numeric: bool,
    /// 祖先链是否含 current_user 键
    from_current_user: bool,
    /// 关联的 user_action_time（毫秒时间戳，越大越新）
    action_time: Option<i64>,
}

const UID_KEYS: [&str; 3] = ["user_id", "uid", "user_id_str"];
const UID_MAX_DEPTH: usize = 12;

fn collect_uid_candidates(v: &serde_json::Value, in_current_user: bool, out: &mut Vec<UidCandidate>) {
    collect_uid_candidates_impl(v, in_current_user, 0, out);
}

fn collect_uid_candidates_impl(
    v: &serde_json::Value,
    in_current_user: bool,
    depth: usize,
    out: &mut Vec<UidCandidate>,
) {
    if depth > UID_MAX_DEPTH {
        return;
    }
    match v {
        serde_json::Value::Object(map) => {
            // 本对象若同时含 uid 键与 user_action_time，则合并为一条候选
            let uid_val = UID_KEYS.iter().find_map(|k| map.get(*k));
            if let Some(uid_val) = uid_val {
                if let Some(uid) = value_to_uid(uid_val) {
                    let action_time = map
                        .get("user_action_time")
                        .and_then(|t| t.as_i64().or_else(|| t.as_str().and_then(|s| s.parse().ok())));
                    let numeric = matches!(uid_val, serde_json::Value::Number(_))
                        || uid.chars().all(|c| c.is_ascii_digit());
                    if !out.iter().any(|c| c.user_id == uid) {
                        out.push(UidCandidate { user_id: uid, numeric, from_current_user: in_current_user, action_time });
                    }
                }
            }
            for (k, child) in map {
                if UID_KEYS.contains(&k.as_str()) {
                    continue; // 已在对象层取值，不把 uid 值当子树再搜
                }
                // 仅当下降进入 current_user 对象本身时才置位（不能污染兄弟子树，
                // 如 text_picker.current_user 与 text_picker.users 是平级语义）
                let child_in_current = in_current_user || k == "current_user";
                collect_uid_candidates_impl(child, child_in_current, depth + 1, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_uid_candidates_impl(item, in_current_user, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// uid 值规整：字符串去空白 / 数字转字符串；空值或超长视为无效。
fn value_to_uid(v: &serde_json::Value) -> Option<String> {
    let s = match v {
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    Some(s)
}

// ── P3 会话续期 ──────────────────────────────────────────────────────────────
//
// 实测结论（2026-09-08，本机 Doubao Chromium 147）：
// 桌面客户端的 cookie 值（sessionid/sid_guard 等）在 Chromium os_crypt 之下还有一层客户端级
// 加密——v10/DPAPI + AES-GCM 解出的明文仍为二进制密文（GCM tag 验证通过），无法离线得到
// 明文 sessionid。因此续期主路径为 KeepAlive（让豆包客户端自己联网滑动续期 sid_guard），
// 探活巡检对池内明文 sessionid 生效（手动录入 manual 或代理抓包 proxy 来源均可，两者同为明文）。

/// 运行 KeepAlive：启动豆包 → 等待会话联网刷新（8s）→ 优雅关闭（运行中则跳过）。
/// NDJSON 进度走 keepalive-progress / keepalive-done 事件，完成后记录池级保活时间戳。
/// （原经 PS 桥子进程，switcher Rust 化后进程内直调，终态由 run_action 返回值承载）
#[tauri::command]
pub fn doubao_keepalive_run(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    let args = crate::switcher::RunArgs {
        action: crate::switcher::Action::KeepAlive,
        target_app: crate::switcher::TargetApp::Doubao,
        user_id: None,
        proxy_port: None,
        include_indexeddb: false,
        expected_current_uid: String::new(),
        machine_id_override: None,
        device_id_override: None,
        data_dir: state.data_dir.clone(),
    };
    let app2 = app.clone();
    let data_dir = state.data_dir.clone();
    let st2 = state.inner().clone();
    std::thread::spawn(move || {
        // issue #44：与切换管线对齐——panic 时 keepalive-done 仍会发射，前端不会永久锁在保活中
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let sink = crate::switcher::TauriSink::new(&app2, "keepalive-progress", &data_dir);
            crate::switcher::run_action(args, &sink)
        }));
        let ok = matches!(&result, Ok(Ok(_)));
        super::switch::finish_action_thread(&app2, "keepalive-done", &data_dir, result, serde_json::Value::Null);
        if ok {
            // 记录池级保活时间戳 + 运维历史（写入失败不影响保活结果；SQLite 化 P3 经 store）
            // 读-改-写互斥：后台线程写点持池锁，块作用域缩短临界区
            {
                let _guard = st2.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut pool = load_pool(&st2);
                pool.last_keepalive_at = Some(fs_utils::now_ts());
                let _ = save_pool(&st2, &pool);
            }
            append_history_event(
                &data_dir,
                serde_json::json!({
                    "ts": fs_utils::now_ts(), "kind": "keepalive", "ok": true,
                    "summary": "KeepAlive 保活完成", "source": "app",
                }),
            );
        }
    });
    Ok(())
}

// ── P4 会员额度 ──────────────────────────────────────────────────────────────
//
// 端点现状：豆包会员额度接口为 www.doubao.com 已登录 XHR，社区无公开文档，
// 须用户抓包（内置代理）固化后填入 settings.doubao_quota_url。
// 本命令为框架：凭证（池内明文 sessionid，manual/proxy 来源均可）+ 可配置端点 + 宽容解析，
// 端点就绪后前端即可展示会员等级 / 到期时间 / 剩余额度条。

/// 查询账号会员额度（Rust 直调 tasks::doubao_quota，网络请求可达数秒，async 派发避免阻塞 UI）
#[tauri::command(async)]
pub fn doubao_quota_fetch(state: State<AppState>, user_id: String) -> Result<serde_json::Value, String> {
    // uid 作为额度缓存/运维历史的账号键，入口先做防注入校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    let url = state
        .settings()
        .doubao_quota_url
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .ok_or("会员额度接口未配置：请先在豆包「环境配置」填入抓包固化的额度接口地址")?;
    if !url.starts_with("http") {
        return Err(format!("额度接口地址无效: {url}（需以 http(s):// 开头）"));
    }
    let summary = crate::tasks::doubao_quota::fetch_single(&state, user_id.trim(), &url)?;
    // 成功后把解析结果回写账号池（额度缓存），供列表徽标/悬停提示展示
    if let Some(parsed) = summary.get("parsed") {
        match update_quota_cache(&state, user_id.trim(), parsed) {
            Ok(quote_summary) => {
                append_history(
                    &state,
                    serde_json::json!({
                        "ts": fs_utils::now_ts(),
                        "kind": "quota",
                        "uid": user_id.trim(),
                        "ok": true,
                        "level": parsed.get("level"),
                        "summary": quote_summary,
                        "windows": windows_of_parsed(parsed),
                        "source": "app",
                    }),
                );
            }
            Err(e) => {
                fs_utils::app_log(&state.data_dir, &format!("额度缓存回写失败: {e}"));
            }
        }
    }
    Ok(summary)
}

/// 把额度查询解析结果回写账号池（quota_level/expire/summary/checked_at）。
/// level 为空 = 免费或未识别，仍记录 checked_at，前端据此显示「免费」标识。
/// 成功时返回一句话摘要（供运维历史事件复用）。
fn update_quota_cache(state: &State<AppState>, uid: &str, parsed: &serde_json::Value) -> Result<Option<String>, String> {
    // detail 只读探针（2026-10-28 解耦）：顺手回写累计获得额度/签到状态快照——
    // 额度数值与签到动作无关，会话有效即可查。探针失败不影响本函数主流程。
    // 审查修复（2026-10-28）：探针含网络调用，必须在锁外执行——
    // 原先放在临界区内会阻塞一切池读写（切换/保存/巡检回写全部卡住）。
    // 审查修复（2026-10-29 L4）：手动刷新额度时探针串行叠加在 quota 查询之后，
    // 用 8s 短超时（轻量只读端点，巡检批量路径仍用 15s）压缩单账号刷新耗时。
    let probe = {
        let pool = load_pool(state);
        pool.accounts
            .iter()
            .find(|a| a.user_id == uid)
            .and_then(|a| a.session_id.clone().map(|sid| (sid, a.sid_guard.clone())))
            .and_then(|(sid, sg)| {
                let agent = crate::tasks::http_agent(8);
                crate::tasks::doubao_checkin::detail_probe(&agent, &state.data_dir, &sid, sg.as_deref(), None)
            })
    };
    // 读-改-写互斥：罩住 load→改→save 段，防旧副本整文档覆盖
    let _guard = state.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(state);
    let Some(acc) = pool.accounts.iter_mut().find(|a| a.user_id == uid) else {
        // 未入池账号（仅快照）不缓存额度；入池后首次查询即可
        return Ok(None);
    };
    let level = parsed.get("level").and_then(|l| match l {
        serde_json::Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let expire = parsed
        .get("expire_at")
        .and_then(|e| e.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // 额度条目 → 一句话摘要（展示口径统一归口 tasks::doubao_quota::summarize_parsed，
    // 与 CLI 批量巡检 run_batch 完全同构）
    let summary = crate::tasks::doubao_quota::summarize_parsed(parsed);
    acc.quota_level = level;
    acc.quota_expire_at = expire;
    acc.quota_summary = summary.clone();
    acc.quota_checked_at = Some(fs_utils::now_ts());
    if let Some(d) = probe {
        acc.quota_total = d.get("total_amount").and_then(serde_json::Value::as_i64);
        acc.checkin_continuous_days = d.get("continuous_days").and_then(serde_json::Value::as_i64);
        acc.checkin_last_date = d
            .get("last_checkin_date")
            .and_then(serde_json::Value::as_str)
            .map(|s| s.to_string());
    }
    save_pool(state, &pool)?;
    Ok(summary)
}

// ── 运维历史（B2 健康度 / A2 额度趋势的数据源）───────────────────────────────
// data/doubao_health_history.json：{events: [...]}，滚动保留最近 HISTORY_MAX 条。
// 事件 schema（与 tasks/doubao_quota.rs 批量巡检 run_batch 同构）：
//   { ts, kind: "keepalive"|"renew"|"quota", ok, uid?, level?, summary, windows?, source? }

const HISTORY_MAX: usize = 400;

/// 追加一条运维历史事件（data_dir 为应用数据根目录）
fn append_history_event(data_dir: &std::path::Path, event: serde_json::Value) {
    // SQLite 化（P3）：doubao_health_events 表（HISTORY_MAX 上限裁剪保留）
    let store = crate::store::db(data_dir);
    let mut events = crate::store::docs::doubao_health_load(&store);
    events.push(event);
    if events.len() > HISTORY_MAX {
        events.drain(0..events.len() - HISTORY_MAX);
    }
    // 写失败落 app_log（2026-12 审查 P3-4，对齐 tasks/doubao_checkin 同函数口径）：
    // 运维历史是健康度卡唯一数据源，静默丢失难排查
    if let Err(e) = crate::store::docs::doubao_health_save(&store, &events) {
        fs_utils::app_log(
            data_dir,
            &format!("[doubao] 运维历史写入失败（本次事件可能丢失）: {e}"),
        );
    }
}

fn append_history(state: &AppState, event: serde_json::Value) {
    append_history_event(&state.data_dir, event);
}

/// 读取运维历史（旧→新），前端据此渲染健康度卡与额度趋势
#[tauri::command]
pub fn doubao_history(state: State<AppState>) -> Result<Vec<serde_json::Value>, String> {
    // SQLite 化（P3）：doubao_health_events 表
    Ok(crate::store::docs::doubao_health_load(&crate::store::db(&state.data_dir)))
}

/// 从额度解析结果提取窗口数组（A2 趋势图数据点）
fn windows_of_parsed(parsed: &serde_json::Value) -> Vec<serde_json::Value> {
    parsed
        .get("items")
        .and_then(|i| i.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|it| {
                    let pct = it.get("used_percent")?.as_f64()?;
                    Some(serde_json::json!({
                        "name": it.get("name").and_then(|s| s.as_str()).unwrap_or("额度"),
                        "used_percent": pct,
                        "reset_at": it.get("reset_at").and_then(|s| s.as_str()).unwrap_or_default(),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 代理自动抓到的豆包会话凭证（代理 MITM 层写 data/doubao_captured_credentials.json）。
/// 流程：启动代理 → 浏览器走系统代理登录网页版 doubao.com → 代理从 Cookie 中提取
/// sessionid / sid_guard 落盘 → 本命令读取最新一份，供编辑弹框一键填充。
#[derive(serde::Serialize, Clone)]
pub struct DoubaoCapturedCredential {
    pub session_id: String,
    pub sid_guard: String,
    pub host: String,
    pub captured_at: String,
    /// ttwid 设备 Cookie（对话导出 API 必需，D2）
    pub ttwid: String,
}

#[tauri::command]
pub fn doubao_captured_credential(state: State<AppState>) -> Result<Option<DoubaoCapturedCredential>, String> {
    // 凭证只进 vault（审查 P2 收敛）：优先 vault ns，兼容回退旧 kv 一次
    let v = crate::vault::doubao_captured_get(&state.data_dir).unwrap_or(serde_json::Value::Null);
    if v.is_null() {
        return Ok(None);
    }
    let session_id = v
        .get("session_id")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    if session_id.is_empty() {
        return Ok(None);
    }
    Ok(Some(DoubaoCapturedCredential {
        session_id,
        sid_guard: v
            .get("sid_guard")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        host: v
            .get("host")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        captured_at: v
            .get("captured_at")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        ttwid: v
            .get("ttwid")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
    }))
}

/// 写入账号会话凭证的公共实现（session_source 标记来源）。
/// session_id 传 None 或空串 = 清除该字段；sid_guard 传 Some（含空串）= 更新（空串清除）、
/// None = 保留旧值；ttwid 仅在传 Some 时更新（None = 保留）。
/// sid_guard/ttwid 的 None=保留语义（2026-12 三轮审查 P2 修正）：代理抓包缺该字段
/// 时传 None 不再抹掉账号已存值——此前 None 与空串同为无条件清除，auto_apply
/// 传 None 的「不覆盖旧值」修复实为 no-op。
/// auto_create=false（代理抓包路径）：账号不存在时直接报错不建号——抓包流量可能来自
/// 浏览器网页版/其他字节系应用（实测曾把网页版账号 232 自动建进池里），用户要求
/// 代理只"识别 sessionid 信息"回写已知账号，新账号一律走「保存当前登录态」手动收录。
fn apply_credential(
    state: &State<AppState>,
    pool: &mut DoubaoAccountPool,
    user_id: &str,
    session_id: Option<String>,
    sid_guard: Option<String>,
    ttwid: Option<String>,
    source: &str,
    auto_create: bool,
) -> Result<(), String> {
    // 仅快照、未入池的账号（PS 桥自动备份产生）允许直接补凭证：手动路径自动入池
    if !pool.accounts.iter().any(|a| a.user_id == user_id) {
        if !auto_create {
            return Err(format!("账号 {user_id} 未入池，跳过代理回写（不自动创建账号）"));
        }
        pool.accounts.push(DoubaoAccount {
            name: user_id.to_string(),
            note: String::new(),
            group_id: None,
            user_id: user_id.to_string(),
            added_at: fs_utils::now_ts(),
            last_active_at: None,
            session_id: None,
            sid_guard: None,
            session_expire_at: None,
            expired: None,
            cookies_synced_at: None,
            last_renew_at: None,
            session_source: None,
            ttwid: None,
            quota_level: None,
            quota_expire_at: None,
            quota_summary: None,
            quota_checked_at: None,
            quota_total: None,
            checkin_continuous_days: None,
            checkin_last_date: None,
            checkin_last_run_at: None,
        });
    }
    let acc = pool
        .accounts
        .iter_mut()
        .find(|a| a.user_id == user_id)
        .ok_or_else(|| format!("账号 {user_id} 入池失败"))?;
    let pool_snapshot_session_id = acc.session_id.clone();
    acc.session_id = session_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    // sid_guard：None=保留旧值（代理抓包缺字段不覆盖）；Some 含空串=清除（手动编辑清空）
    if let Some(sg) = sid_guard {
        acc.sid_guard = Some(sg.trim().to_string()).filter(|s| !s.is_empty());
    }
    if let Some(t) = ttwid {
        acc.ttwid = Some(t.trim().to_string()).filter(|s| !s.is_empty());
    }
    acc.session_expire_at = if acc.sid_guard.is_some() {
        // sid_guard 到期时间由 python 巡检解析；此处简单重置为未知
        None
    } else {
        acc.session_expire_at.clone()
    };
    // expired 重置收敛（2026-12 审查 M-3）：仅 session_id 真实变化时清除「需重登」标记——
    // ttwid 轮换等不携带新会话的抓包路径不得抹掉 checkin/quota 刚置的登录失效标记
    // （710012001 置位后会话并未恢复，标记消失会让前端「需重登」徽标闪断）。
    // 代理轮换回写同理（2026-12 审查）：客户端会话轮换回写新凭证（session_id 变化）
    // 时清除 expired——会话已换成新一代，expired=true 滞留会让前端「需重登」徽标
    // 误报；凭证回写进 vault 前先完成本判定（快照在 apply_credential 入口已取）
    let session_changed = acc.session_id.is_some() && pool_snapshot_session_id != acc.session_id;
    if session_changed {
        acc.expired = None;
    }
    if acc.session_id.is_some() {
        acc.session_source = Some(source.to_string());
    } else {
        // 会话已清除（手动清空/抓包未携带 sessionid）：来源标记同步清空，
        // 避免前端在 session_state=none 的账号上仍显示陈旧的「live/snapshot」来源
        acc.session_source = None;
    }
    save_pool(state, pool)
}

/// 更新账号的手动录入会话凭证（可选高级功能；有凭证的账号才能走探活巡检/对话导出）
#[tauri::command]
pub fn doubao_account_set_credential(
    state: State<AppState>,
    user_id: String,
    session_id: Option<String>,
    sid_guard: Option<String>,
    ttwid: Option<String>,
) -> Result<(), String> {
    // 读-改-写互斥：罩住 load→apply_credential（内含 save）段，防旧副本整文档覆盖
    let _guard = state.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut pool = load_pool(&state);
    apply_credential(&state, &mut pool, user_id.trim(), session_id, sid_guard, ttwid, "manual", true)
}

/// 按 UserID 查询单账号完整会话凭证（session_id/sid_guard/ttwid）。
/// 列表接口已改为掩码展示（审查 P1），编辑弹框按需回填走本命令。
/// 顶层参数命名遵循仓库约定：Rust 签名 user_id，前端 invoke 传 userId 自动映射。
#[tauri::command(async)]
pub fn doubao_account_get_credential(
    state: State<AppState>,
    user_id: String,
) -> Result<serde_json::Value, String> {
    fs_utils::ensure_uid_safe(user_id.trim())?;
    let pool = load_pool(&state);
    let acc = pool
        .accounts
        .iter()
        .find(|a| a.user_id == user_id.trim())
        .ok_or_else(|| format!("账号 {user_id} 不在豆包账号池中"))?;
    Ok(serde_json::json!({
        "session_id": acc.session_id.clone().unwrap_or_default(),
        "sid_guard": acc.sid_guard.clone().unwrap_or_default(),
        "ttwid": acc.ttwid.clone().unwrap_or_default(),
    }))
}

/// 代理抓包凭证自动回写已入池账号。
/// 流程：启动代理 → 豆包客户端/网页版流量经过代理 → 代理 MITM 层抓到 sessionid/sid_guard
/// 落盘（multi_sids 按该 sessionid 解析出 uid）→ 本命令把凭证写入**该 uid 且必须已入池**的账号。
/// 目标与凭证同源于抓包文件（自洽）；未入池账号一律跳过、不自动创建（新账号走「保存当前登录态」）。
/// 返回 Some(说明) = 本次发生了写入（前端据此提示并刷新）；None = 无凭证/无 uid/未入池/内容未变。
/// async（2026-11-07 打开卡顿修复）：账号管理页每 20s 轮询本命令，同步执行会在主线程
/// 做 vault（Stronghold）快照读取 + doubao_pool_lock 同步等锁（他方 save_pool 持锁时
/// 含逐账号加密写）+ 全池 SQLite 读——主线程阻塞表现为周期性 UI 顿卡。派发到异步
/// 运行时后不再冻结 UI（阻塞成本转移到后台 worker，可接受）
#[tauri::command(async)]
pub fn doubao_credential_auto_apply(state: State<AppState>) -> Result<Option<String>, String> {
    // 读-改-写互斥：罩住 凭证/uid 读取→load→幂等检查→apply_credential（内含 save）段，
    // 防旧副本整文档覆盖；凭证与 uid 同锁内读取——两者同源于抓包文件，若锁外/锁内
    // 各读一次，窗口期可能拼出「A 凭证 + B uid」的跨账号污染（审查 P2）
    let _guard = state.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
    // 读最新抓包凭证（凭证只进 vault，审查 P2 收敛：优先 vault ns，兼容回退旧 kv 一次）
    let v = crate::vault::doubao_captured_get(&state.data_dir).unwrap_or(serde_json::Value::Null);
    if v.is_null() {
        return Ok(None);
    }
    let session_id = v
        .get("session_id")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    if session_id.is_empty() {
        return Ok(None);
    }
    let sid_guard = v
        .get("sid_guard")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    let captured_at = v
        .get("captured_at")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    let ttwid = v
        .get("ttwid")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();

    let mut pool = load_pool(&state);
    // 目标账号 = 抓包文件自带的 uid（代理 MITM 层用该请求 Cookie 里的 multi_sids
    // 按 **同一条 sessionid** 匹配出的主人）——凭证与归属天然自洽，不允许跨来源拼装。
    // 之前目标取 Local Storage/Local State/current_account.txt 等检测链、凭证取抓包文件，
    // 两条链时间窗不一致时会把 A 的 sessionid 写进 B 的账号（实测 908 与 232 的
    // sessionid 完全相同即此污染）；且抓包流量可能来自浏览器网页版/其他字节系应用，
    // 检测链给出的客户端 uid 与抓包凭证根本不是同一个会话。
    let uid = read_captured_uid(&state).unwrap_or_default();
    if uid.is_empty() {
        // 抓包未识别出 uid（无 multi_sids cookie 等）：无法可靠归属，不回写
        fs_utils::app_log(&state.data_dir, "代理凭证自动回写跳过：抓包文件未携带 uid，无法可靠归属账号");
        return Ok(None);
    }
    // 只回写已入池账号，绝不自动建号（新账号一律走「保存当前登录态」手动收录）
    if !pool.accounts.iter().any(|a| a.user_id == uid) {
        fs_utils::app_log(
            &state.data_dir,
            &format!("代理凭证自动回写跳过：抓到账号 {uid} 的凭证但未入池（不自动创建账号）"),
        );
        return Ok(None);
    }
    // 幂等：sessionid / sid_guard / ttwid 均未变化则跳过（sid_guard 会随滑动续期变化，需一并比对）。
    // 2026-12 三轮审查：抓包缺 sid_guard/ttwid = 本次未捕获该字段，视为未变——此前空串
    // 参与比对恒不等 → 每 20s 轮询误判「有变化」→ 反复 apply_credential + save_pool
    if let Some(acc) = pool.accounts.iter().find(|a| a.user_id == uid) {
        if acc.session_id.as_deref() == Some(session_id.as_str())
            && (sid_guard.is_empty() || acc.sid_guard.as_deref() == Some(sid_guard.as_str()))
            && (ttwid.is_empty() || acc.ttwid.as_deref().unwrap_or("") == ttwid)
        {
            return Ok(None);
        }
    }
    let ttwid_opt = if ttwid.is_empty() { None } else { Some(ttwid) };
    // 2026-12 审查 P3-5：抓包缺 sid_guard（部分 Cookie 形态）传 Some("") 会在
    // apply_credential 被过滤成 None，抹掉账号已存的 sid_guard 并重置 expired——
    // 「新值为空」= 本次未捕获，与 ttwid 同口径不覆盖旧值
    let sid_guard_opt = if sid_guard.is_empty() { None } else { Some(sid_guard) };
    apply_credential(&state, &mut pool, &uid, Some(session_id), sid_guard_opt, ttwid_opt, "proxy", false)?;
    Ok(Some(format!("{uid}（{captured_at} 抓到）")))
}

/// 运行续期巡检（解密诊断 cookie + 探活续期，模式由 sync_only 决定；Rust 实现，原 doubao_renew.py）。
/// 含网络请求可达数秒，async 派发线程池执行避免阻塞 UI。
#[tauri::command(async)]
pub fn doubao_renew_run(
    state: State<AppState>,
    sync_only: Option<bool>,
) -> Result<serde_json::Value, String> {
    let v = crate::tasks::doubao_session::run(&state, sync_only.unwrap_or(false), None)?;
    // 记录运维历史（B2）：巡检摘要一句话化
    let summary_txt = if v.get("renew").is_some() {
        let r = &v["renew"];
        format!(
            "有效 {} · 过期 {} · 异常 {} · 跳过 {}",
            r.get("ok").and_then(|n| n.as_i64()).unwrap_or(0),
            r.get("expired").and_then(|n| n.as_i64()).unwrap_or(0),
            r.get("error").and_then(|n| n.as_i64()).unwrap_or(0),
            r.get("skipped").and_then(|n| n.as_i64()).unwrap_or(0),
        )
    } else {
        "Cookie 诊断".to_string()
    };
    append_history(
        &state,
        serde_json::json!({
            "ts": fs_utils::now_ts(), "kind": "renew", "ok": true,
            "summary": summary_txt, "source": "app",
        }),
    );
    Ok(v)
}

/// 从 schtasks /FO LIST 输出提取首个 HH:MM（等价正则 \d{2}:\d{2}；
/// 仓库未引入 regex crate，手写字符扫描。旧实现按 ": " 切片在本地化输出
/// "Start Time: 08:30:00" / 中文行混排时可能截到错误字段）。
/// 匹配到 ASCII 数字即处于字符边界，字节切片安全。
fn extract_hhmm(text: &str) -> String {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i + 5 <= n {
        if bytes[i].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2] == b':'
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
        {
            return text[i..i + 5].to_string();
        }
        i += 1;
    }
    String::new()
}

/// schtasks /Create 失败的统一处理：记入 app_log（注册失败原本无任何痕迹）并转译常见错误。
fn schtasks_create_failure(state: &State<AppState>, task: &str, stderr: &str) -> String {
    let detail = stderr.trim();
    fs_utils::app_log(&state.data_dir, &format!("计划任务 {task} 注册失败: {detail}"));
    let is_access_denied = detail.contains("Access is denied")
        || detail.contains("ERROR: Access is denied")
        || detail.contains("拒绝访问")
        || detail.contains("权限");
    if is_access_denied {
        return "权限不足（Access Denied）：请以管理员身份运行本应用后重新注册任务".to_string();
    }
    detail.to_string()
}

/// 注册豆包会话续期每日计划任务（schtasks 直调主 exe --task-run doubao-keepalive：
/// 启动豆包 8s 联网滑动续期后关闭，switcher Rust 化后不再依赖 PS 桥）
#[tauri::command(async)]
pub fn doubao_renew_task_register(state: State<AppState>, time: String) -> Result<(), String> {
    crate::commands::misc::schtasks_gate()?;
    // 审查修复（命令注入）：原 contains(':')/len 弱校验可被 "12:3&calc" 绕过，改严格白名单
    crate::commands::misc::validate_hhmm(&time)?;
    let exe = std::env::current_exe().map_err(|e| format!("获取主程序路径失败: {e}"))?;
    // issue #112：/TR 直调主 exe——release 主程序 GUI 子系统不分配控制台，触发不弹黑框；
    // 旧 .cmd 启动器方案（/TR 261 字符上限 + cmd 黑框）随 python 运行时移除一并退役。
    // CLI 任务模式分支在 Tauri Builder 之前，不启动 GUI、不受单实例插件影响
    let tr = format!("\"{}\" --task-run doubao-keepalive", exe.to_string_lossy());
    let (ok, _stdout, stderr) = crate::commands::misc::run_schtasks(&[
        "/Create",
        "/TN",
        crate::commands::misc::DOUBAO_TASK_NAME,
        "/TR",
        tr.as_str(),
        "/SC",
        "DAILY",
        "/ST",
        time.as_str(),
        "/F",
    ])?;
    if !ok {
        return Err(schtasks_create_failure(&state, "豆包续期", &stderr));
    }
    crate::commands::misc::enable_task_wakeup_settings(crate::commands::misc::DOUBAO_TASK_NAME);
    fs_utils::app_log(&state.data_dir, &format!("豆包续期定时任务已注册: {time}（直调主 exe）"));
    Ok(())
}

// 已注册机器的一次性迁移（PS 7.2）已被 misc::try_migrate_cmd_wrapped_tasks 取代
// （issue #112：旧 .cmd 启动器 / cmd 包裹 /TR 统一重建为主 exe 直调，PS 桥时代的
// trae-switch-bridge.ps1 启动器同样被该迁移覆盖）。

/// 查询豆包续期计划任务状态（存在与否 + 触发时间）
#[tauri::command(async)]
pub fn doubao_renew_task_status(_state: State<AppState>) -> Result<String, String> {
    crate::commands::misc::schtasks_gate()?;
    let name = crate::commands::misc::DOUBAO_TASK_NAME;
    let (ok, stdout, _stderr) =
        crate::commands::misc::run_schtasks(&["/Query", "/TN", name, "/FO", "LIST"])?;
    if !ok {
        return Ok("not_registered".to_string());
    }
    // 输出形如 "Start Time: HH:MM:SS"（本地化系统可能是「开始时间:」），提取首个 HH:MM
    let time = extract_hhmm(&stdout);
    Ok(format!("registered:{time}"))
}

/// 注销豆包续期计划任务
#[tauri::command(async)]
pub fn doubao_renew_task_unregister(state: State<AppState>) -> Result<(), String> {
    crate::commands::misc::schtasks_gate()?;
    let name = crate::commands::misc::DOUBAO_TASK_NAME;
    let (ok, _stdout, stderr) =
        crate::commands::misc::run_schtasks(&["/Delete", "/TN", name, "/F"])?;
    if !ok && !stderr.contains("不存在") && !stderr.contains("does not exist") {
        return Err(stderr.trim().to_string());
    }
    fs_utils::app_log(&state.data_dir, "豆包续期定时任务已注销");
    Ok(())
}

// ── 额度定时巡检（A1/B4）：schtasks 每日调主 exe --task-run doubao-quota ────
// Rust 任务自行遍历池内有凭证账号：查额度 → 回写账号池缓存 + 运维历史；应用启动后
// 概述页健康度卡 / 账号页自动查询会读取历史与缓存展示。

/// 注册豆包额度巡检每日计划任务（schtasks 直调主 exe CLI 任务模式，原 python doubao_quota.py --all 已 Rust 化）
#[tauri::command(async)]
pub fn doubao_quota_task_register(state: State<AppState>, time: String) -> Result<(), String> {
    crate::commands::misc::schtasks_gate()?;
    // 审查修复（命令注入）：同上，弱校验改严格白名单
    crate::commands::misc::validate_hhmm(&time)?;
    let exe = std::env::current_exe().map_err(|e| format!("获取主程序路径失败: {e}"))?;
    // issue #112：/TR 直调主 exe（同 doubao_renew_task_register），不再走 .cmd 启动器
    let tr = format!("\"{}\" --task-run doubao-quota", exe.to_string_lossy());
    let (ok, _stdout, stderr) = crate::commands::misc::run_schtasks(&[
        "/Create",
        "/TN",
        crate::commands::misc::DOUBAO_QUOTA_TASK_NAME,
        "/TR",
        tr.as_str(),
        "/SC",
        "DAILY",
        "/ST",
        time.as_str(),
        "/F",
    ])?;
    if !ok {
        return Err(schtasks_create_failure(&state, "额度巡检", &stderr));
    }
    crate::commands::misc::enable_task_wakeup_settings(crate::commands::misc::DOUBAO_QUOTA_TASK_NAME);
    fs_utils::app_log(&state.data_dir, &format!("豆包额度巡检定时任务已注册: {time}（直调主 exe）"));
    Ok(())
}

/// 查询豆包额度巡检计划任务状态
#[tauri::command(async)]
pub fn doubao_quota_task_status(_state: State<AppState>) -> Result<String, String> {
    crate::commands::misc::schtasks_gate()?;
    let name = crate::commands::misc::DOUBAO_QUOTA_TASK_NAME;
    let (ok, stdout, _stderr) =
        crate::commands::misc::run_schtasks(&["/Query", "/TN", name, "/FO", "LIST"])?;
    if !ok {
        return Ok("not_registered".to_string());
    }
    let time = extract_hhmm(&stdout);
    Ok(format!("registered:{time}"))
}

/// 注销豆包额度巡检计划任务
#[tauri::command(async)]
pub fn doubao_quota_task_unregister(state: State<AppState>) -> Result<(), String> {
    crate::commands::misc::schtasks_gate()?;
    let name = crate::commands::misc::DOUBAO_QUOTA_TASK_NAME;
    let (ok, _stdout, stderr) =
        crate::commands::misc::run_schtasks(&["/Delete", "/TN", name, "/F"])?;
    if !ok && !stderr.contains("不存在") && !stderr.contains("does not exist") {
        return Err(stderr.trim().to_string());
    }
    fs_utils::app_log(&state.data_dir, "豆包额度巡检定时任务已注销");
    Ok(())
}

// ── 每日签到（需求③④）：手动签到 / 按日结果查询 / 额度看板统计 / schtasks 三命令 ──
// 执行层在 tasks/doubao_checkin.rs（detail 查状态 → landing/checkin 提交 → 落库回写）。

/// 手动签到：传 user_id 单账号；不传则全量（遍历池内有凭证账号）。
/// 含网络请求，async 防 UI 冻结。app 用于 probe 自动保活（开代理/切客户端）。
///
/// 2026-11-06 实测修复：整个执行体挪到独立 std 线程——(async) 同步命令体跑在
/// tokio 工作线程上，而 checkin 链路含 block_on（probe 保活启代理）+ ureq 同步
/// 网络，直接在工作线程上执行会（a）block_on 饿死——实测 13:03:15 发起到
/// 13:08:18 才轮到执行（5 分钟），期间保活闸门占死、后续账号全部跳过；（b）占满
/// 全部 worker 后其他命令连带排队。独立线程彻底脱离运行时上下文。
#[tauri::command(async)]
pub async fn doubao_checkin_run(
    app: AppHandle,
    state: State<'_, AppState>,
    user_id: Option<String>,
) -> Result<serde_json::Value, String> {
    let uid = user_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let state = state.inner().clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = match uid.as_deref() {
            Some(u) => crate::tasks::doubao_checkin::checkin_single(&state, Some(&app), u),
            None => crate::tasks::doubao_checkin::run_batch(&state, Some(&app), None),
        };
        let _ = tx.send(r);
    });
    // 2026-12 审查 P3-2：rx.recv() 同步阻塞会占死一个 tokio async worker——批量签到
    // 含 probe 保活（单账号等待上限 600s × N 账号）期间整个时长占死 worker，部分
    // 抵消了执行体挪独立线程的初衷。接收挪到 spawn_blocking 线程池，不占 async worker
    tokio::task::spawn_blocking(move || rx.recv().unwrap_or_else(|_| Err("签到线程异常退出".to_string())))
        .await
        .unwrap_or_else(|_| Err("签到等待任务失败".to_string()))
}

/// 额度看板统计（需求④，参考 Trae 积分看板）：账号数 / 总额度 / 今日新增额度 / 趋势
#[derive(serde::Serialize, Clone)]
pub struct DoubaoDashboardStats {
    /// 账号数（账号池全量，含未录入凭证的）
    pub account_count: u64,
    /// 总额度合计（各账号 quota_total 之和，签到/巡检回写；未回写账号按 0）
    pub quota_total: i64,
    /// 已知总额度的账号数（quota_total 已回写计数，供前端展示覆盖率）
    pub quota_known_count: u64,
    /// 今日新增额度（当日签到 reward 合计，来自按日落库）
    pub today_reward: i64,
    pub today_ok: u64,
    pub today_already: u64,
    pub today_failed: u64,
    /// 今日确定性跳过数（未投放/不可签）——单列不计失败，与 trend_from 口径对齐
    ///（2026-12 审查 P2-6）
    pub today_skip: u64,
    /// 最高连续签到天数（展示用）
    pub max_continuous_days: Option<i64>,
    /// 最近 30 天趋势（日期升序）
    pub trend: Vec<crate::doubao_checkin_results::TrendPoint>,
}

#[tauri::command(async)]
pub fn doubao_dashboard_stats(state: State<AppState>) -> Result<DoubaoDashboardStats, String> {
    // async（2026-11-07 打开卡顿修复）：豆包概述页打开即 invoke 本命令——同步命令在
    // 主线程做全池 SQLite 读 + 按日表全量反序列化，365 天 × N 账号行级数据可在主线程
    // 卡数百 ms~秒级。派发到异步运行时（同 doubao_accounts_list 惯例）
    // 账号数与总额度：账号池（快照槽孤儿账号不入统计口径，与列表主表一致）
    let pool = load_pool(&state);
    let mut quota_total = 0i64;
    let mut quota_known_count = 0u64;
    let mut max_continuous: Option<i64> = None;
    for a in &pool.accounts {
        if let Some(t) = a.quota_total {
            quota_total += t;
            quota_known_count += 1;
        }
        if let Some(d) = a.checkin_continuous_days {
            max_continuous = Some(match max_continuous {
                Some(m) => m.max(d),
                None => d,
            });
        }
    }
    // 今日签到结果 + 30 天趋势：按日落库（**只 load 一次**——此前 load 全量后，
    // query_recent 内部又 load 一次同一张表，365 天数据被全量反序列化两遍；
    // 改用 trend_from 直接复用已加载结构，打开卡顿修复的减半项）
    let results = crate::doubao_checkin_results::load(&state.data_dir);
    let today = crate::doubao_checkin_results::today_key();
    let (today_ok, today_already, today_failed, today_skip, today_reward) = results
        .days
        .get(&today)
        .map(|day| {
            let mut ok = 0u64;
            let mut already = 0u64;
            let mut failed = 0u64;
            let mut skip_n = 0u64;
            let mut reward = 0i64;
            for st in day.accounts.values() {
                match st.status.as_str() {
                    "success" => {
                        ok += 1;
                        reward += st.reward.unwrap_or(0);
                    }
                    "already" => already += 1,
                    // 2026-12 审查 P2-6：skip（未投放/确定性不可签）单列——此前 `_` 兜底
                    // 把 skip 计入失败，与 trend_from 口径（skip 单列不计失败）冲突，
                    // 同一 API 的 today_failed 与 trend[].failed 对不上
                    "skip" => skip_n += 1,
                    _ => failed += 1,
                }
            }
            (ok, already, failed, skip_n, reward)
        })
        .unwrap_or((0, 0, 0, 0, 0));
    let trend = crate::doubao_checkin_results::trend_from(&results, 30);
    Ok(DoubaoDashboardStats {
        account_count: pool.accounts.len() as u64,
        quota_total,
        quota_known_count,
        today_reward,
        today_ok,
        today_already,
        today_failed,
        today_skip,
        max_continuous_days: max_continuous,
        trend,
    })
}

/// 额度趋势明细点：单账号某日签到结果（成功/已签/失败 + 奖励额度）
#[derive(serde::Serialize, Clone)]
pub struct DoubaoDayAccountResult {
    pub user_id: String,
    pub name: String,
    /// success | already | skip | fail
    pub status: String,
    /// 签到奖励额度（success 时非空）
    pub reward: Option<i64>,
    /// 失败原因（仅 fail 时非空；旧数据 None——失败原因落库后切页/重开仍可排障）
    pub message: Option<String>,
}

/// 额度趋势单日明细：date → 逐账号结果（同 uid 同日一条，重试轮覆盖为最终态）
#[derive(serde::Serialize, Clone)]
pub struct DoubaoDayDetail {
    pub date: String,
    pub accounts: Vec<DoubaoDayAccountResult>,
}

/// 签到按日明细查询（额度看板「额度趋势」数据源）：日期升序、限量最近 N 天（默认 30，clamp 1~365）。
/// 返回逐账号明细，前端按分组 / 账号 / 时间区间自行过滤聚合（概览/看板共用一份按日落库）。
/// async（2026-11-07 打开卡顿修复）：同 doubao_dashboard_stats——全表 load 反序列化
/// 不再占主线程
#[tauri::command(async)]
pub fn doubao_checkin_results_detail(
    state: State<AppState>,
    days: Option<u32>,
) -> Result<Vec<DoubaoDayDetail>, String> {
    let results = crate::doubao_checkin_results::load(&state.data_dir);
    let days = days.unwrap_or(30).clamp(1, 365) as usize;
    let mut sorted: Vec<(&String, &crate::doubao_checkin_results::DayRecord)> =
        results.days.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let skip = sorted.len().saturating_sub(days);
    Ok(sorted
        .into_iter()
        .skip(skip)
        .map(|(date, day)| DoubaoDayDetail {
            date: date.clone(),
            accounts: day
                .accounts
                .iter()
                .map(|(uid, r)| DoubaoDayAccountResult {
                    user_id: uid.clone(),
                    name: r.name.clone(),
                    status: r.status.clone(),
                    reward: r.reward,
                    message: r.message.clone(),
                })
                .collect(),
        })
        .collect())
}

/// 注册豆包每日签到计划任务（schtasks 直调主 exe --task-run doubao-checkin，
/// 对齐 doubao_quota_task_register）
#[tauri::command(async)]
pub fn doubao_checkin_task_register(state: State<AppState>, time: String) -> Result<(), String> {
    // macOS 兼容：schtasks 门控（mac 恒 Err 明示文案，同 renew/quota 系列——
    // mac 由应用内调度器 doubao-checkin 覆盖，前端注册卡亦按平台隐藏）
    crate::commands::misc::schtasks_gate()?;
    // 命令注入防护：严格 HH:MM 白名单校验（同 quota/renew）
    crate::commands::misc::validate_hhmm(&time)?;
    let exe = std::env::current_exe().map_err(|e| format!("获取主程序路径失败: {e}"))?;
    let tr = format!("\"{}\" --task-run doubao-checkin", exe.to_string_lossy());
    let (ok, _stdout, stderr) = crate::commands::misc::run_schtasks(&[
        "/Create",
        "/TN",
        crate::commands::misc::DOUBAO_CHECKIN_TASK_NAME,
        "/TR",
        tr.as_str(),
        "/SC",
        "DAILY",
        "/ST",
        time.as_str(),
        "/F",
    ])?;
    if !ok {
        return Err(schtasks_create_failure(&state, "每日签到", &stderr));
    }
    crate::commands::misc::enable_task_wakeup_settings(crate::commands::misc::DOUBAO_CHECKIN_TASK_NAME);
    // 单一时刻源（2026-10-31 修复）：Windows 计划任务注册成功后同步 settings.doubao_checkin_hhmm，
    // 否则应用内调度（默认 09:15）与计划任务（用户自定，如 15:00）双轨时刻漂移——
    // 前端「每日任务」输入框读 settings、徽标读 schtasks，会出现 09:15/15:00 各说各话
    {
        let store = crate::store::db(&state.data_dir);
        // 原子读-改-写（审查修复）：两段式 kv_get→kv_set 与用户同时保存设置面板
        // 并发时，旧快照整体覆盖会丢对方刚写入的键；改走 kv_update 单锁合并。
        // 审查 #20：比较值无变化时返回 Ok(false) 不写盘（对齐 env.rs::persist_detected_path
        // / misc.rs 口径，消除计划任务注册重试路径的写放大）
        if let Err(e) = store.kv_update("app_settings", |v| {
            if v.get("doubao_checkin_hhmm").and_then(|x| x.as_str()) == Some(time.as_str()) {
                return Ok::<_, String>(false);
            }
            v["doubao_checkin_hhmm"] = serde_json::json!(time);
            Ok::<_, String>(true)
        }) {
            fs_utils::app_log(&state.data_dir, &format!("签到时刻写入设置失败（计划任务已注册）: {e}"));
        }
    }
    fs_utils::app_log(&state.data_dir, &format!("豆包每日签到定时任务已注册: {time}（直调主 exe）"));
    Ok(())
}

/// 查询豆包每日签到计划任务状态
#[tauri::command(async)]
pub fn doubao_checkin_task_status(_state: State<AppState>) -> Result<String, String> {
    // macOS 兼容：同上，mac 恒 Err（前端按平台门控不发起）
    crate::commands::misc::schtasks_gate()?;
    let name = crate::commands::misc::DOUBAO_CHECKIN_TASK_NAME;
    let (ok, stdout, _stderr) =
        crate::commands::misc::run_schtasks(&["/Query", "/TN", name, "/FO", "LIST"])?;
    if !ok {
        return Ok("not_registered".to_string());
    }
    let time = extract_hhmm(&stdout);
    Ok(format!("registered:{time}"))
}

/// 注销豆包每日签到计划任务
#[tauri::command(async)]
pub fn doubao_checkin_task_unregister(state: State<AppState>) -> Result<(), String> {
    // macOS 兼容：同上，mac 恒 Err（前端按平台门控不发起）
    crate::commands::misc::schtasks_gate()?;
    let name = crate::commands::misc::DOUBAO_CHECKIN_TASK_NAME;
    let (ok, _stdout, stderr) =
        crate::commands::misc::run_schtasks(&["/Delete", "/TN", name, "/F"])?;
    if !ok && !stderr.contains("不存在") && !stderr.contains("does not exist") {
        return Err(stderr.trim().to_string());
    }
    fs_utils::app_log(&state.data_dir, "豆包每日签到定时任务已注销");
    Ok(())
}

// ── C1 一键以账号打开 / C3 快照版本元数据 ────────────────────────────────────

/// 一键「以账号 X 打开豆包」：恢复该账号快照后直接拉起客户端（复用桥 Switch 动作，
/// 等价于「切换 → 等待 → 打开」两步合并为一步）。代理运行中时注入 --proxy-server，
/// 行为对齐 open_doubao_app。NDJSON 进度复用 switch-progress / switch-done 事件管线。
// async：内含会话预检 python 子进程（网络 I/O）与 detect_guard_uid_strict 子进程，防 UI 冻结
#[tauri::command(async)]
pub fn doubao_open_as_account(
    app: AppHandle,
    state: State<AppState>,
    user_id: String,
    proxy_port: Option<u16>,
) -> Result<(), String> {
    let uid = user_id.trim().to_string();
    if uid.is_empty() {
        return Err("user_id 不能为空".to_string());
    }
    // uid 直接拼进快照槽路径，先做防路径注入校验
    fs_utils::ensure_uid_safe(&uid)?;
    // 本地预检（桥 Switch 动作在关闭豆包前也会检查，这里提前给出明确错误）
    let slot = profiles_root(&state).join(&uid);
    if !slot.exists() {
        return Err(format!("账号 {uid} 无快照，请先登录该账号并保存登录态"));
    }
    // 目标快照登录 Cookie 预检：快照里没有 sessionid/sid_guard = 恢复后必然未登录
    // （此前 908 槽就是被未登录态污染后反复"切换成功但没登录"），直接拦截并告知补救方式；
    // 剩余有效期 <12h = 快照存的是游客会话，同样拦截
    match analyze_login_sessions(&slot) {
        LoginSessionAnalysis::NoSession { .. } => {
            return Err(format!(
                "账号 {uid} 的快照中未检测到登录会话（无 sessionid Cookie），恢复后必然未登录。\n\
                 请在豆包中登录该账号后重新「保存当前登录态」修复快照"
            ));
        }
        LoginSessionAnalysis::GuestOnly { .. } => {
            return Err(format!(
                "账号 {uid} 的快照保存的是游客/临时会话（sessionid 剩余有效期不足 12 小时），\
                 恢复后无法登录。\n请在豆包中登录该账号后重新「保存当前登录态」修复快照"
            ));
        }
        // LoggedIn（含会话在非活跃 Profile 的聚合判定）放行；Unavailable fail-open 不阻断
        _ => {}
    }
    // 服务端会话预检：本地 Cookie 存在≠会话在服务端仍有效。曾在客户端内退出登录该账号时
    // passport 会吊销会话（快照文件完好但已"中毒"），恢复后一联网即被强制登出。
    // 探测 expired 时中止并给出补救指引；不可验证 fail-open（见 probe_slot_session_alive）。
    probe_slot_session_alive(&state.data_dir, &uid)?;
    let include_idb = state.settings().doubao_snapshot_include_idb;
    // 防误覆盖守卫（严格版）：切换回写"当前态"到来源账号槽前，switcher 会校验检测
    // uid 与 current_account.txt 一致。这里取"uid 检测 + Live Cookies 登录会话验证"
    // 双条件——未登录时返回空串，switcher 跳过账号槽回写只备份 last
    //（防止未登录态污染账号快照）
    let expected_uid = detect_guard_uid_strict(&state);

    fs_utils::app_log(&state.data_dir, &format!("一键以账号打开豆包: user_id={uid}"));

    let args = crate::switcher::RunArgs {
        action: crate::switcher::Action::Switch,
        target_app: crate::switcher::TargetApp::Doubao,
        user_id: Some(uid),
        proxy_port: proxy_port.filter(|p| *p > 0),
        include_indexeddb: include_idb,
        expected_current_uid: expected_uid,
        machine_id_override: None,
        device_id_override: None,
        data_dir: state.data_dir.clone(),
    };
    let app2 = app.clone();
    let data_dir = state.data_dir.clone();
    // 后台线程执行（含优雅关闭 8s 等待，不阻塞命令返回）
    std::thread::spawn(move || {
        // issue #44：catch_unwind + 统一终态出口——panic 时 switch-done 仍会发射，
        // 前端不会永久停留在「切换中」（进度复用 switch-progress / switch-done 事件管线）
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let sink = crate::switcher::TauriSink::new(&app2, "switch-progress", &data_dir);
            crate::switcher::run_action(args, &sink)
        }));
        super::switch::finish_action_thread(&app2, "switch-done", &data_dir, result, serde_json::Value::Null);
    });
    Ok(())
}

/// 豆包快照版本元数据（C3）：读取槽位内 snapshot_meta.json + Last Version，
/// 供前端快照列悬停展示（schema 版本 / Chromium 版本 / 生成时间）。
/// 旧版快照无元数据 → 返回 None（前端展示「旧版快照」）。
#[derive(serde::Serialize, Clone)]
pub struct DoubaoSnapshotMeta {
    pub schema_version: i64,
    pub created_at: String,
    pub chromium_version: String,
    pub include_idb: bool,
}

#[tauri::command]
pub fn doubao_snapshot_meta(state: State<AppState>, user_id: String) -> Result<Option<DoubaoSnapshotMeta>, String> {
    // uid 直接拼进快照槽路径，先做防路径注入校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    let slot = profiles_root(&state).join(user_id.trim());
    if !slot.exists() {
        return Ok(None);
    }
    // Last Version：快照生成时的豆包（Chromium 内核）版本
    let chromium_version = std::fs::read_to_string(slot.join("Last Version"))
        .map(|s| s.trim().trim_start_matches('\u{feff}').to_string())
        .unwrap_or_default();
    let meta_path = slot.join("snapshot_meta.json");
    if !meta_path.exists() {
        // 旧版快照：无元数据文件，仅有 Last Version 时也如实返回
        if chromium_version.is_empty() {
            return Ok(None);
        }
        return Ok(Some(DoubaoSnapshotMeta {
            schema_version: 0, // 0 = 无元数据（旧版快照）
            created_at: String::new(),
            chromium_version,
            include_idb: false,
        }));
    }
    let raw = std::fs::read_to_string(&meta_path).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    Ok(Some(DoubaoSnapshotMeta {
        schema_version: v.get("schemaVersion").and_then(|s| s.as_i64()).unwrap_or(0),
        created_at: v
            .get("createdAt")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        chromium_version: v
            .get("chromiumVersion")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(chromium_version),
        include_idb: v.get("includeIndexedDB").and_then(|b| b.as_bool()).unwrap_or(false),
    }))
}

// ───────────── D1 对话数据独立备份（IndexedDB + DoubaoStorage） ─────────────
// 豆包对话正文在云端（跟账号走），本地 IndexedDB 存的是会话列表缓存/技能配置等客户端状态。
// 独立备份 = 把这些本地状态复制到 data/doubao_chats/<uid>/，与快照解耦：
// 重装/换机后先恢复对话数据再登录，客户端体验立即可用；配合云端同步，对话不丢。

/// 豆包 User Data 目录（单一事实源 switcher::profile::doubao_data_dir，
/// 合并审查 #1：Windows 带 User Data 层，mac 直挂 Doubao 根）
fn doubao_user_data_dir() -> PathBuf {
    crate::switcher::profile::doubao_data_dir()
}

/// 对话数据备份根目录：data/doubao_chats/<uid>/
fn chat_backup_dir(state: &State<AppState>, user_id: &str) -> PathBuf {
    state.data_dir.join("data").join("doubao_chats").join(user_id)
}

/// 收集 User Data 下各 Chromium Profile 的豆包对话相关目录（IndexedDB 子集 + DoubaoStorage）。
/// 返回 (profile 名, 相对路径) 列表；空 = 无可备份内容。
fn chat_source_dirs(user_data: &std::path::Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(user_data) else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let is_profile = name == "Default" || name.starts_with("Profile ");
        if !is_profile {
            continue;
        }
        // IndexedDB 下仅豆包相关库（排除飞书 iframe / 扩展等）
        let idb = p.join("IndexedDB");
        if let Ok(dbs) = std::fs::read_dir(&idb) {
            for db in dbs.flatten() {
                let dn = db.file_name().to_string_lossy().to_string();
                if dn.starts_with("chrome_doubao-") || dn.starts_with("https_www.doubao.com") {
                    out.push((name.clone(), db.path()));
                }
            }
        }
        let storage = p.join("DoubaoStorage");
        if storage.is_dir() {
            out.push((name.clone(), storage));
        }
    }
    out
}

/// 备份/恢复互斥（2026-12 三轮审查 P3）：两命令都整目录换名/删除备份目录，并发
/// （UI 双击/多窗口）会互相销毁 staging/.bak 中间产物。进程内锁足够（GUI 命令，
/// CLI 不经此路径）
static CHATDATA_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

/// 换名窗口中断自愈（2026-12 审查 P3）：备份的 staging/bak 原子换名过程中进程
/// 被杀 → dest 缺失、唯一数据滞留 <uid>.bak；此前的 info/restore 均按「没有备份」
/// 报错且无任何指向。此处检测 dest 缺失且 .bak 在位时尽力改名找回——dest 不存在，
/// rename 不会覆盖任何真实数据；失败时返回带路径指向的错误文案（仅当存在残留
/// 恢复失败才会 Err，正常「无备份」场景照旧返回 false）。
fn recover_orphaned_bak(data_dir: &std::path::Path, bak: &std::path::Path, dest: &std::path::Path, user_id: &str) -> Result<bool, String> {
    if dest.is_dir() || !bak.is_dir() {
        return Ok(false);
    }
    match std::fs::rename(bak, dest) {
        Ok(()) => {
            fs_utils::app_log(
                data_dir,
                &format!("doubao: 已自动恢复换名中断的残留对话备份 {user_id}（{} → {}）", bak.display(), dest.display()),
            );
            Ok(true)
        }
        Err(e) => Err(format!(
            "检测到残留对话备份 {}（上次备份换名中断），自动恢复失败：{e}；请手动改名为 {} 后重试",
            bak.display(),
            dest.display()
        )),
    }
}

/// 备份当前豆包本地对话数据（自动先关闭豆包：leveldb 运行中复制易损坏）。
/// 覆盖式备份（保留最新一份），结果 {ok, files, path}。
#[tauri::command(async)]
pub fn doubao_chatdata_backup(state: State<AppState>, user_id: String) -> Result<serde_json::Value, String> {
    // uid 直接拼进备份根目录且本命令会整目录删除（remove_dir_all），必须先校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    let _chatdata_guard = CHATDATA_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let user_data = doubao_user_data_dir();
    if !user_data.is_dir() {
        return Err("未找到豆包数据目录，请先安装并登录豆包".into());
    }
    let sources = chat_source_dirs(&user_data);
    if sources.is_empty() {
        return Err("未发现可备份的对话数据（IndexedDB / DoubaoStorage 为空）".into());
    }
    crate::commands::process::graceful_kill_app("Doubao")?;

    let dest_root = chat_backup_dir(&state, &user_id);
    // 2026-12 审查 P2-2：先拷到同级临时目录、全部成功后原子换名——此前先删旧备份
    // 再拷，任一文件复制失败（leveldb 被锁/IO 错误）即同时丢掉唯一旧备份 + 新备份残缺。
    // staging/bak 显式拼名（不用 with_extension：uid 含点号时扩展名歧义——uid "123.456"
    // 的 with_extension("staging") 得 "123.staging" 截断 uid，且不同 uid 碰撞到同一
    // 目录互相覆盖；对齐 switcher/copy.rs 既有先例），ensure_uid_safe 放行单点故拼接
    // 后仍为合法 uid 形态
    let staging = chat_backup_dir(&state, &format!("{user_id}.staging"));
    let _ = std::fs::remove_dir_all(&staging);
    let mut files = 0usize;
    for (profile, src) in &sources {
        // 备份内保留 profile 名，恢复时按名回写。rel 相对 **Profile 目录**（不含
        // Profile 段）：备份布局 dest/<profile>/IndexedDB/...；此前 rel 相对 User Data
        // （已含 Profile 段）又再拼一次 profile → 双重嵌套 dest/<profile>/<profile>/...，
        // 恢复时数据落到 User Data/<profile>/<profile>/IndexedDB 错误路径但报成功
        //（2026-12 审查 P2-1）
        let prof = user_data.join(profile);
        let rel = src.strip_prefix(&prof).unwrap_or(src);
        let dst = staging.join(profile).join(rel);
        files += copy_dir_recursive(src, &dst, &[])?;
    }
    if files == 0 {
        let _ = std::fs::remove_dir_all(&staging);
        return Err("复制对话数据失败（0 个文件）".into());
    }
    let meta = serde_json::json!({
        "schemaVersion": 1, "user_id": user_id, "files": files,
        "backedAt": fs_utils::now_ts(),
    });
    let _ = std::fs::write(staging.join("chat_backup_meta.json"), serde_json::to_string_pretty(&meta).unwrap_or_default());
    // 原子换名：旧备份先挪到 .bak（瞬时），staging 换名成功后清理；换名失败回滚
    // .bak，旧备份不丢
    let bak = chat_backup_dir(&state, &format!("{user_id}.bak"));
    // 孤立 .bak 先归位（2026-12 二轮审查）：dest 缺失且 .bak 在位 = 上次换名中断
    // 残留，可能是唯一数据——下方 remove_dir_all 会把它销毁，若随后 staging 换名
    // 失败（dest 本就缺失、无回滚源），唯一数据永久丢失。先改名归位再走正常轮换
    //（归位后 dest 在位 → 旧值轮换进 .bak → 新备份成功后统一清理）；归位失败
    // 中止备份并指路，不得在新备份确认前销毁残留
    if !dest_root.is_dir() && bak.is_dir() {
        recover_orphaned_bak(&state.data_dir, &bak, &dest_root, user_id.trim())
            .map_err(|e| format!("备份中止：检测到上次中断的残留备份数据，自动归位失败——{e}"))?;
    }
    let _ = std::fs::remove_dir_all(&bak);
    let old_existed = dest_root.is_dir();
    if old_existed {
        std::fs::rename(&dest_root, &bak).map_err(|e| format!("备份准备失败（旧备份保留，可重试）: {e}"))?;
    }
    if let Err(e) = std::fs::rename(&staging, &dest_root) {
        // 回滚失败如实透出（2026-12 三轮审查 P3）：旧备份滞留 .bak 路径，
        // 提示不实会误导用户以为数据安全
        let mut rolled_back = true;
        if old_existed {
            rolled_back = std::fs::rename(&bak, &dest_root).is_ok();
        }
        let _ = std::fs::remove_dir_all(&staging);
        return Err(if rolled_back {
            format!("备份落盘失败（旧备份已回滚，可重试）: {e}")
        } else {
            format!(
                "备份落盘失败且旧备份自动回滚失败：旧备份完好保留在 {}，请手动改名为 {} 后重试",
                bak.display(),
                dest_root.display()
            )
        });
    }
    // bak 清理失败落日志（审查 D-L11）：滞留 .bak 会占磁盘且下次备份的「备份准备」
    // rename 会因目标已存在而失败。首次备份（old_existed=false）成功路径 bak 必为空，
    // remove 仅可能 ENOENT——无旧备份时不落日志，防「旧备份清理失败」误导运维
    //（2026-12 合并审查 Low：首次备份成功路径误报）。非 ENOENT 的清理失败（如文件
    // 占用）在两种形态下都应留痕，否则下次备份失败时无直接归因
    if let Err(e) = std::fs::remove_dir_all(&bak) {
        if e.kind() != std::io::ErrorKind::NotFound {
            fs_utils::app_log(
                &state.data_dir,
                &format!("doubao: 旧备份清理失败（滞留 {}）: {e}", bak.display()),
            );
        }
    }
    fs_utils::app_log(&state.data_dir, &format!("doubao: 对话数据已备份 {user_id}（{files} 文件）"));
    append_history(&state, serde_json::json!({
        "ts": fs_utils::now_ts(), "kind": "chats", "ok": true,
        "uid": user_id, "summary": format!("对话数据备份 {files} 文件"), "source": "app",
    }));
    Ok(serde_json::json!({ "ok": true, "files": files, "path": dest_root.display().to_string() }))
}

/// 恢复对话数据备份到豆包 User Data（自动先关闭豆包）。
#[tauri::command(async)]
pub fn doubao_chatdata_restore(state: State<AppState>, user_id: String) -> Result<serde_json::Value, String> {
    // uid 直接拼进备份目录路径，先做防路径注入校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    // 备份/恢复互斥（2026-12 三轮审查 M-1）：restore 同样整目录读备份、并发 backup
    // 的 staging/bak 换名窗口内会读到半成品或读失败——与 backup 共用 CHATDATA_LOCK
    let _chatdata_guard = CHATDATA_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let backup = chat_backup_dir(&state, &user_id);
    if !backup.is_dir() {
        // 换名窗口中断自愈：唯一数据滞留 <uid>.bak 时先改名找回再继续
        let bak = chat_backup_dir(&state, &format!("{user_id}.bak"));
        if bak.is_dir() {
            // 探测到中断残留：恢复失败时错误文案指路（审查 Low：此前 info/restore
            // 均报「没有备份」无指向，唯一数据滞留 .bak 用户无从知晓）
            recover_orphaned_bak(&state.data_dir, &bak, &backup, user_id.trim())?;
            if !backup.is_dir() {
                return Err(format!(
                    "检测到上次备份中断的残留数据 {}（唯一数据滞留此目录），\
                     已尝试自动恢复但失败——可手动将其改名为 {} 后重试恢复",
                    bak.display(),
                    backup.display()
                ));
            }
        }
        if !backup.is_dir() {
            return Err(format!("该账号没有对话数据备份：{}", backup.display()));
        }
    }
    // 会话备份 schemaVersion 兼容门禁（审查 P1-5，语义对齐 chromium.rs 快照校验）：
    // 当前仅支持 1；未来版本备份（>1）明确拒绝，防旧版应用按 v1 布局静默错乱恢复。
    // 旧版备份无 meta / 无版本字段 → 兼容继续
    let meta_raw = std::fs::read_to_string(backup.join("chat_backup_meta.json")).unwrap_or_default();
    let meta: serde_json::Value = serde_json::from_str(&meta_raw).unwrap_or(serde_json::Value::Null);
    if let Some(v) = meta.get("schemaVersion").and_then(serde_json::Value::as_i64) {
        if v > 1 {
            return Err(format!(
                "对话数据备份 schemaVersion={v}，当前版本仅支持 1：备份由更新版本的应用生成，请升级应用后再恢复"
            ));
        }
    }
    let user_data = doubao_user_data_dir();
    if !user_data.is_dir() {
        return Err("未找到豆包数据目录，请先安装豆包".into());
    }
    crate::commands::process::graceful_kill_app("Doubao")?;
    let mut files = 0usize;
    // 遍历备份内的 profile 目录（Default / Profile N）
    for entry in std::fs::read_dir(&backup).map_err(|e| format!("读取备份失败: {e}"))?.flatten() {
        let profile = entry.file_name().to_string_lossy().to_string();
        if profile == "chat_backup_meta.json" || !entry.path().is_dir() {
            continue;
        }
        // 2026-12 审查 P2-1：旧版备份（修复前生成）为双重嵌套布局
        // <backup>/<profile>/<profile>/IndexedDB——检测到同名嵌套目录按旧布局兼容恢复；
        // 新布局（<backup>/<profile>/IndexedDB）直接镜像
        let legacy = entry.path().join(&profile);
        let src_root = if legacy.is_dir() { legacy } else { entry.path().to_path_buf() };
        let files2 = copy_dir_recursive(&src_root, &user_data.join(&profile), &[])?;
        files += files2;
    }
    if files == 0 {
        return Err("恢复失败（0 个文件）".into());
    }
    fs_utils::app_log(&state.data_dir, &format!("doubao: 对话数据已恢复 {user_id}（{files} 文件）"));
    append_history(&state, serde_json::json!({
        "ts": fs_utils::now_ts(), "kind": "chats", "ok": true,
        "uid": user_id, "summary": format!("对话数据恢复 {files} 文件"), "source": "app",
    }));
    Ok(serde_json::json!({ "ok": true, "files": files }))
}

/// 查询对话数据备份状态（供账号行展示：是否有备份 / 时间 / 文件数）。
/// async + 缓存版体积统计（2026-11-07 打开卡顿修复）：账号管理页 reload 会对
/// **每账号各 invoke 一次**本命令——同步命令跑主线程 + dir_stats 递归全遍历
/// （实测对话备份可达上万小文件、单次数秒），N 账号 Promise.all 串行挤占主线程
/// = 打开页面整个 UI 冻结数秒。`#[tauri::command(async)]` 派发到异步运行时
/// （同 doubao_accounts_list 惯例），dir_stats_cached 走 5 分钟 TTL + mtime
/// 失效缓存（命中零遍历）
#[tauri::command(async)]
pub fn doubao_chatdata_info(state: State<AppState>, user_id: String) -> Result<serde_json::Value, String> {
    // uid 直接拼进备份目录路径，先做防路径注入校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    let dir = chat_backup_dir(&state, &user_id);
    if !dir.is_dir() {
        // 只探测不改文件系统（审查 Medium：info 被 20s 轮询且不持 CHATDATA_LOCK，
        // 在此执行 recover_orphaned_bak（fs::rename 写操作）会与 backup 的两步换名
        // 窗口竞态——backup 把旧备份挪到 .bak、staging 未换名入位的瞬间，info 抢先
        // 把 .bak rename 回 dest，backup 的 staging→dest 失败且回滚 rename(bak→dest)
        // 也失败（bak 已被 info 移走），报「旧备份滞留 .bak」误导性错误。rename 一律
        // 交给均持锁的 backup/restore；info 仅如实标记残留，前端琥珀徽标+手动恢复
        // 指路口径不变
        let bak = chat_backup_dir(&state, &format!("{user_id}.bak"));
        if bak.is_dir() {
            return Ok(serde_json::json!({
                "backed": false,
                "orphaned_bak": true,
                "bak_path": bak.display().to_string(),
            }));
        }
        return Ok(serde_json::json!({ "backed": false }));
    }
    let (size, files) = crate::commands::profile::dir_stats_cached(&dir, &state.data_dir);
    let meta_raw = std::fs::read_to_string(dir.join("chat_backup_meta.json")).unwrap_or_default();
    let meta: serde_json::Value = serde_json::from_str(&meta_raw).unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({
        "backed": true, "size_bytes": size, "files": files,
        "backed_at": meta.get("backedAt").and_then(|s| s.as_str()),
    }))
}

// ───────────── D2 对话记录导出（API 拉取 → markdown/json） ─────────────

/// 导出豆包对话记录：走官方 IM API（recent_conv 列表 + chain/single 消息；Rust 实现，原 doubao_chats.py --export），
/// 输出 markdown + json 到 data/exports/。需要账号已录入凭证（sessionid/sid_guard/ttwid）。
#[tauri::command(async)]
pub fn doubao_export_chats(state: State<AppState>, user_id: String) -> Result<serde_json::Value, String> {
    // uid 用于构造导出路径，入口先做防注入校验
    fs_utils::ensure_uid_safe(user_id.trim())?;
    let v = crate::tasks::doubao_chats::export_account(&state, user_id.trim(), 50, 10)?;
    if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
        let convs = v.get("conversations").and_then(|n| n.as_i64()).unwrap_or(0);
        append_history(&state, serde_json::json!({
            "ts": fs_utils::now_ts(), "kind": "chats", "ok": true,
            "uid": user_id, "summary": format!("导出对话 {convs} 个"), "source": "app",
        }));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本机实测结构（2026-09-08，Doubao 2.27）：user_id 嵌在 text_picker.current_user 下
    const REAL_LIKE_JSON: &str = r#"{
       "text_picker": {
          "current_user": {
             "enable": true,
             "modify_version": "2.27.12",
             "user_action_time": "1788530411262",
             "user_id": "340177329338890"
          },
          "pid": "26664",
          "raw_input_hwnd": "0x51d0e60",
          "users": [ {
             "enable": true,
             "user_action_time": 1788530411262,
             "user_id": "340177329338890"
          } ]
       }
    }"#;

    #[test]
    fn detect_uid_finds_nested_user_id() {
        let v: serde_json::Value = serde_json::from_str(REAL_LIKE_JSON).unwrap();
        let mut cands = Vec::new();
        collect_uid_candidates(&v, false, &mut cands);
        cands.sort_by(|a, b| {
            b.from_current_user
                .cmp(&a.from_current_user)
                .then(b.action_time.cmp(&a.action_time))
        });
        let best = cands.first().expect("应至少识别出一个候选");
        assert_eq!(best.user_id, "340177329338890");
        assert!(best.numeric);
        assert!(best.from_current_user);
    }

    #[test]
    fn detect_uid_prefers_current_user_over_stale() {
        // 两个不同 uid：current_user 下的是旧时间戳，也应胜出
        let v: serde_json::Value = serde_json::from_str(
            r#"{"text_picker":{
                 "users":[{"user_id":"111","user_action_time":999}],
                 "current_user":{"user_id":"222","user_action_time":1}
               }}"#,
        )
        .unwrap();
        let mut cands = Vec::new();
        collect_uid_candidates(&v, false, &mut cands);
        cands.sort_by(|a, b| {
            b.from_current_user
                .cmp(&a.from_current_user)
                .then(b.action_time.cmp(&a.action_time))
        });
        assert_eq!(cands.first().unwrap().user_id, "222");
    }

    #[test]
    fn uid_value_filters_garbage() {
        assert_eq!(value_to_uid(&serde_json::json!(" 12345 ")), Some("12345".into()));
        assert_eq!(value_to_uid(&serde_json::json!(12345)), Some("12345".into()));
        assert_eq!(value_to_uid(&serde_json::json!("")), None);
        assert_eq!(value_to_uid(&serde_json::json!(true)), None);
    }

    /// Bug1 回归：登录账号识别应以 Local State 的 saman 块为准（text_picker 不随登录切换更新）
    #[test]
    fn local_state_picks_most_recent_active_profile() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"profile":{
                 "info_cache":{
                   "Default":{"active_time":1788696072.09,"name":"工作",
                              "saman":{"user_id":"908645355226505","user_name":"zhutianwei"}},
                   "Profile 6":{"name":"用户309873",
                              "saman":{"user_id":"340177329338890","user_name":"old"}}
                 }}}"#,
        )
        .unwrap();
        // Default 活跃时间更新 → 取 908645355226505（而不是字母序第一个 Profile 6）
        assert_eq!(pick_uid_from_info_cache(&v).as_deref(), Some("908645355226505"));
    }

    #[test]
    fn local_state_prefers_last_active_profiles() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"profile":{
                 "last_active_profiles":["Default","Profile 6"],
                 "info_cache":{
                   "Default":{"active_time":99.0,"saman":{"user_id":"111"}},
                   "Profile 6":{"saman":{"user_id":"222"}}}}}"#,
        )
        .unwrap();
        // last_active_profiles 最后一个（最近一次活跃）优先于 active_time
        assert_eq!(pick_uid_from_info_cache(&v).as_deref(), Some("222"));
    }

    #[test]
    fn local_state_skips_profiles_without_saman() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"profile":{"info_cache":{
                   "Default":{"active_time":1.0},
                   "Profile 6":{"active_time":2.0,"saman":{"user_id":"333"}}}}}"#,
        )
        .unwrap();
        assert_eq!(pick_uid_from_info_cache(&v).as_deref(), Some("333"));
        assert_eq!(pick_uid_from_info_cache(&serde_json::json!({"profile":{"info_cache":{}}})), None);
        assert_eq!(pick_uid_from_info_cache(&serde_json::json!({})), None);
    }

    // ── analyze_login_sessions（Issue #15 误报修复回归）────────────────────────

    /// 构造测试 Profile：Cookies 库 + 可选的 sessionid（expires_utc 为 Webkit 微秒时间戳）
    fn make_profile(ud: &std::path::Path, name: &str, session_expires: Option<i64>) {
        let dir = ud.join(name).join("Network");
        std::fs::create_dir_all(&dir).unwrap();
        let conn = rusqlite::Connection::open(dir.join("Cookies")).unwrap();
        conn.execute_batch(
            "CREATE TABLE cookies (host_key TEXT, name TEXT, expires_utc INTEGER);
             INSERT INTO cookies VALUES ('.doubao.com', 'ttwid', 99999999999000000);",
        )
        .unwrap();
        if let Some(exp) = session_expires {
            conn.execute(
                "INSERT INTO cookies VALUES ('.doubao.com', 'sessionid', ?1)",
                rusqlite::params![exp],
            )
            .unwrap();
        }
    }

    fn make_local_state(ud: &std::path::Path, last_used: &str) {
        std::fs::write(
            ud.join("Local State"),
            format!(r#"{{"profile":{{"last_used":"{last_used}"}}}}"#),
        )
        .unwrap();
    }

    fn webkit_expires_in(secs_from_now: i64) -> i64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        (now + secs_from_now + 11_644_473_600) * 1_000_000
    }

    /// 误报场景①回归：登录会话在非活跃 Profile → 聚合判定为已登录（此前误报「未检测到登录会话」）
    #[test]
    fn analyze_aggregates_session_from_non_active_profile() {
        let td = std::env::temp_dir().join(format!("aw_analyze_t1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        make_local_state(&td, "Default");
        make_profile(&td, "Default", None); // 活跃 Profile 无会话
        make_profile(&td, "Profile 1", Some(webkit_expires_in(30 * 86400))); // 真登录在别处
        assert_eq!(analyze_login_sessions(&td), LoginSessionAnalysis::LoggedIn);
        let _ = std::fs::remove_dir_all(&td);
    }

    /// 误报场景②回归：活跃 Profile 无 Cookies 库（读取失败）且其他 Profile 也无会话
    /// → Unavailable fail-open（此前误报「未检测到登录会话」）
    #[test]
    fn analyze_fails_open_when_active_profile_unreadable() {
        let td = std::env::temp_dir().join(format!("aw_analyze_t2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        make_local_state(&td, "Default");
        std::fs::create_dir_all(td.join("Default").join("Network")).unwrap(); // 无 Cookies 库
        make_profile(&td, "Profile 1", None); // 可读但无会话
        assert_eq!(analyze_login_sessions(&td), LoginSessionAnalysis::Unavailable);
        let _ = std::fs::remove_dir_all(&td);
    }

    /// 全部 Profile 读取成功且均无会话 → 确认未登录（唯一允许拦「未检测到」的路径）
    #[test]
    fn analyze_no_session_when_all_profiles_clean() {
        let td = std::env::temp_dir().join(format!("aw_analyze_t3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        make_local_state(&td, "Default");
        make_profile(&td, "Default", None);
        assert!(matches!(
            analyze_login_sessions(&td),
            LoginSessionAnalysis::NoSession { .. }
        ));
        let _ = std::fs::remove_dir_all(&td);
    }

    /// 仅剩游客会话（sessionid 剩余 <12h）→ GuestOnly（游客拦截不受聚合影响）
    #[test]
    fn analyze_guest_only_when_remaining_under_12h() {
        let td = std::env::temp_dir().join(format!("aw_analyze_t4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        make_local_state(&td, "Default");
        make_profile(&td, "Default", Some(webkit_expires_in(6 * 3600)));
        // remaining 按分析时刻重算，会略小于构造时的 6h → 范围断言而非精确断言
        match analyze_login_sessions(&td) {
            LoginSessionAnalysis::GuestOnly { remaining } => {
                assert!(remaining > 0 && remaining <= 6 * 3600, "remaining={remaining}");
            }
            other => panic!("期望 GuestOnly，实际 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&td);
    }

    /// 活跃 Profile 真登录 → LoggedIn（原主路径行为保持）
    #[test]
    fn analyze_logged_in_from_active_profile() {
        let td = std::env::temp_dir().join(format!("aw_analyze_t5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        make_local_state(&td, "Default");
        make_profile(&td, "Default", Some(webkit_expires_in(30 * 86400)));
        assert_eq!(analyze_login_sessions(&td), LoginSessionAnalysis::LoggedIn);
        let _ = std::fs::remove_dir_all(&td);
    }

    /// 无任何 Profile 目录 → Unavailable（不阻断）
    #[test]
    fn analyze_unavailable_without_profiles() {
        let td = std::env::temp_dir().join(format!("aw_analyze_t6_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        assert_eq!(analyze_login_sessions(&td), LoginSessionAnalysis::Unavailable);
        let _ = std::fs::remove_dir_all(&td);
    }
}
