//! 各文件的类型化 load/save（迁移器与运行时共用的唯一存储出口）。
//!
//! 约定：函数签名以「原文件 struct」为边界，调用方（Phase 2/3 切换后）不再感知
//! 存储介质；行文档表的 data 列 = 对应条目的 serde JSON（struct 演进零成本）。
//! KV 文档无需类型化包装（调用方直接 kv_get/kv_set 自有 struct）。

// ── P6 流水迁出：WB 每日积分快照（原 kv workbuddy_credits_history）───────────

/// 读回 {snapshots:[{date,ts,total_balance,earned,accounts}]}（按日期升序；原文件形状兼容）
pub fn wb_credits_history_load(s: &Store) -> Value {
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT date, ts, total_balance, accounts, earned FROM wb_credits_history ORDER BY date",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let accounts: String = r.get(3)?;
                    Ok(json!({
                        "date": r.get::<_, String>(0)?,
                        "ts": r.get::<_, i64>(1)?,
                        "total_balance": r.get::<_, f64>(2)?,
                        "accounts": serde_json::from_str::<Value>(&accounts)
                            .unwrap_or(Value::Array(vec![])),
                        "earned": r.get::<_, Option<f64>>(4)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    json!({ "snapshots": rows })
}

/// 同日覆盖 UPSERT（append_credits_snapshot 的落库等价物）
pub fn wb_credits_history_upsert(s: &Store, snap: &Value) -> Result<(), String> {
    let date = snap.get("date").and_then(Value::as_str).unwrap_or("").to_string();
    if date.is_empty() {
        return Err("快照缺 date 字段".into());
    }
    let ts = snap.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let total = snap.get("total_balance").and_then(Value::as_f64).unwrap_or(0.0);
    let accounts = serde_json::to_string(
        snap.get("accounts").unwrap_or(&Value::Array(vec![])),
    )
    .map_err(|e| format!("序列化失败: {e}"))?;
    let earned = snap.get("earned").and_then(Value::as_f64);
    s.with_conn(move |c| {
        c.execute(
            "INSERT INTO wb_credits_history(date, ts, total_balance, accounts, earned) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(date) DO UPDATE SET ts = excluded.ts, total_balance = excluded.total_balance, accounts = excluded.accounts, earned = excluded.earned",
            rusqlite::params![date, ts, total, accounts, earned],
        )?;
        Ok(())
    })
}

/// 365 天滚动裁剪（原 cap 语义）
pub fn wb_credits_history_prune(s: &Store) -> Result<(), String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(365))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| {
        c.execute("DELETE FROM wb_credits_history WHERE date < ?1", [cutoff.as_str()])?;
        Ok(())
    })
}

/// 全量导入（迁移器用）：{snapshots:[...]} → 逐日 upsert
pub fn wb_credits_history_save(s: &Store, root: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = root.get("snapshots").and_then(Value::as_array).unwrap_or(&empty);
    for snap in arr {
        wb_credits_history_upsert(s, snap)?;
    }
    wb_credits_history_prune(s)
}

// ── P6 流水迁出：消耗明细增量缓存（原 kv usage_history）──────────────────────

/// 读回 CacheFile 形状 Value：{fetched_at, accounts:{uid:{name,last_fetch_end_ts,daily:{date:stat},sessions:{date:[rows]}}}}
pub fn usage_history_load(s: &Store) -> Value {
    let mut out = serde_json::Map::new();
    let metas = s
        .with_conn(|c| {
            let mut stmt = c
                .prepare("SELECT uid, name, last_fetch_end_ts FROM usage_history_accounts")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    for (uid, name, ts) in metas {
        out.insert(
            uid.clone(),
            json!({"name": name, "last_fetch_end_ts": ts, "daily": {}, "sessions": {}}),
        );
    }
    let days = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT uid, date, data FROM usage_history_days")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    for (uid, date, data) in days {
        if let Some(acc) = out.get_mut(&uid).and_then(Value::as_object_mut) {
            if let Some(daily) = acc.get_mut("daily").and_then(Value::as_object_mut) {
                daily.insert(
                    date,
                    serde_json::from_str::<Value>(&data).unwrap_or(Value::Null),
                );
            }
        }
    }
    // 会话行回读（issue #82 会话明细 Tab 数据源；旧库无该表时返回空集，serde default 兜底）
    let sessions = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT uid, date, data FROM usage_history_sessions")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    for (uid, date, data) in sessions {
        if let Some(acc) = out.get_mut(&uid).and_then(Value::as_object_mut) {
            if let Some(list) = acc.get_mut("sessions").and_then(Value::as_object_mut) {
                list.insert(
                    date,
                    serde_json::from_str::<Value>(&data).unwrap_or(Value::Array(vec![])),
                );
            }
        }
    }
    let meta: Value = s.kv_get("usage_history_meta");
    json!({
        "fetched_at": meta.get("fetched_at").and_then(Value::as_i64),
        "accounts": out,
    })
}
pub fn usage_history_save(s: &Store, root: &Value) -> Result<(), String> {
    let empty_map = serde_json::Map::new();
    let accounts = root.get("accounts").and_then(Value::as_object).unwrap_or(&empty_map);
    let fetched_at = root.get("fetched_at").cloned().unwrap_or(Value::Null);
    // fetched_at 回写并入主事务（审查修复）：原在 COMMIT 后单独 kv_set——写失败
    // 时三表已换新而 fetched_at 停留旧值，看板「最后同步时间」显示失真。
    // 注意不能调 kv_set/独立 prune 函数（内部再 with_conn，std Mutex 不可重入
    // 必自死锁，见 codearts_usage_daily_upsert_prunes_outside_conn_lock 测试注释），
    // 须在闭包内对 c 直接执行 SQL
    let meta_json = serde_json::to_string(&json!({ "fetched_at": fetched_at }))
        .map_err(|e| format!("序列化失败: {e}"))?;
    // 365 天滚动裁剪 cutoff 也在闭包外计算（与 meta_json 同批）——闭包内仅做
    // rusqlite 操作的纪律声明保持成立（chrono 不取锁无死锁风险，但守纪律防漂移）
    let prune_cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(365))
        .format("%Y-%m-%d")
        .to_string();
    // 序列化在事务外完成（闭包内仅做 rusqlite 操作）
    let mut metas: Vec<(String, String, Option<i64>)> = Vec::with_capacity(accounts.len());
    let mut day_rows: Vec<(String, String, String)> = Vec::new();
    let mut session_rows: Vec<(String, String, String)> = Vec::new();
    for (uid, acc) in accounts {
        metas.push((
            uid.clone(),
            acc.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            acc.get("last_fetch_end_ts").and_then(Value::as_i64),
        ));
        if let Some(daily) = acc.get("daily").and_then(Value::as_object) {
            for (date, stat) in daily {
                day_rows.push((
                    uid.clone(),
                    date.clone(),
                    serde_json::to_string(stat).map_err(|e| format!("序列化失败: {e}"))?,
                ));
            }
        }
        // 会话行明细同事务落库（issue #82；缺键 = 旧调用方/旧缓存，视为无会话行）
        if let Some(sessions) = acc.get("sessions").and_then(Value::as_object) {
            for (date, list) in sessions {
                session_rows.push((
                    uid.clone(),
                    date.clone(),
                    serde_json::to_string(list).map_err(|e| format!("序列化失败: {e}"))?,
                ));
            }
        }
    }
    // 增量 UPSERT（午夜窗口缩短持锁）：原实现整表 `DELETE + 全量 INSERT`，
    // 在 23:45–23:50 重任务窗口会长时间占住单连接锁，与主线程轮询命令争用。
    // 改为按主键 upsert，只写本次快照涉及的行：
    //   - 行主键 = (uid, date)；同一 (uid,date) 的统计是整值覆盖语义，UPSERT 等价；
    //   - 本次未提及的旧行保留（原整表删会抹掉其他账号/更早日期的历史，
    //     而调用方传入的是「当前全量缓存」，二者最终结果一致）；
    //   - 只有「账号被移除」或「会话窗口整体替换」才需删除，由下面的
    //     reconcile 段按 uid 集合差集补删（避免幽灵行）。
    s.with_conn(move |c| {
        c.execute_batch("BEGIN;")?;
        {
            let mut meta = c.prepare(
                "INSERT INTO usage_history_accounts(uid, name, last_fetch_end_ts, updated_at)
                 VALUES(?1, ?2, ?3, datetime('now','localtime'))
                 ON CONFLICT(uid) DO UPDATE SET
                   name = excluded.name,
                   last_fetch_end_ts = excluded.last_fetch_end_ts,
                   updated_at = excluded.updated_at",
            )?;
            let mut day = c.prepare(
                "INSERT INTO usage_history_days(uid, date, data) VALUES(?1, ?2, ?3)
                 ON CONFLICT(uid, date) DO UPDATE SET data = excluded.data",
            )?;
            let mut sess = c.prepare(
                "INSERT INTO usage_history_sessions(uid, date, data) VALUES(?1, ?2, ?3)
                 ON CONFLICT(uid, date) DO UPDATE SET data = excluded.data",
            )?;
            for (uid, name, ts) in &metas {
                meta.execute(rusqlite::params![uid, name, ts])?;
            }
            for (uid, date, text) in &day_rows {
                day.execute(rusqlite::params![uid, date, text])?;
            }
            for (uid, date, text) in &session_rows {
                sess.execute(rusqlite::params![uid, date, text])?;
            }
            // 幽灵行清理（原整表 DELETE 的等价语义）：本次快照是「当前全量账号集」，
            // 不在集合内的 uid 行应被移除（账号被删/改名），否则旧 uid 的
            // 日/会话行会永久残留并被查询层聚合进看板
            let keep: Vec<String> = metas.iter().map(|(u, _, _)| u.clone()).collect();
            if keep.is_empty() {
                // 空账号集：与旧实现一致，三表全清（避免「空快照」反而保留全部旧行）
                c.execute("DELETE FROM usage_history_accounts", [])?;
                c.execute("DELETE FROM usage_history_days", [])?;
                c.execute("DELETE FROM usage_history_sessions", [])?;
            } else {
                let placeholders = keep
                    .iter()
                    .map(|_| "?")
                    .collect::<Vec<_>>()
                    .join(",");
                for table in ["usage_history_accounts", "usage_history_days", "usage_history_sessions"] {
                    let sql = format!("DELETE FROM {table} WHERE uid NOT IN ({placeholders})");
                    let mut stmt = c.prepare(&sql)?;
                    stmt.execute(rusqlite::params_from_iter(keep.iter()))?;
                }
            }
        }
        // 365 天滚动裁剪（原实现无界增长，P6 修复）并入主事务（审查修复）：裁剪
        // 失败原会静默丢尾巴且与写入分属两事务；闭包内直接执行避免重入死锁
        c.execute("DELETE FROM usage_history_days WHERE date < ?1", [prune_cutoff.as_str()])?;
        c.execute("DELETE FROM usage_history_sessions WHERE date < ?1", [prune_cutoff.as_str()])?;
        // fetched_at 回写 kv（原文件顶层字段）
        c.execute(
            "INSERT INTO kv(key, content, updated_at) VALUES('usage_history_meta', ?1, datetime('now','localtime'))
             ON CONFLICT(key) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
            rusqlite::params![meta_json],
        )?;
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── P6 流水迁出：会话粘性绑定（原 kv wb_sticky_sessions）─────────────────────

/// 读回 {version, bindings:[...]}（按 last_seen 升序 = 原内存序近似）
pub fn sticky_bindings_load(s: &Store) -> Value {
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT key, uid, conv_id, last_seen, explicit FROM sticky_bindings ORDER BY last_seen",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(json!({
                        "key": r.get::<_, String>(0)?,
                        "uid": r.get::<_, String>(1)?,
                        "conv_id": r.get::<_, String>(2)?,
                        "last_seen": r.get::<_, i64>(3)?,
                        "explicit": r.get::<_, i64>(4)? != 0,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    json!({ "version": 1, "bindings": rows })
}

/// 整表替换（save 的落库等价物；过期项由调用方 evict 后传入）。
/// 多池并存时请用 [sticky_bindings_save_ns]（本函数仅遗留种子/单池场景使用）。
pub fn sticky_bindings_save(s: &Store, root: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = root.get("bindings").and_then(Value::as_array).unwrap_or(&empty);
    s.with_conn(|c| {
        c.execute_batch("BEGIN; DELETE FROM sticky_bindings;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO sticky_bindings(key, uid, conv_id, last_seen, explicit, updated_at) VALUES(?1, ?2, ?3, ?4, ?5, datetime('now','localtime'))",
            )?;
            for b in arr {
                stmt.execute(rusqlite::params![
                    b.get("key").and_then(Value::as_str).unwrap_or(""),
                    b.get("uid").and_then(Value::as_str).unwrap_or(""),
                    b.get("conv_id").and_then(Value::as_str).unwrap_or(""),
                    b.get("last_seen").and_then(Value::as_i64).unwrap_or(0),
                    (b.get("explicit").and_then(Value::as_bool).unwrap_or(false)) as i64,
                ])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

/// 命名空间范围替换（F-80-余 v2 多池共用 sticky_bindings 表）：
/// 仅删除并写入归属 `ns` 的键，其他命名空间（`other_ns`）的行原样保留——
/// 多池 StickyStore 并存时整表替换会互删对方运行期新增的绑定（审查 P1）。
/// 归属规则与 wb_sticky::owns_key 一致：ns 非空 = key 以 ns 前缀开头；
/// ns 空 = key 不以任何 other_ns 前缀开头（other_ns 为空时退化为整表删除，
/// 与 [sticky_bindings_save] 等价）。LIKE 模式由常量前缀经参数绑定构造，
/// ns 不得含 LIKE 通配符 %/_（当前登记命名空间均满足）。
pub fn sticky_bindings_save_ns(
    s: &Store,
    root: &Value,
    ns: &str,
    other_ns: &[&str],
) -> Result<(), String> {
    let empty = Vec::new();
    let arr = root.get("bindings").and_then(Value::as_array).unwrap_or(&empty);
    s.with_conn(|c| {
        c.execute_batch("BEGIN;")?;
        if ns.is_empty() && other_ns.is_empty() {
            c.execute_batch("DELETE FROM sticky_bindings;")?;
        } else if ns.is_empty() {
            // 无前缀键（WB/遗留）：删除不属于任何已登记命名空间的行。
            // 逐前缀 NOT LIKE 后 AND 连接（≡ NOT(任一前缀命中)）。曾误写
            // LIKE+AND 的恒假条件——单个 key 不可能同时命中两个前缀模式，
            // DELETE 恒 0 行：过期绑定永不清理，且残留行占主键使后续 INSERT
            // 整事务回滚，WB 池粘性绑定在首次落库成功后永久失效（审查 major）
            // 防御：过滤 other_ns 中的空串——空串的 LIKE '%' 模式会让 NOT LIKE 恒假
            // （DELETE 0 行 → 残留行占主键 → INSERT 整事务回滚，与已修复的旧 bug 同构）
            let other_ns: Vec<&str> = other_ns.iter().copied().filter(|p| !p.is_empty()).collect();
            if other_ns.is_empty() {
                // 无任何有效已登记命名空间 → 退化为整表删除（与上方全空分支等价）
                c.execute_batch("DELETE FROM sticky_bindings;")?;
            } else {
                let conds: Vec<String> =
                    other_ns.iter().map(|_| "key NOT LIKE ?".to_string()).collect();
                let sql = format!("DELETE FROM sticky_bindings WHERE {}", conds.join(" AND "));
                let mut stmt = c.prepare(&sql)?;
                let patterns: Vec<String> = other_ns.iter().map(|p| format!("{}%", p)).collect();
                stmt.execute(rusqlite::params_from_iter(patterns.iter()))?;
            }
        } else {
            let mut stmt = c.prepare("DELETE FROM sticky_bindings WHERE key LIKE ?")?;
            stmt.execute(rusqlite::params![format!("{}%", ns)])?;
        }
        {
            let mut stmt = c.prepare(
                "INSERT INTO sticky_bindings(key, uid, conv_id, last_seen, explicit, updated_at) VALUES(?1, ?2, ?3, ?4, ?5, datetime('now','localtime'))",
            )?;
            for b in arr {
                stmt.execute(rusqlite::params![
                    b.get("key").and_then(Value::as_str).unwrap_or(""),
                    b.get("uid").and_then(Value::as_str).unwrap_or(""),
                    b.get("conv_id").and_then(Value::as_str).unwrap_or(""),
                    b.get("last_seen").and_then(Value::as_i64).unwrap_or(0),
                    (b.get("explicit").and_then(Value::as_bool).unwrap_or(false)) as i64,
                ])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AccountsFile, RemainingCreditsFile};

    fn tmp_store(tag: &str) -> (std::path::PathBuf, super::super::Arc<Store>) {
        let d = std::env::temp_dir().join(format!("twa_docs_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let s = super::super::db(&d);
        (d, s)
    }

    /// 占位主键避让（审查修复）：真实 id 恰为 "__idxN" 时整表替换不得因主键冲突
    /// 整事务失败（旧行为：DELETE+裸 INSERT 无 ON CONFLICT，撞名即保存永久失败）
    #[test]
    fn wb_pool_save_placeholder_avoids_real_id_collision() {
        use serde_json::json;
        let (_dir, s) = tmp_store("wbpool");
        let pool = json!({"accounts": [
            {"id": "__idx3", "name": "真实撞名账号"},
            {"name": "无 id 账号"}
        ]});
        super::wb_pool_save(&s, &pool).unwrap();
        let reloaded = super::wb_pool_load(&s);
        let accounts = reloaded["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2, "两行均落库");
        assert_eq!(accounts[0]["id"], "__idx3", "真实 id 原样保留");
        // 连续无 id 账号各自取得不冲突占位主键（占位 pk 只存行表 pk 列，
        // 不回写 JSON payload——须查表主键列验证）
        let pool2 = json!({"accounts": [
            {"name": "甲"}, {"name": "乙"}, {"name": "丙"}
        ]});
        super::wb_pool_save(&s, &pool2).unwrap();
        let pks: Vec<String> = s
            .with_conn(|c| {
                let mut stmt = c.prepare("SELECT pk FROM wb_accounts")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .unwrap();
        assert_eq!(pks.len(), 3);
        let unique = pks.iter().cloned().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), 3, "占位主键互不冲突: {pks:?}");
    }

    /// 审查修复（M7）：rows_replace_with_kv 单事务原语回环——行表替换与 kv 元数据
    /// 同事务生效（api_keys_save 最敏感：Key 行与鉴权开关不得分叉）。
    #[test]
    fn rows_replace_with_kv_roundtrip_via_api_keys_save() {
        use crate::api_server::api_keys::ApiKeyEntry;
        let (_dir, s) = tmp_store("rrkv");

        // 经真实调用点 api_keys_save 写入：行表 + 鉴权开关一次落库
        let entry: ApiKeyEntry =
            serde_json::from_value(json!({ "id": "k1", "name": "测试Key", "key": "sk-test" })).unwrap();
        api_keys_save(&s, &ApiKeysFile { keys: vec![entry], auth_disabled: true }).unwrap();
        let loaded = api_keys_load(&s);
        assert_eq!(loaded.keys.len(), 1, "Key 行随调用点写入");
        assert_eq!(loaded.keys[0].id, "k1");
        assert!(loaded.auth_disabled, "鉴权开关与 Key 行同事务写入，不得缺失");

        // 原语直测：整表替换 + kv 键覆盖，同事务内双双生效
        let rows = vec![("k2".to_string(), json!({ "id": "k2", "name": "n2", "key": "sk-2" }))];
        s.rows_replace_with_kv("api_keys", &rows, "probe_key", Some("v1")).unwrap();
        let all = s.rows_all("api_keys").unwrap();
        assert_eq!(all.len(), 1, "整表替换生效");
        assert_eq!(all[0].0, "k2");
        assert_eq!(s.kv_get_raw("probe_key").as_deref(), Some("v1"));

        // kv_content 为 None：仅整表替换，kv 不动
        s.rows_replace_with_kv("api_keys", &rows, "probe_key", None).unwrap();
        assert_eq!(s.kv_get_raw("probe_key").as_deref(), Some("v1"), "None 不写 kv");

        // 白名单守门与 rows_replace 同口径：非法表名直接拒绝
        assert!(s.rows_replace_with_kv("not_a_table", &rows, "probe_key", Some("v2")).is_err());
    }

    /// 审查修复（Critical）：codearts_usage_daily_upsert 的保留期裁剪必须在
    /// with_conn 闭包外执行——prune 内部再次 with_conn，Store::conn 是 std Mutex
    /// 不可重入，闭包内调用必自死锁且永不释放连接锁（修复前本测试将挂起而非报错）。
    /// 顺带验证 365 天保留期裁剪随落库附带生效。
    #[test]
    fn codearts_usage_daily_upsert_prunes_outside_conn_lock() {
        let (_dir, s) = tmp_store("causage");
        let today = chrono::Local::now().date_naive().format("%Y-%m-%d").to_string();
        let stale = (chrono::Local::now().date_naive() - chrono::Duration::days(400))
            .format("%Y-%m-%d")
            .to_string();
        let row = |pk: &str, dt: &str| {
            json!({
                "pk_id": pk, "dt": dt, "user_id": "u1", "user_name": "用户",
                "model_id": "m1", "model_name": "模型", "service_function": "svc",
                "input_token_cnt": 10, "output_token_cnt": 20, "total_token_cnt": 30,
                "total_credit_cnt": 1.5, "agent_duration": 60,
            })
        };
        let n = codearts_usage_daily_upsert(&s, &[row("p-old", &stale), row("p-new", &today)]).unwrap();
        assert_eq!(n, 2, "两行均落库");
        let rows = codearts_usage_daily_query(&s, &stale, &today, Some("u1"), None).unwrap();
        assert_eq!(rows.len(), 1, "400 天前旧行已随落库附带裁剪，仅剩当日行");
        assert_eq!(rows[0]["pk_id"], "p-new");
    }

    /// qoder_sessions_compact 全链路（会话聚合修复后口径）：按 (date, uid, preview)
    /// 归并（随机 session_id 旧行同轮归并）、跨账号不串组、近期窗不动、
    /// 幂等（再跑 0 变更）、迟到行并入已合并组不双计、agg 前缀防御。
    #[test]
    fn qoder_sessions_compact_merges_idempotent_and_self_heals() {
        let (dir, s) = tmp_store("qcompact");
        let old = (chrono::Local::now().date_naive() - chrono::Duration::days(5))
            .format("%Y-%m-%d")
            .to_string();
        let recent = (chrono::Local::now().date_naive() - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let ins = |s: &Store, rid: &str, sid: &str, uid: &str, date: &str, ts: i64,
                   model: &str, credits: f64, pt: i64, ct: i64, preview: &str| {
            // 测试辅助：插入失败应让测试立刻失败，而非静默（unused Result 警告修复）
            qoder_session_insert(s, rid, sid, uid, date, ts, model, credits, pt, ct, 10, true, true, preview, "rec-1")
                .unwrap();
        };
        // 修复前旧行：同轮同 preview、随机 sid 各异（u1@旧日，3 行）
        ins(&s, "r1", "aaaa", "u1", &old, 1000, "gpt", 1.0, 100, 10, "审查代码");
        ins(&s, "r2", "bbbb", "u1", &old, 2000, "gpt", 2.0, 200, 20, "审查代码");
        ins(&s, "r3", "cccc", "u1", &old, 3000, "pro", 3.0, 300, 30, "审查代码");
        // 跨账号同 preview：必须独立成组不串账
        ins(&s, "r4", "dddd", "u2", &old, 4000, "gpt", 4.0, 400, 40, "审查代码");
        // 同会话不同轮（preview 不同）：独立组
        ins(&s, "r5", "sess-1", "u1", &old, 5000, "gpt", 5.0, 500, 50, "第二轮");
        // 空 preview（失败早退行）：独立组
        ins(&s, "r6", "", "u1", &old, 6000, "gpt", 0.0, 0, 0, "");
        // 近期窗内（date >= cutoff）：不合并
        ins(&s, "r7", "sess-1", "u1", &recent, 7000, "gpt", 7.0, 700, 70, "今日轮");

        let (merged, deleted) = qoder_sessions_compact(&s, 3).unwrap();
        assert_eq!(merged, 4, "4 组：(u1,审查代码)/(u2,审查代码)/(u1,第二轮)/(u1,空)");
        assert_eq!(deleted, 6, "删 6 条原始请求行");

        let count = |s: &Store| -> i64 {
            s.with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM qoder_sessions", [], |r| r.get(0))
            })
            .unwrap()
        };
        assert_eq!(count(&s), 5, "4 聚合行 + 近期窗 1 行");

        let agg1: (f64, i64, i64, i64, String, String, String) = s
            .with_conn(|c| {
                c.query_row(
                    "SELECT credits, pt, ct, ts, model, session_id, preview FROM qoder_sessions WHERE request_id = ?1",
                    [format!("agg:{old}:u1:{}", hex_str("审查代码")).as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                )
            })
            .unwrap();
        assert_eq!(
            agg1,
            (6.0, 600, 60, 3000, "pro".into(), "cccc".into(), "审查代码".into()),
            "SUM 与最新请求取值（sid/model 随最新行）"
        );

        // 幂等：已合并组（仅含 agg 行）再跑零变更
        let again = qoder_sessions_compact(&s, 3).unwrap();
        assert_eq!(again, (0, 0), "幂等：无新行不重写");
        assert_eq!(count(&s), 5);

        // 迟到行并入已合并组：下次运行 OR REPLACE 覆盖，合计 = 原聚合 + 迟到值
        ins(&s, "r8", "zzzz", "u1", &old, 3500, "gpt", 10.0, 1000, 100, "审查代码");
        let healed = qoder_sessions_compact(&s, 3).unwrap();
        assert_eq!(healed, (1, 1), "迟到行所在组重合并");
        let agg2: f64 = s
            .with_conn(|c| {
                c.query_row(
                    "SELECT credits FROM qoder_sessions WHERE request_id = ?1",
                    [format!("agg:{old}:u1:{}", hex_str("审查代码")).as_str()],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(agg2, 16.0, "迟到行并入不双计");

        // 防御（审查修复）：上游伪造 "agg:" 前缀 request_id 不得顶撞聚合行主键
        ins(&s, "agg:2020-01-01:u1:x", "S1", "u1", &old, 9000, "x", 99.0, 0, 0, "审查代码");
        let agg3: f64 = s
            .with_conn(|c| {
                c.query_row(
                    "SELECT credits FROM qoder_sessions WHERE request_id = ?1",
                    [format!("agg:{old}:u1:{}", hex_str("审查代码")).as_str()],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(agg3, 16.0, "伪造前缀 id 被换 uuid，聚合行未被覆盖");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 与 SQL hex(CAST(preview AS BLOB)) 对齐的测试辅助（UTF-8 字节 hex）
    fn hex_str(s: &str) -> String {
        s.bytes().map(|b| format!("{b:02X}")).collect()
    }

    #[test]
    fn accounts_roundtrip_preserves_order_and_optional_uid() {
        let (dir, s) = tmp_store("acc");
        let f = AccountsFile {
            accounts: vec![
                crate::models::RawAccount {
                    name: "a1".into(),
                    user_id: Some("u1".into()),
                    jwt: "j1".into(),
                    ..Default::default()
                },
                crate::models::RawAccount { name: "a2".into(), ..Default::default() },
                crate::models::RawAccount {
                    name: "a3".into(),
                    user_id: Some("u3".into()),
                    jwt: "j3".into(),
                    ..Default::default()
                },
            ],
        };
        accounts_save(&s, &f).unwrap();
        let got = accounts_load(&s);
        assert_eq!(got.accounts.len(), 3);
        assert_eq!(got.accounts[0].name, "a1");
        assert_eq!(got.accounts[1].user_id, None); // 占位账号（无 uid）可空
        assert_eq!(got.accounts[2].jwt, "j3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P7 验收：UNIQUE 防线——保存侧传入重复 user_id 时保序取首条（事务不失败），
    /// 占位账号（无 uid）不受影响可并存。
    #[test]
    fn accounts_save_dedups_duplicate_uids() {
        let (dir, s) = tmp_store("acc_dup");
        let f = AccountsFile {
            accounts: vec![
                crate::models::RawAccount { name: "a1".into(), user_id: Some("u1".into()), jwt: "j1".into(), ..Default::default() },
                crate::models::RawAccount { name: "a2".into(), user_id: Some("u1".into()), jwt: "j2".into(), ..Default::default() },
                crate::models::RawAccount { name: "p1".into(), ..Default::default() },
                crate::models::RawAccount { name: "p2".into(), ..Default::default() },
            ],
        };
        accounts_save(&s, &f).unwrap();
        let got = accounts_load(&s);
        assert_eq!(got.accounts.len(), 3, "重复 u1 去重，两个占位账号保留");
        assert_eq!(got.accounts[0].jwt, "j1");
        assert_eq!(got.accounts[1].name, "p1");
        assert_eq!(got.accounts[2].name, "p2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remaining_credits_parallel_maps_roundtrip() {
        let (dir, s) = tmp_store("rc");
        let mut f = RemainingCreditsFile::default();
        f.credits.insert("u1".into(), 123.45);
        f.expire_times.insert("u1".into(), 1790000000);
        f.general_expire_times.insert("u1".into(), 1791000000);
        f.general_expire_times.insert("u2".into(), 1792000000);
        f.work.insert("u1".into(), 50.0);
        f.total_limit.insert("u2".into(), 2000.0);
        // 包明细（到期日历包级口径）：含长期有效哨兵；u2 空数组（刷新成功但无可用包）
        f.packs.insert(
            "u1".into(),
            vec![crate::models::CreditPackDetail {
                kind: "通用".into(),
                source: "每日签到".into(),
                remaining: 88.5,
                total: 100.0,
                expire_time: 4102444800,
            }],
        );
        f.packs.insert("u2".into(), vec![]);
        f.updated_at = Some("2026-09-15T10:00:00".into());
        remaining_credits_save(&s, &f).unwrap();
        let got = remaining_credits_load(&s);
        assert_eq!(got.credits.get("u1"), Some(&123.45));
        assert_eq!(got.expire_times.get("u1"), Some(&1790000000));
        // 调度口径通用到期（issue #75）：混合口径与调度口径分离持久化
        assert_eq!(got.general_expire_times.get("u1"), Some(&1791000000));
        // u2 仅靠 general_expire_time 入并集，行不丢
        assert_eq!(got.general_expire_times.get("u2"), Some(&1792000000));
        // 缺键账号不误报（None 语义 = 无到期约束）
        assert!(got.general_expire_times.get("u3").is_none());
        assert_eq!(got.work.get("u1"), Some(&50.0));
        assert_eq!(got.total_limit.get("u2"), Some(&2000.0));
        assert!(got.general.is_empty());
        let packs = got.packs.get("u1").expect("u1 packs 应有值");
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].kind, "通用");
        assert_eq!(packs[0].source, "每日签到");
        assert_eq!(packs[0].remaining, 88.5);
        assert_eq!(packs[0].total, 100.0);
        assert_eq!(packs[0].expire_time, 4102444800);
        // 空数组也是有效状态（区分「无包」与「未刷新」）
        assert!(got.packs.get("u2").map_or(false, |v| v.is_empty()));
        assert!(got.packs.get("u3").is_none());
        assert_eq!(got.updated_at.as_deref(), Some("2026-09-15T10:00:00"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 严格版读取（审查 M3 回归）：三态——正常行解析成功、损坏行（非对象/packs
    /// 明细损坏）显式上抛、updated_at 缺失容忍。写基线 fail-closed 依赖本语义
    #[test]
    fn remaining_credits_load_checked_tri_state() {
        use serde_json::json;
        let (dir, s) = tmp_store("rc_checked");

        // ① 正常行 + 字段级缺键宽容：解析成功，缺键字段为空
        s.rows_replace("remaining_credits", &[("u1".into(), json!({"credits": 50.0, "general": 30.0}))])
            .unwrap();
        // ② 非对象行（数组）→ Err 上抛：注入合法 JSON 但非对象的 data
        s.rows_replace(
            "remaining_credits",
            &[("u2".into(), json!([1, 2, 3]))],
        )
        .unwrap();
        let err = match remaining_credits_load_checked(&s) {
            Err(e) => e,
            Ok(_) => panic!("非对象行必须显式上抛，不得折默认"),
        };
        assert!(err.contains("u2"), "损坏行必须带 uid 定位: {err}");
        assert!(err.contains("非对象行"), "非对象行归因: {err}");
        // ③ packs 明细损坏 → Err 上抛（不得静默落残缺包清单）：data 本身是合法
        // JSON 对象但 packs 内元素缺必填字段（CreditPackDetail kind/source/…）
        s.rows_replace(
            "remaining_credits",
            &[("u3".into(), json!({"packs": [{"remaining": 1.0}]}))],
        )
        .unwrap();
        let err = match remaining_credits_load_checked(&s) {
            Err(e) => e,
            Ok(_) => panic!("packs 明细损坏必须显式上抛，不得落残缺包清单"),
        };
        assert!(err.contains("u3") && err.contains("packs"), "packs 损坏归因: {err}");

        // ④ 干净状态全量回读（重建 store，①③ 的注入行不复用）：字段与 updated_at
        // 元数据（缺键容忍 None）
        let (dir2, s2) = tmp_store("rc_checked_ok");
        s2.rows_replace("remaining_credits", &[("u1".into(), json!({"credits": 50.0, "general": 30.0}))])
            .unwrap();
        let f = remaining_credits_load_checked(&s2).unwrap();
        assert_eq!(f.credits.get("u1"), Some(&50.0));
        assert_eq!(f.general.get("u1"), Some(&30.0));
        assert!(f.packs.get("u1").is_none(), "缺 packs 键 = 未刷新，非错误");
        assert!(f.updated_at.is_none(), "updated_at 缺键容忍（纯展示面）");
        let _ = std::fs::remove_dir_all(&dir2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_usage_buckets_roundtrip() {
        use crate::api_server::usage::{DayStats, UsageBucket, UsageFile};
        let (dir, s) = tmp_store("usage");
        let mut f = UsageFile::default();
        let mut d1 = DayStats::default();
        d1.prompt_tokens = 11;
        d1.models.insert("m1".into(), Default::default());
        f.days.insert("2026-09-15".into(), d1);
        f.wb_days.insert("2026-09-15".into(), DayStats::default());
        api_usage_save(&s, &f).unwrap();
        let got = api_usage_load(&s);
        assert_eq!(got.days.len(), 1);
        assert_eq!(got.days["2026-09-15"].prompt_tokens, 11);
        assert_eq!(got.wb_days.len(), 1);
        assert!(got.custom_days.is_empty());
        let _ = bucket_name(UsageBucket::Custom); // 静默引用（load/save 均已覆盖）
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wb_token_store_upsert_and_version() {
        use serde_json::json;
        let (dir, s) = tmp_store("tokens");
        wb_token_store_upsert(&s, "a1", &json!({"access_token": "t1"})).unwrap();
        s.kv_set_raw("wb_tokens_meta", "1").unwrap();
        let store = wb_token_store_load(&s);
        assert_eq!(store["version"], 1);
        assert_eq!(store["tokens"]["a1"]["access_token"], "t1");
        // upsert 覆盖
        wb_token_store_upsert(&s, "a1", &json!({"access_token": "t2"})).unwrap();
        assert_eq!(wb_token_store_load(&s)["tokens"]["a1"]["access_token"], "t2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p6_flow_tables_roundtrip() {
        use serde_json::json;
        let (dir, s) = tmp_store("p6");
        // WB 每日积分快照：upsert 同日覆盖 + prune
        wb_credits_history_upsert(&s, &json!({"date":"2026-09-14","ts":1,"total_balance":10.0,"accounts":[{"user_id":"u","balance":10.0}]})).unwrap();
        wb_credits_history_upsert(&s, &json!({"date":"2026-09-15","ts":2,"total_balance":8.5,"accounts":[]})).unwrap();
        wb_credits_history_upsert(&s, &json!({"date":"2026-09-15","ts":3,"total_balance":8.0,"accounts":[]})).unwrap();
        let hist = wb_credits_history_load(&s);
        let snaps = hist["snapshots"].as_array().unwrap();
        assert_eq!(snaps.len(), 2, "同日覆盖");
        assert_eq!(snaps[1]["total_balance"], 8.0);
        wb_credits_history_prune(&s).unwrap();

        // usage_history：save/load 回环（含 365 天裁剪语义由 save 内执行）
        // sessions 回环（issue #82）：会话行必须与 daily 同事务落库、同读回——
        // 回归锚点：v3.7.7 曾只序列化 metas+day_rows 丢弃 sessions，重启后会话明细恒空
        let root = json!({
            "fetched_at": 12345,
            "accounts": {"u1": {"name": "甲", "last_fetch_end_ts": 999,
                                "daily": {"2026-09-15": {"date": "2026-09-15", "credits": 1.5, "sessions": 2}},
                                "sessions": {"2026-09-15": [
                                    {"session_id": "s1", "ts": 10, "model": "glm", "mode": "agent",
                                     "credits": 1.0, "cost_money": 0.0, "input_tokens": 5,
                                     "output_tokens": 6, "cache_read_tokens": 0, "cache_write_tokens": 0,
                                     "preview": "你好"},
                                    {"session_id": "s2", "ts": 20, "model": "kimi", "mode": "chat",
                                     "credits": 0.5, "cost_money": 0.0, "input_tokens": 1,
                                     "output_tokens": 2, "cache_read_tokens": 0, "cache_write_tokens": 0,
                                     "preview": "第二会话"}
                                ]}}}
        });
        usage_history_save(&s, &root).unwrap();
        let got = usage_history_load(&s);
        assert_eq!(got["fetched_at"], 12345);
        assert_eq!(got["accounts"]["u1"]["name"], "甲");
        assert_eq!(got["accounts"]["u1"]["daily"]["2026-09-15"]["credits"], 1.5);
        let sess = got["accounts"]["u1"]["sessions"]["2026-09-15"].as_array().unwrap();
        assert_eq!(sess.len(), 2, "会话行必须随 save 落库并随 load 回读");
        assert_eq!(sess[0]["session_id"], "s1");
        assert_eq!(sess[1]["model"], "kimi");
        // 同日重拉（增量替换语义在调用方）：save 覆盖后不叠加
        usage_history_save(&s, &root).unwrap();
        let got2 = usage_history_load(&s);
        assert_eq!(
            got2["accounts"]["u1"]["sessions"]["2026-09-15"].as_array().unwrap().len(),
            2,
            "同日重存整行替换，不得叠加"
        );
        // typed 回环：load 输出必须能反序列化回 CacheFile（usage_history.rs 消费形态）
        let cache: serde_json::Value = got;
        assert!(cache["accounts"]["u1"]["sessions"].is_object());

        // 幽灵行清理（增量 UPSERT 的等价语义）：快照只含 u2 时，u1 的账号行与
        // 日/会话行必须被删除——否则被删/改名账号的旧 uid 行会永久残留并被
        // 查询层聚合进看板（原整表 DELETE 语义）
        let only_u2 = json!({
            "fetched_at": 99999,
            "accounts": {"u2": {"name": "乙", "last_fetch_end_ts": 1000,
                                "daily": {"2026-09-16": {"date": "2026-09-16", "credits": 2.0}},
                                "sessions": {"2026-09-16": []}}}
        });
        usage_history_save(&s, &only_u2).unwrap();
        let got3 = usage_history_load(&s);
        assert!(
            got3["accounts"].get("u1").is_none(),
            "不在快照内的 uid 行应被清理（幽灵行）: {}",
            got3["accounts"]
        );
        assert_eq!(got3["accounts"]["u2"]["name"], "乙");
        assert_eq!(got3["fetched_at"], 99999);

        // sticky bindings：save/load 回环
        sticky_bindings_save(&s, &json!({"bindings": [
            {"key": "cid:a", "uid": "u1", "conv_id": "c1", "last_seen": 10, "explicit": true}
        ]})).unwrap();
        let b = sticky_bindings_load(&s);
        assert_eq!(b["bindings"][0]["uid"], "u1");
        assert_eq!(b["bindings"][0]["explicit"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sticky_bindings_save_ns_no_prefix_scope_replaces_only_unowned_rows() {
        use serde_json::json;
        let (dir, s) = tmp_store("sticky_ns");
        // 三池共存：q:/t: 命名空间行 + WB 无前缀行（一条存活、一条待清理）
        let seed = json!({"bindings": [
            {"key": "q:a", "uid": "q1", "conv_id": "", "last_seen": 1, "explicit": false},
            {"key": "t:b", "uid": "t1", "conv_id": "", "last_seen": 1, "explicit": false},
            {"key": "cid:keep", "uid": "w1", "conv_id": "", "last_seen": 1, "explicit": false},
            {"key": "cid:stale", "uid": "w0", "conv_id": "", "last_seen": 1, "explicit": false}
        ]});
        sticky_bindings_save_ns(&s, &seed, "q:", &["t:", ""]).unwrap();
        // WB 池范围替换（ns=""，other_ns=q:/t:）：只允许动无前缀行——
        // 回归锚点：曾误写 LIKE+AND 恒假条件，DELETE 恒 0 行后 cid:stale
        // 残留占主键，本次 INSERT 整事务回滚（落库永久失效）
        let wb = json!({"bindings": [
            {"key": "cid:fresh", "uid": "w2", "conv_id": "", "last_seen": 2, "explicit": false}
        ]});
        sticky_bindings_save_ns(&s, &wb, "", &["q:", "t:"]).unwrap();
        let root = sticky_bindings_load(&s);
        let keys: Vec<&str> = root["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["key"].as_str())
            .collect();
        assert!(keys.contains(&"q:a"), "q: 命名空间行必须原样保留");
        assert!(keys.contains(&"t:b"), "t: 命名空间行必须原样保留");
        assert!(keys.contains(&"cid:fresh"), "WB 新绑定必须写入");
        assert!(!keys.contains(&"cid:stale"), "无前缀旧行必须被范围替换删除");
        assert!(!keys.contains(&"cid:keep"), "ns=\"\" 为整命名空间替换，旧无前缀行不保留");
        // 二次保存仍成功（旧 bug 下主键冲突会回滚）
        sticky_bindings_save_ns(&s, &wb, "", &["q:", "t:"]).unwrap();
        assert_eq!(sticky_bindings_load(&s)["bindings"].as_array().unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn groups_and_cooldowns_roundtrip() {
        let (dir, s) = tmp_store("groups");
        let f = crate::models::GroupsFile {
            groups: vec![crate::models::Group {
                id: "g1".into(),
                name: "主号".into(),
                color: "#f00".into(),
                order: 1,
            }],
            membership: [("u1".to_string(), "g1".to_string())].into_iter().collect(),
        };
        groups_save(&s, &f).unwrap();
        let got = groups_load(&s);
        assert_eq!(got.groups.len(), 1);
        assert_eq!(got.groups[0].name, "主号");
        assert_eq!(got.membership.get("u1").map(String::as_str), Some("g1"));

        let mut cd = crate::models::AccountCooldownsFile::default();
        cd.cooldowns.insert(
            "u1".into(),
            crate::models::CooldownEntry {
                error_type: "SessionDead".into(),
                until: 999,
                reason: "x".into(),
                error_count: 2,
            },
        );
        account_cooldowns_save(&s, &cd).unwrap();
        let got = account_cooldowns_load(&s);
        assert_eq!(got.cooldowns["u1"].error_type, "SessionDead");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

use serde_json::{json, Value};

use super::Store;
use crate::models::{
    AccountCooldownsFile, AccountsFile, CooldownEntry, CreditRecord, CreditsDailyFile,
    CreditsFile, DeviceEntry, DeviceMap, GroupsFile, RemainingCreditsFile, RawAccount,
};
use crate::api_server::api_keys::ApiKeysFile;
use crate::api_server::custom_models::CustomModelsFile;
use crate::api_server::usage::{DayStats, UsageBucket, UsageFile};
use crate::fs_utils::now_iso;

// ── Trae 账号（checkin_accounts.json → accounts 表，seq 保序）────────────────

/// accounts 表 `user_id UNIQUE` 防线：非空 uid 重复时保序取首条（SQLite UNIQUE
/// 允许多个 NULL/空 uid 占位账号并存）。迁移导入与运行期保存共用——否则历史
/// JSON 中遗留的重复 uid 会让整个保存事务失败、启动迁移永久卡住（账号「消失」）。
/// 返回 (去重后行, 丢弃数)；丢弃数供调用方写日志（静默丢账号不可观测）。
fn dedup_account_rows(rows: Vec<(Option<String>, String)>) -> (Vec<(Option<String>, String)>, usize) {
    let mut seen: std::collections::HashSet<String> = Default::default();
    let mut dropped = 0usize;
    let out = rows
        .into_iter()
        .filter(|(uid, _)| match uid {
            Some(u) if !u.is_empty() => {
                if seen.insert(u.clone()) {
                    true
                } else {
                    dropped += 1;
                    false
                }
            }
            _ => true,
        })
        .collect();
    (out, dropped)
}

/// dedup 丢弃账号的可观测性：触发即写 app_log（账号属核心数据，静默丢弃须留痕）
fn log_dedup_dropped(s: &Store, dropped: usize, scope: &str) {
    if dropped > 0 {
        crate::fs_utils::app_log(
            &s.data_dir,
            &format!("accounts 保存去重（{scope}）：丢弃 {dropped} 条重复 user_id 账号（保序取首条）"),
        );
    }
}

pub fn accounts_load(s: &Store) -> AccountsFile {
    let rows: Vec<(Option<String>, String)> = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT user_id, data FROM accounts ORDER BY seq")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    let mut damaged = 0usize;
    let accounts = rows
        .into_iter()
        .filter_map(|(_, data)| match serde_json::from_str::<RawAccount>(&data) {
            Ok(a) => Some(a),
            Err(_) => {
                damaged += 1;
                None
            }
        })
        .collect();
    // 损坏行留痕（审查修复）：本函数为全库唯一账号读取通道且保持宽松（严格版会让
    // 单行损坏击穿全部账号功能），但 accounts_save 为整删全写——损坏行会随下一次
    // 凭据写回静默丢失，无留痕则无从发现，请人工修复对应行
    if damaged > 0 {
        // once 去重（第六轮审查）：全库最热读取通道，行存续期间每次调用都会触发
        crate::fs_utils::app_log_once(
            &s.data_dir,
            "store:accounts:damaged",
            &format!("[store] accounts 表存在 {damaged} 条损坏行（反序列化失败），宽松读取剔除留痕——任一凭据写回（整删全写）会丢失该行，请人工修复"),
        );
    }
    AccountsFile { accounts }
}

pub fn accounts_save(s: &Store, f: &AccountsFile) -> Result<(), String> {
    // 序列化在事务外完成；UNIQUE 防线去重（保序取首条）
    let mut rows: Vec<(Option<String>, String)> = Vec::with_capacity(f.accounts.len());
    for a in &f.accounts {
        rows.push((
            a.user_id.clone(),
            serde_json::to_string(a).map_err(|e| format!("序列化失败: {e}"))?,
        ));
    }
    let rows = dedup_account_rows(rows);
    log_dedup_dropped(s, rows.1, "accounts_save");
    let rows = rows.0;
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM accounts;")?;
        {
            let mut stmt = c.prepare("INSERT INTO accounts(user_id, data) VALUES(?1, ?2)")?;
            for (uid, data) in &rows {
                stmt.execute(rusqlite::params![uid, data])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

/// 以 Value 形态读 accounts 表（`{"accounts":[...]}`；保留 struct 外字段——
/// device_proxy 捕获路径会写入 refresh_token_updated_at 等扩展字段，typed roundtrip 会丢）
pub fn accounts_load_raw(s: &Store) -> Value {
    let arr: Vec<Value> = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT data FROM accounts ORDER BY seq")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows
                .into_iter()
                .filter_map(|d| serde_json::from_str(&d).ok())
                .collect())
        })
        .unwrap_or_default();
    serde_json::json!({ "accounts": arr })
}

/// 以 Value 形态整表写 accounts（pk = user_id/UserID，数字 uid 折算字符串；
/// 与 device_proxy 原始 JSON 处理语义对齐）
pub fn accounts_save_raw(s: &Store, root: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = root.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
    let mut rows: Vec<(Option<String>, String)> = Vec::with_capacity(arr.len());
    for a in arr {
        let uid = a
            .get("user_id")
            .or_else(|| a.get("UserID"))
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string())
            })
            .filter(|s| !s.is_empty());
        rows.push((
            uid,
            serde_json::to_string(a).map_err(|e| format!("序列化失败: {e}"))?,
        ));
    }
    let rows = dedup_account_rows(rows);
    log_dedup_dropped(s, rows.1, "accounts_save_raw");
    let rows = rows.0;
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM accounts;")?;
        {
            let mut stmt = c.prepare("INSERT INTO accounts(user_id, data) VALUES(?1, ?2)")?;
            for (uid, data) in &rows {
                stmt.execute(rusqlite::params![uid, data])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── 设备映射（device_map.json → device_map 表）───────────────────────────────

/// device_map 表级读改写互斥（审查 C3）：签到 get_device_for 写回分支与 OAuth
/// 登录回写 writeback_oauth_device 并发时，整表 load→save 互相覆盖丢条目
///（指纹漂移）。两个运行期写点持锁覆盖 load→save 全程；只读点不持锁。
/// 叶子锁：持锁期间不得再获取其他锁。
pub static DEVICE_MAP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn device_map_load(s: &Store) -> DeviceMap {
    s.rows_all("device_map")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(uid, data)| serde_json::from_value::<DeviceEntry>(data).ok().map(|e| (uid, e)))
        .collect()
}

pub fn device_map_save(s: &Store, map: &DeviceMap) -> Result<(), String> {
    let rows: Vec<(String, Value)> = map
        .iter()
        .map(|(uid, e)| serde_json::to_value(e).map(|v| (uid.clone(), v)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    s.rows_replace("device_map", &rows)
}

/// 严格版设备映射读取（审查修复，对齐 qoder 池 checked 范式）：读库失败或存在
/// 损坏行（解析失败/Null）一律显式上抛。凡「读基线参与整表覆写」的写点必须用
/// 本版本——宽松版折空表会让空基线覆盖整表（设备映射整表丢失 → 指纹漂移）；
/// 纯展示/只读点用宽松版 `device_map_load` 即可。
pub fn device_map_load_checked(s: &Store) -> Result<DeviceMap, String> {
    s.rows_all("device_map")?
        .into_iter()
        .map(|(uid, data)| {
            serde_json::from_value::<DeviceEntry>(data)
                .map(|e| (uid.clone(), e))
                .map_err(|e| format!("device_map 损坏行 uid={uid}: {e}"))
        })
        .collect()
}

// ── 分组（groups.json → groups + group_members 表）───────────────────────────

pub fn groups_load(s: &Store) -> GroupsFile {
    let groups = s
        .rows_all("groups")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_value(data).ok())
        .collect();
    let membership = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT uid, group_id FROM group_members")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default()
        .into_iter()
        .collect();
    GroupsFile { groups, membership }
}

/// 严格版分组读取（审查修复，对齐 device_map_load_checked 范式）：读库失败或存在
/// 损坏分组定义行一律显式上抛。凡「读基线参与整删全写」的写点
/// （account_add_manual / account_delete / group_move / accounts_import /
/// oauth_login 的 membership RMW）必须用本版本——groups_save 为 groups+
/// group_members 两表整删全写，宽松版读失败折空 Default 或损坏行静默丢弃后，
/// 写回会把分组定义与成员关系整体清空。纯展示/只读点（groups_list /
/// build_account_views / accounts_import_preview）用宽松版 groups_load 即可。
pub fn groups_load_checked(s: &Store) -> Result<GroupsFile, String> {
    let rows = s.rows_all("groups")?;
    let mut damaged = 0usize;
    let groups: Vec<crate::models::Group> = rows
        .into_iter()
        .filter_map(|(_, data)| match serde_json::from_value(data) {
            Ok(g) => Some(g),
            Err(e) => {
                damaged += 1;
                crate::fs_utils::app_log(
                    &s.data_dir,
                    &format!("[store] groups 损坏行（解析失败: {e}），checked 读取留痕"),
                );
                None
            }
        })
        .collect();
    let membership = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT uid, group_id FROM group_members")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?
        .into_iter()
        .collect();
    if damaged > 0 {
        return Err(format!("groups 存在 {damaged} 条损坏行（解析失败，已留痕），拒绝以部分基线参与整删全写"));
    }
    Ok(GroupsFile { groups, membership })
}

/// 组织定义类行文档表（groups / group_members / tags / account_tags）统一写互斥
/// （2026-10-12 审查 P4，最高优先级）：上述表均为「整删全写 / 读-改-写」模型，
/// 多处入口并发 RMW 互相覆盖会丢更新（丢新分组 / 复活已删分组 / 丢标签绑定）。
/// store 层无 AppState 可挂，用进程级全局锁；全部写入口在本层持锁（ choke point
/// 覆盖既有与未来全部调用方，调用处无需各自加锁）。
/// 锁序强制单向嵌套「池锁 → group_defs_lock → 本锁」：本层不感知上层锁、
/// 持本锁期间绝不回调上层，故不可能出现反向嵌套死锁。
pub(crate) fn org_defs_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn groups_save(s: &Store, f: &GroupsFile) -> Result<(), String> {
    let _org_guard = org_defs_lock();
    // 序列化在事务外完成
    let mut group_rows: Vec<(String, String)> = Vec::with_capacity(f.groups.len());
    for g in &f.groups {
        group_rows.push((g.id.clone(), serde_json::to_string(g).map_err(|e| format!("序列化失败: {e}"))?));
    }
    let member_rows: Vec<(String, String)> =
        f.membership.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM groups; DELETE FROM group_members;")?;
        {
            let mut g = c.prepare("INSERT INTO groups(pk, data, updated_at) VALUES(?1, ?2, datetime('now','localtime'))")?;
            for (pk, data) in &group_rows {
                g.execute(rusqlite::params![pk, data])?;
            }
            let mut m = c.prepare("INSERT INTO group_members(uid, group_id, updated_at) VALUES(?1, ?2, datetime('now','localtime'))")?;
            for (uid, gid) in &member_rows {
                m.execute(rusqlite::params![uid, gid])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── 共享分组定义（groups 表仅定义行；跨应用统一存储出口）──────────────────────

/// 读统一分组定义（仅 groups 表定义行，不附带 membership）。
/// 迁移器、三池 list 命令与共享分组命令共用。
pub fn group_defs_load(s: &Store) -> Vec<crate::models::Group> {
    s.rows_all("groups")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_value(data).ok())
        .collect()
}

/// 全删全写定义行（不触碰 group_members 表——成员关系属各池机制，D1）。
/// 持 org_defs_lock：与并发 groups_save/tags_save/account_tags_* 写入口互斥
pub fn group_defs_save(s: &Store, defs: &[crate::models::Group]) -> Result<(), String> {
    let _org_guard = org_defs_lock();
    group_defs_save_unlocked(s, defs)
}

/// 不加锁版本：仅供整段已持 org_defs_lock 的调用方（启动迁移 migrate_unified_groups
/// 全程持锁）使用，防同线程重入 `Mutex` 死锁
pub(crate) fn group_defs_save_unlocked(s: &Store, defs: &[crate::models::Group]) -> Result<(), String> {
    let rows: Vec<(String, String)> = defs
        .iter()
        .map(|g| serde_json::to_string(g).map(|text| (g.id.clone(), text)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM groups;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO groups(pk, data, updated_at) VALUES(?1, ?2, datetime('now','localtime'))",
            )?;
            for (pk, data) in &rows {
                stmt.execute(rusqlite::params![pk, data])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── 共享标签（tags 定义行 + account_tags 绑定行，跨池一张表）─────────────────

pub fn tags_load(s: &Store) -> Vec<crate::models::Tag> {
    s.rows_all("tags")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_value(data).ok())
        .collect()
}

/// 持 org_defs_lock：tags 全删全写与并发绑定写入口互斥
pub fn tags_save(s: &Store, defs: &[crate::models::Tag]) -> Result<(), String> {
    let _org_guard = org_defs_lock();
    let rows: Vec<(String, String)> = defs
        .iter()
        .map(|t| serde_json::to_string(t).map(|text| (t.id.clone(), text)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM tags;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO tags(pk, data, updated_at) VALUES(?1, ?2, datetime('now','localtime'))",
            )?;
            for (pk, data) in &rows {
                stmt.execute(rusqlite::params![pk, data])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

/// 一次拉全量 uid → tag_ids 映射（各池账号列表组装联表用，避免 N+1）
pub fn account_tags_map(s: &Store) -> std::collections::HashMap<String, Vec<String>> {
    s.rows_all("account_tags")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(uid, data)| {
            let ids: Vec<String> = serde_json::from_value(data).ok()?;
            Some((uid, ids))
        })
        .collect()
}

/// 全量覆盖式设置某账号的标签绑定（校验 tag_id 存在由命令层负责）。持 org_defs_lock
pub fn account_tags_set(s: &Store, uid: &str, tag_ids: &[String]) -> Result<(), String> {
    let _org_guard = org_defs_lock();
    let data = serde_json::to_string(&tag_ids).map_err(|e| format!("序列化失败: {e}"))?;
    s.with_conn(move |c| {
        c.execute(
            "INSERT INTO account_tags(pk, data, updated_at) VALUES(?1, ?2, datetime('now','localtime'))
             ON CONFLICT(pk) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
            rusqlite::params![uid, data],
        )?;
        Ok(())
    })
}

/// 删除某账号的全部标签绑定（账号删除路径调用，防幽灵绑定污染
/// 标签计数 / 组标签展开 / Key 覆盖预览）。持 org_defs_lock
pub fn account_tags_remove_account(s: &Store, uid: &str) -> Result<(), String> {
    let _org_guard = org_defs_lock();
    s.with_conn(|c| {
        c.execute("DELETE FROM account_tags WHERE pk = ?1", [uid])?;
        Ok(())
    })
}

/// OAuth UID 融合原位改名时同步迁移按 uid 键的关联行（account_tags 标签绑定 +
/// Trae group_members 分组成员）。审查修复 2026-12-01（M-1，对齐上游 98d6c44f
/// M7/M3 加固）：改名后旧 uid 键成孤儿，会被 tags_list 的孤儿自愈当真孤儿清理
/// 删除——迁移账号的标签/分组关联无声丢失。幂等：无旧行时零改动。
/// - 标签并集去重：new_uid 已有绑定时不丢任一侧（简单 UPDATE 会撞主键失败，
///   且「调用方保证 new_uid 无绑定」的假设在 OAuth 重登竞态下不成立）
/// - 分组：group_members 以 uid 为主键（单账号至多一行），新 uid 已有任何分组
///   归属时保留新绑定删旧行（新登录态优先）；否则 UPDATE 迁移。仅查同组冲突
///   不够——新 uid 在别的分组时 UPDATE 违反主键使迁移失败
/// - 事务包裹：标签/分组两段迁移原子应用，避免部分提交
/// 失败时由调用方降级为日志不阻断登录（孤儿自愈兜底）。
/// 持 org_defs_lock：与并发 account_tags_set / 分组编辑互斥
pub fn rekey_uid_bindings(s: &Store, old_uid: &str, new_uid: &str) -> Result<(), String> {
    if old_uid == new_uid {
        return Ok(()); // 幂等守卫：相等时下方 DELETE/UPDATE 会把新键行一并清掉
    }
    let _org_guard = org_defs_lock();
    s.with_conn(move |c| {
        let tx = c.unchecked_transaction()?;
        // ── 标签绑定：account_tags 行文档表（pk=uid, data=tag_ids JSON 数组）──
        let old_tags: Option<String> = tx
            .query_row(
                "SELECT data FROM account_tags WHERE pk = ?1",
                [old_uid],
                |r| r.get(0),
            )
            .ok();
        if let Some(data) = old_tags {
            match serde_json::from_str::<Vec<String>>(&data) {
                Ok(ids) => {
                    if !ids.is_empty() {
                        let new_tags: Vec<String> = tx
                            .query_row(
                                "SELECT data FROM account_tags WHERE pk = ?1",
                                [new_uid],
                                |r| r.get::<_, String>(0),
                            )
                            .ok()
                            .and_then(|d| serde_json::from_str(&d).ok())
                            .unwrap_or_default();
                        let mut merged = new_tags;
                        for id in ids {
                            if !merged.contains(&id) {
                                merged.push(id);
                            }
                        }
                        let data2 = serde_json::to_string(&merged)
                            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
                        tx.execute(
                            "INSERT INTO account_tags(pk, data, updated_at) VALUES(?1, ?2, datetime('now','localtime'))
                             ON CONFLICT(pk) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
                            rusqlite::params![new_uid, data2],
                        )?;
                    }
                    tx.execute("DELETE FROM account_tags WHERE pk = ?1", [old_uid])?;
                }
                Err(e) => {
                    // 审查修复：损坏行保留现场不删除——原实现 unwrap_or_default 折空
                    // 数组后仍无条件 DELETE，旧 uid 标签绑定被静默清掉且无任何留痕
                    crate::fs_utils::app_log(
                        &s.data_dir,
                        &format!(
                            "[store] account_tags 旧键 {old_uid} 行损坏（{e}），保留现场跳过标签迁移"
                        ),
                    );
                }
            }
        }
        // ── 分组成员：group_members（uid 主键，单账号至多一行）。
        let groups: Vec<String> = {
            let mut stmt = tx.prepare("SELECT group_id FROM group_members WHERE uid = ?1")?;
            let rows = stmt.query_map([old_uid], |r| r.get::<_, String>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        if !groups.is_empty() {
            let new_bound: i64 = tx.query_row(
                "SELECT COUNT(*) FROM group_members WHERE uid = ?1",
                [new_uid],
                |r| r.get(0),
            )?;
            if new_bound > 0 {
                tx.execute("DELETE FROM group_members WHERE uid = ?1", [old_uid])?;
            } else {
                tx.execute(
                    "UPDATE group_members SET uid = ?1, updated_at = datetime('now','localtime') WHERE uid = ?2",
                    rusqlite::params![new_uid, old_uid],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    })
}

/// 删除某标签的全部绑定（标签定义删除时清理引用）。
/// 持 org_defs_lock：整表扫描读-改-写，与并发 account_tags_set 互斥防丢改
pub fn account_tags_remove_tag(s: &Store, tag_id: &str) -> Result<usize, String> {
    let _org_guard = org_defs_lock();
    let map = account_tags_map(s);
    let mut affected = 0usize;
    for (uid, ids) in map {
        if !ids.iter().any(|t| t == tag_id) {
            continue;
        }
        affected += 1;
        let remaining: Vec<&String> = ids.iter().filter(|t| t.as_str() != tag_id).collect();
        if remaining.is_empty() {
            s.with_conn(|c| c.execute("DELETE FROM account_tags WHERE pk = ?1", [&uid]))?;
        } else {
            let data = serde_json::to_string(&remaining).map_err(|e| format!("序列化失败: {e}"))?;
            s.with_conn(move |c| {
                c.execute(
                    "UPDATE account_tags SET data = ?1, updated_at = datetime('now','localtime') WHERE pk = ?2",
                    rusqlite::params![data, uid],
                )?;
                Ok(())
            })?;
        }
    }
    Ok(affected)
}

// ── 剩余积分缓存（remaining_credits.json → remaining_credits 表，8 平行 map 合并行）──

pub fn remaining_credits_load(s: &Store) -> RemainingCreditsFile {
    let mut f = RemainingCreditsFile::default();
    for (uid, data) in s.rows_all("remaining_credits").unwrap_or_default() {
        let get_f = |k: &str| data.get(k).and_then(Value::as_f64);
        let get_i = |k: &str| data.get(k).and_then(Value::as_i64);
        if let Some(v) = get_f("credits") {
            f.credits.insert(uid.clone(), v);
        }
        if let Some(v) = get_i("expire_time") {
            f.expire_times.insert(uid.clone(), v);
        }
        // 通用积分到期（API 网关调度口径，issue #28）；缺键 = 无到期约束/未刷新
        if let Some(v) = get_i("general_expire_time") {
            f.general_expire_times.insert(uid.clone(), v);
        }
        if let Some(v) = get_f("general") {
            f.general.insert(uid.clone(), v);
        }
        if let Some(v) = get_f("work") {
            f.work.insert(uid.clone(), v);
        }
        if let Some(v) = get_f("total_limit") {
            f.total_limit.insert(uid.clone(), v);
        }
        if let Some(v) = get_i("membership_expire") {
            f.membership_expire.insert(uid.clone(), v);
        }
        if let Some(v) = get_i("membership_next_billing") {
            f.membership_next_billing.insert(uid.clone(), v);
        }
        // 积分包明细（按包口径到期计算用）；解析失败的条目跳过不阻断
        if let Some(arr) = data.get("packs").and_then(Value::as_array) {
            let packs: Vec<crate::models::CreditPackDetail> = arr
                .iter()
                .filter_map(|p| serde_json::from_value(p.clone()).ok())
                .collect();
            f.packs.insert(uid.clone(), packs);
        }
    }
    f.updated_at = s.kv_get::<Option<String>>("remaining_credits_updated_at");
    f
}

/// 严格版积分快照读取（审查问题2，对齐 account_cooldowns_load_checked 范式）：
/// 读库失败或行结构损坏（非对象行 / packs 明细解析失败）一律显式上抛。凡「读基线
/// 参与整表覆写」的写点（fetch_remaining_credits 单账号回写 /
/// refresh_remaining_credits_impl 批量整表 save）必须用本版本——宽松版读失败折
/// Default 空基线，整表 save 会把全部账号积分快照清空。字段级缺键是合法形态
/// （部分刷新/旧数据），宽容保留；updated_at 元数据为纯展示面，严格读容忍
/// （Err 折 None，不影响行数据判定）。
pub fn remaining_credits_load_checked(s: &Store) -> Result<RemainingCreditsFile, String> {
    let mut f = RemainingCreditsFile::default();
    for (uid, data) in s.rows_all("remaining_credits")? {
        if !data.is_object() {
            return Err(format!("remaining_credits 损坏行 uid={uid}: 非对象行"));
        }
        let get_f = |k: &str| data.get(k).and_then(Value::as_f64);
        let get_i = |k: &str| data.get(k).and_then(Value::as_i64);
        if let Some(v) = get_f("credits") {
            f.credits.insert(uid.clone(), v);
        }
        if let Some(v) = get_i("expire_time") {
            f.expire_times.insert(uid.clone(), v);
        }
        // 通用积分到期（API 网关调度口径，issue #28）；缺键 = 无到期约束/未刷新
        if let Some(v) = get_i("general_expire_time") {
            f.general_expire_times.insert(uid.clone(), v);
        }
        if let Some(v) = get_f("general") {
            f.general.insert(uid.clone(), v);
        }
        if let Some(v) = get_f("work") {
            f.work.insert(uid.clone(), v);
        }
        if let Some(v) = get_f("total_limit") {
            f.total_limit.insert(uid.clone(), v);
        }
        if let Some(v) = get_i("membership_expire") {
            f.membership_expire.insert(uid.clone(), v);
        }
        if let Some(v) = get_i("membership_next_billing") {
            f.membership_next_billing.insert(uid.clone(), v);
        }
        // 积分包明细：宽松版解析失败跳过不阻断，严格版显式上抛（损坏明细会让
        // 「以最新为准整体覆盖」的写侧把空/残缺包清单落库）
        if let Some(arr) = data.get("packs").and_then(Value::as_array) {
            let packs: Vec<crate::models::CreditPackDetail> = arr
                .iter()
                .map(|p| {
                    serde_json::from_value(p.clone())
                        .map_err(|e| format!("remaining_credits 损坏行 uid={uid} packs 明细: {e}"))
                })
                .collect::<Result<_, String>>()?;
            f.packs.insert(uid.clone(), packs);
        }
    }
    f.updated_at = s.kv_get::<Option<String>>("remaining_credits_updated_at");
    Ok(f)
}

pub fn remaining_credits_save(s: &Store, f: &RemainingCreditsFile) -> Result<(), String> {
    // 并集 of 8 map 的键；每账号一行，仅写入存在的字段（缺省语义由 load 侧空值兜底）
    let maps_f: [&std::collections::HashMap<String, f64>; 4] =
        [&f.credits, &f.general, &f.work, &f.total_limit];
    let maps_i: [&std::collections::HashMap<String, i64>; 4] = [
        &f.expire_times,
        &f.general_expire_times,
        &f.membership_expire,
        &f.membership_next_billing,
    ];
    let mut uids: Vec<String> = Vec::new();
    for m in maps_f.iter() {
        for k in m.keys() {
            if !uids.iter().any(|u| u == k) {
                uids.push(k.clone());
            }
        }
    }
    for m in maps_i.iter() {
        for k in m.keys() {
            if !uids.iter().any(|u| u == k) {
                uids.push(k.clone());
            }
        }
    }
    for k in f.packs.keys() {
        if !uids.iter().any(|u| u == k) {
            uids.push(k.clone());
        }
    }
    let rows: Vec<(String, Value)> = uids
        .into_iter()
        .map(|uid| {
            let mut obj = serde_json::Map::new();
            let ins_f = |obj: &mut serde_json::Map<String, Value>, k: &str, m: &std::collections::HashMap<String, f64>| {
                if let Some(v) = m.get(&uid) {
                    obj.insert(k.into(), json!(v));
                }
            };
            let ins_i = |obj: &mut serde_json::Map<String, Value>, k: &str, m: &std::collections::HashMap<String, i64>| {
                if let Some(v) = m.get(&uid) {
                    obj.insert(k.into(), json!(v));
                }
            };
            ins_f(&mut obj, "credits", &f.credits);
            ins_i(&mut obj, "expire_time", &f.expire_times);
            ins_i(&mut obj, "general_expire_time", &f.general_expire_times);
            ins_f(&mut obj, "general", &f.general);
            ins_f(&mut obj, "work", &f.work);
            ins_f(&mut obj, "total_limit", &f.total_limit);
            ins_i(&mut obj, "membership_expire", &f.membership_expire);
            ins_i(&mut obj, "membership_next_billing", &f.membership_next_billing);
            // 积分包明细：有值才写（含空数组，空 = 刷新成功但无可用包）；老缓存无键 → load 侧无记录回退账号级口径
            if let Some(v) = f.packs.get(&uid) {
                obj.insert("packs".into(), json!(v));
            }
            (uid, Value::Object(obj))
        })
        .collect();
    // M4/M7：行表 + updated_at 元数据同事务落库（防两事务间崩溃/竞争留下分叉）
    let kv = serde_json::to_string(&f.updated_at).map_err(|e| format!("序列化失败: {e}"))?;
    s.rows_replace_with_kv("remaining_credits", &rows, "remaining_credits_updated_at", Some(&kv))
}

// ── 冷却状态（account_cooldowns.json → account_cooldowns 表）─────────────────

/// account_cooldowns 表级读改写互斥（审查 C4）：调度签到 save_cooldown 与手动
/// 清理命令（cooldown_clear 等）/解冻回写并发时，整表 load→save 互相覆盖丢冷却
/// 条目（已冷却账号被重新探测、对上游连打）。全部读改写点持锁；只读点不持锁。
/// 叶子锁：持锁期间不得再获取其他锁。
pub static ACCOUNT_COOLDOWNS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn account_cooldowns_load(s: &Store) -> AccountCooldownsFile {
    let cooldowns = s
        .rows_all("account_cooldowns")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(uid, data)| serde_json::from_value::<CooldownEntry>(data).ok().map(|e| (uid, e)))
        .collect();
    let updated_at = s.kv_get::<Option<String>>("account_cooldowns_updated_at");
    AccountCooldownsFile { cooldowns, updated_at }
}

pub fn account_cooldowns_save(s: &Store, f: &AccountCooldownsFile) -> Result<(), String> {
    let rows: Vec<(String, Value)> = f
        .cooldowns
        .iter()
        .map(|(uid, e)| serde_json::to_value(e).map(|v| (uid.clone(), v)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    // M4/M7：行表 + updated_at 元数据同事务落库
    let kv = serde_json::to_string(&f.updated_at).map_err(|e| format!("序列化失败: {e}"))?;
    s.rows_replace_with_kv("account_cooldowns", &rows, "account_cooldowns_updated_at", Some(&kv))
}

/// 严格版冷却表读取（审查修复，对齐 device_map_load_checked 范式）：读库失败或
/// 存在损坏行（解析失败/Null）一律显式上抛。凡「读基线参与整表覆写」的写点
/// （save_cooldown / 冷却清理 / 解冻回写等）必须用本版本——宽松版折空表会让
/// 空基线整表覆写（冷却丢失 → 已冷却账号被重新探测、对上游连打）。updated_at
/// 元数据为纯展示面，严格读容忍（Err 折 None，不影响行数据判定）。
pub fn account_cooldowns_load_checked(s: &Store) -> Result<AccountCooldownsFile, String> {
    let cooldowns = s
        .rows_all("account_cooldowns")?
        .into_iter()
        .map(|(uid, data)| {
            serde_json::from_value::<CooldownEntry>(data)
                .map(|e| (uid.clone(), e))
                .map_err(|e| format!("account_cooldowns 损坏行 uid={uid}: {e}"))
        })
        .collect::<Result<std::collections::HashMap<_, _>, String>>()?;
    let updated_at = s.kv_get::<Option<String>>("account_cooldowns_updated_at");
    Ok(AccountCooldownsFile { cooldowns, updated_at })
}

// ── 套餐身份（pay_status.json → pay_status 表）───────────────────────────────

pub fn pay_status_load(s: &Store) -> crate::commands::trae_apps::PayStatusFile {
    let statuses = s
        .rows_all("pay_status")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(uid, data)| {
            serde_json::from_value::<crate::commands::trae_apps::PayStatusEntry>(data)
                .ok()
                .map(|e| (uid, e))
        })
        .collect();
    let updated_at = s.kv_get::<Option<String>>("pay_status_updated_at");
    crate::commands::trae_apps::PayStatusFile { statuses, updated_at }
}

pub fn pay_status_save(s: &Store, f: &crate::commands::trae_apps::PayStatusFile) -> Result<(), String> {
    let rows: Vec<(String, Value)> = f
        .statuses
        .iter()
        .map(|(uid, e)| serde_json::to_value(e).map(|v| (uid.clone(), v)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    // M4/M7：行表 + updated_at 元数据同事务落库
    let kv = serde_json::to_string(&f.updated_at).map_err(|e| format!("序列化失败: {e}"))?;
    s.rows_replace_with_kv("pay_status", &rows, "pay_status_updated_at", Some(&kv))
}

// ── API Key（api_keys.json → api_keys 表 + kv 鉴权开关）──────────────────────

pub fn api_keys_load(s: &Store) -> ApiKeysFile {
    let keys = s
        .rows_all("api_keys")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_value(data).ok())
        .collect();
    ApiKeysFile {
        keys,
        auth_disabled: s.kv_get_raw("api_keys_auth_disabled").map(|v| v == "true").unwrap_or(false),
    }
}

pub fn api_keys_save(s: &Store, f: &ApiKeysFile) -> Result<(), String> {
    let rows: Vec<(String, Value)> = f
        .keys
        .iter()
        .map(|k| serde_json::to_value(k).map(|v| (k.id.clone(), v)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    // M4/M7：Key 注册表与鉴权开关 kv 同事务落库（最敏感分叉点——崩溃后可能
    // 出现「Key 已换而开关未改」的陈旧鉴权状态，鉴权语义与注册表不一致）
    s.rows_replace_with_kv(
        "api_keys",
        &rows,
        "api_keys_auth_disabled",
        Some(if f.auth_disabled { "true" } else { "false" }),
    )
}

// ── 自定义模型（custom_models.json → custom_models 表）───────────────────────

pub fn custom_models_load(s: &Store) -> CustomModelsFile {
    let models = s
        .rows_all("custom_models")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_value(data).ok())
        .collect();
    CustomModelsFile {
        models,
        updated_at: s.kv_get_raw("custom_models_updated_at").and_then(|v| v.parse().ok()).unwrap_or(0),
    }
}

pub fn custom_models_save(s: &Store, f: &CustomModelsFile) -> Result<(), String> {
    let rows: Vec<(String, Value)> = f
        .models
        .iter()
        .map(|m| serde_json::to_value(m).map(|v| (m.id.clone(), v)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    // M4/M7：行表 + updated_at 元数据同事务落库
    s.rows_replace_with_kv(
        "custom_models",
        &rows,
        "custom_models_updated_at",
        Some(&f.updated_at.to_string()),
    )
}

// ── 豆包账号池（doubao_accounts.json → doubao_accounts 表）───────────────────

pub fn doubao_pool_load(s: &Store) -> crate::commands::doubao::DoubaoAccountPool {
    let accounts = s
        .rows_all("doubao_accounts")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_value::<crate::commands::doubao::DoubaoAccount>(data).ok())
        .collect();
    let meta: Value = s.kv_get("doubao_pool_meta");
    crate::commands::doubao::DoubaoAccountPool {
        accounts,
        last_keepalive_at: meta.get("last_keepalive_at").and_then(Value::as_str).map(String::from),
        // vault 降级哨兵：DB 装载路径不涉及 vault 读，恒 false（仅 load_pool 检测）。
        // 字段带 #[serde(default)]（对抗审查 High 修复：任务链 to_value→from_value
        // 往返必须保留哨兵），此处手工构造仍显式 false
        vault_degraded: false,
    }
}

pub fn doubao_pool_save(s: &Store, pool: &crate::commands::doubao::DoubaoAccountPool) -> Result<(), String> {
    let rows: Vec<(String, Value)> = pool
        .accounts
        .iter()
        .map(|a| serde_json::to_value(a).map(|v| (a.user_id.clone(), v)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("序列化失败: {e}"))?;
    // M4/M7：行表 + keepalive 元数据同事务落库
    let meta = json!({ "last_keepalive_at": pool.last_keepalive_at });
    let kv = serde_json::to_string(&meta).map_err(|e| format!("序列化失败: {e}"))?;
    s.rows_replace_with_kv("doubao_accounts", &rows, "doubao_pool_meta", Some(&kv))
}

// ── WorkBuddy 账号池（workbuddy_accounts.json → wb_accounts 表，Value 语义）──

/// 读整池（结构 {accounts: [...]}；账号对象原样保真）
pub fn wb_pool_load(s: &Store) -> Value {
    let accounts: Vec<Value> = s
        .rows_all("wb_accounts")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect();
    json!({ "accounts": accounts })
}

/// 可失败口径读整池（审查 M-4）：rows_all 读取失败（库损坏/IO 故障）如实上抛，
/// 供调度器空池早退区分「真空池」与「读失败」——后者走 Err 重试链（mark_fail
/// 可见），不再被 unwrap_or_default 吞成空池静默 skipped_empty_pool 当日无声丢失
pub fn wb_pool_load_checked(s: &Store) -> Result<Value, String> {
    let rows = s.rows_all("wb_accounts")?;
    let mut damaged = 0usize;
    let accounts: Vec<Value> = rows
        .into_iter()
        .filter(|(_, data)| {
            // 显式拒绝 null/损坏行（审查修复）：不再依赖消费方 from_value 兜底的间接链路
            let ok = data.is_object();
            if !ok {
                damaged += 1;
            }
            ok
        })
        .map(|(_, data)| data)
        .collect();
    // 损坏行剔除留痕（审查修复）：checked 范式要求可观测——整池写回消费方
    //（shared_groups/codearts_common 读改写）会随写回丢失该行，无留痕则无从发现
    if damaged > 0 {
        crate::fs_utils::app_log_once(
            &s.data_dir,
            "store:wb_accounts:damaged",
            &format!("[store] wb_accounts 存在 {damaged} 条损坏行（非 JSON 对象），checked 读取剔除留痕"),
        );
    }
    Ok(json!({ "accounts": accounts }))
}

/// 写整池（对齐原「整文件写回」语义；pk = 账号 id，缺 id 用序号占位）
pub fn wb_pool_save(s: &Store, pool: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = pool.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
    // 占位主键避让（审查修复）：rows_replace 为 DELETE+裸 INSERT（无 ON CONFLICT），
    // 真实 id 恰为 "__idxN" 时与占位行主键冲突 → 整事务失败回滚，保存永远无法
    // 成功（自愈 = 改账号名）。占位符在已占用主键集合内顺延取空位
    let mut taken: std::collections::HashSet<String> = arr
        .iter()
        .filter_map(|a| a.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(String::from)
        .collect();
    let mut rows: Vec<(String, Value)> = Vec::with_capacity(arr.len());
    for (i, a) in arr.iter().enumerate() {
        let id = a.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let pk = match id {
            Some(id) => id.to_string(),
            None => {
                let mut n = i;
                let mut pk = format!("__idx{n}");
                while !taken.insert(pk.clone()) {
                    n += 1;
                    pk = format!("__idx{n}");
                }
                pk
            }
        };
        rows.push((pk, a.clone()));
    }
    s.rows_replace("wb_accounts", &rows)
}

// ── WorkBuddy token store（workbuddy_token_store.json → wb_tokens 表）────────

/// 读整库（结构 {version, tokens: {id: rec}}；wb_upstream 死引用统一收敛到此）。
/// 损坏行（data 非 JSON 对象，如手工编辑产生的 NULL）过滤丢弃，不混入消费方。
pub fn wb_token_store_load(s: &Store) -> Value {
    let tokens: serde_json::Map<String, Value> = s
        .rows_all("wb_tokens")
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| v.is_object())
        .collect();
    let version = s.kv_get_raw("wb_tokens_meta").and_then(|v| v.parse::<i64>().ok());
    let mut root = serde_json::Map::new();
    root.insert("tokens".into(), Value::Object(tokens));
    if let Some(v) = version {
        root.insert("version".into(), json!(v));
    }
    Value::Object(root)
}

/// 写整库（version 闸门由调用方维持，此处整表替换）
pub fn wb_token_store_save(s: &Store, store_val: &Value) -> Result<(), String> {
    let empty = serde_json::Map::new();
    let tokens = store_val.get("tokens").and_then(Value::as_object).unwrap_or(&empty);
    let rows: Vec<(String, Value)> =
        tokens.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // 审查修复（对齐 api_keys_save 的 M4/M7 收口）：行表替换与 version 闸门收进
    // 同一事务——原两独立事务间崩溃/SQLITE_BUSY 会留「token 行已换而 version 未动」
    // 分叉，跨进程（GUI 与 --task-run）各持不同 version 视图
    let kv = store_val
        .get("version")
        .and_then(Value::as_i64)
        .map(|v| v.to_string());
    s.rows_replace_with_kv("wb_tokens", &rows, "wb_tokens_meta", kv.as_deref())
}

/// 单账号 UPSERT（对齐 save_token_store 的 merge 增量写语义）
pub fn wb_token_store_upsert(s: &Store, id: &str, rec: &Value) -> Result<(), String> {
    s.row_upsert("wb_tokens", id, rec)
}

/// 仅写 version kv 元数据（供凭证收敛后的单行 upsert 路径维持版本闸门）
pub fn wb_token_store_save_version(s: &Store, version: i64) -> Result<(), String> {
    s.kv_set_raw("wb_tokens_meta", &version.to_string())
}

// ── 行文档表泛化原语（token store 通用化：wb / buddy-ai 双命名空间复用）──────

/// 任意 token store 表读取（结构 {version, tokens: {id: rec}}；损坏行过滤）
pub fn token_store_load(table: &str, s: &Store) -> Value {
    debug_assert!(super::schema::ROW_TABLES.contains(&table), "表不在白名单: {table}");
    let tokens: serde_json::Map<String, Value> = s
        .rows_all(table)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| v.is_object())
        .collect();
    let meta_key = format!("{table}_meta");
    let version = s.kv_get_raw(&meta_key).and_then(|v| v.parse::<i64>().ok());
    let mut root = serde_json::Map::new();
    root.insert("tokens".into(), Value::Object(tokens));
    if let Some(v) = version {
        root.insert("version".into(), json!(v));
    }
    Value::Object(root)
}

/// 任意 token store 表单账号 UPSERT
pub fn token_store_upsert(s: &Store, table: &str, id: &str, rec: &Value) -> Result<(), String> {
    debug_assert!(super::schema::ROW_TABLES.contains(&table), "表不在白名单: {table}");
    s.row_upsert(table, id, rec)
}

/// 任意 token store 表删除单账号（迁移/移除路径）
pub fn token_store_remove(s: &Store, table: &str, id: &str) -> Result<(), String> {
    debug_assert!(super::schema::ROW_TABLES.contains(&table), "表不在白名单: {table}");
    s.row_delete(table, id)
}

/// 任意 token store 表整库替换（version 闸门由调用方维持；buddy-ai 迁移/阶段 2 接线用）
#[allow(dead_code)]
pub fn token_store_save(table: &str, s: &Store, store_val: &Value) -> Result<(), String> {
    debug_assert!(super::schema::ROW_TABLES.contains(&table), "表不在白名单: {table}");
    let empty = serde_json::Map::new();
    let tokens = store_val.get("tokens").and_then(Value::as_object).unwrap_or(&empty);
    let rows: Vec<(String, Value)> =
        tokens.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    s.rows_replace(table, &rows)?;
    if let Some(v) = store_val.get("version").and_then(Value::as_i64) {
        s.kv_set_raw(&format!("{table}_meta"), &v.to_string())?;
    }
    Ok(())
}

// ── Buddy 国际版（buddy-ai）独立池（buddy_ai_accounts / buddy_ai_tokens 表）──
//
// §3.4 隔离清单：与 wb 池零共享；账号结构与 WorkBuddyAccount serde 同构
//（复用序列化形态，落库表独立）。

/// 读 buddy-ai 整池（结构 {accounts: [...]}）
pub fn buddy_ai_pool_load(s: &Store) -> Value {
    let accounts: Vec<Value> = s
        .rows_all("buddy_ai_accounts")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect();
    json!({ "accounts": accounts })
}

/// 写 buddy-ai 整池（pk = 账号 id，缺 id 用序号占位，语义同 wb_pool_save）
pub fn buddy_ai_pool_save(s: &Store, pool: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = pool.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
    let rows: Vec<(String, Value)> = arr
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let id = a.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            (id.map(String::from).unwrap_or_else(|| format!("__idx{i}")), a.clone())
        })
        .collect();
    s.rows_replace("buddy_ai_accounts", &rows)
}

// ── API 用量（api_usage.json → api_usage 表，(bucket, day) 行文档）───────────

fn bucket_name(b: UsageBucket) -> &'static str {
    match b {
        UsageBucket::Trae => "trae",
        UsageBucket::Wb => "wb",
        UsageBucket::Custom => "custom",
        UsageBucket::Qoder => "qoder",
        UsageBucket::BuddyAi => "buddy-ai",
        UsageBucket::CodeArts => "codearts",
    }
}

fn bucket_of(name: &str) -> Option<UsageBucket> {
    match name {
        "trae" => Some(UsageBucket::Trae),
        "wb" => Some(UsageBucket::Wb),
        "custom" => Some(UsageBucket::Custom),
        "qoder" => Some(UsageBucket::Qoder),
        "buddy-ai" => Some(UsageBucket::BuddyAi),
        "codearts" => Some(UsageBucket::CodeArts),
        _ => None,
    }
}

fn bucket_map_mut<'a>(f: &'a mut UsageFile, b: UsageBucket) -> &'a mut std::collections::HashMap<String, DayStats> {
    match b {
        UsageBucket::Trae => &mut f.days,
        UsageBucket::Wb => &mut f.wb_days,
        UsageBucket::Custom => &mut f.custom_days,
        UsageBucket::Qoder => &mut f.qoder_days,
        UsageBucket::BuddyAi => &mut f.buddy_ai_days,
        UsageBucket::CodeArts => &mut f.codearts_days,
    }
}

pub fn api_usage_load(s: &Store) -> UsageFile {
    let mut f = UsageFile::default();
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT bucket, day, data FROM api_usage")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    for (bucket, day, data) in rows {
        let (Some(b), Ok(stats)) = (bucket_of(&bucket), serde_json::from_str::<DayStats>(&data)) else {
            continue;
        };
        bucket_map_mut(&mut f, b).insert(day, stats);
    }
    f
}

pub fn api_usage_save(s: &Store, f: &UsageFile) -> Result<(), String> {
    let rows: Vec<(String, String, String)> = [
        (UsageBucket::Trae, &f.days),
        (UsageBucket::Wb, &f.wb_days),
        (UsageBucket::Custom, &f.custom_days),
        // 四桶对称（审查修复清单 v1.4.9 B8）：漏 Qoder 桶会使 JSON→SQLite 迁移时
        // Qoder 历史用量整表丢弃（api_usage_load 侧 bucket_map_mut 四桶齐全）
        (UsageBucket::Qoder, &f.qoder_days),
        // 审查修复（M8，国际版）：漏 BuddyAi 桶同因——save 侧丢桶会让
        // api_usage_load→save 往返及迁移导入静默清空 buddy-ai 历史用量
        //（load 侧 bucket_map_mut 五桶齐全，save 侧必须对称）
        (UsageBucket::BuddyAi, &f.buddy_ai_days),
        (UsageBucket::CodeArts, &f.codearts_days),
    ]
    .into_iter()
    .flat_map(|(b, map)| {
        map.iter().map(move |(day, stats)| {
            serde_json::to_string(stats).map(|text| (bucket_name(b).to_string(), day.clone(), text))
        })
    })
    .collect::<Result<_, _>>()
    .map_err(|e| format!("序列化失败: {e}"))?;
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM api_usage;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO api_usage(bucket, day, data, updated_at) VALUES(?1, ?2, ?3, datetime('now','localtime'))",
            )?;
            for (bucket, day, text) in &rows {
                stmt.execute(rusqlite::params![bucket, day, text])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

/// 单日行 UPSERT（每请求记账热路径：仅写当日一行，替代整表 DELETE+重插）
pub fn api_usage_upsert_day(s: &Store, bucket: &str, day: &str, data: &str) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute(
            "INSERT INTO api_usage(bucket, day, data, updated_at) VALUES(?1, ?2, ?3, datetime('now','localtime'))
             ON CONFLICT(bucket, day) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
            rusqlite::params![bucket, day, data],
        )?;
        Ok(())
    })
}

/// 保留期裁剪（超出 keep_days 的行删除；启动 load 时执行一次）
pub fn api_usage_prune(s: &Store, keep_days: i64) -> Result<(), String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(keep_days))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| {
        c.execute("DELETE FROM api_usage WHERE day < ?1", [cutoff.as_str()])?;
        Ok(())
    })
}

// ── Qoder 网关会话流水（issue #82 问题5：qoder_sessions 表）──────────────────

/// 单请求会话行 UPSERT（request_id 主键幂等；记账热路径直写，失败由调用方静默）。
/// issue #82 审查修复 A：同一信封重试（排队退避）复用同一 request_id，
/// 若首尝试失败行已落库，后到的成功行须覆盖（按 ts 更新，旧覆盖新为 no-op）；
/// 同 ts 重复记账（重放）不覆盖，保留首行口径。
#[allow(clippy::too_many_arguments)]
pub fn qoder_session_insert(
    s: &Store,
    request_id: &str,
    session_id: &str,
    uid: &str,
    date: &str,
    ts: i64,
    model: &str,
    credits: f64,
    pt: i64,
    ct: i64,
    duration_ms: i64,
    stream: bool,
    ok: bool,
    preview: &str,
    record_id: &str,
) -> Result<(), String> {
    // 防御（审查修复）：request_id 取自上游信封（外部可控字段），"agg:" 为
    // qoder_sessions_compact 聚合行保留前缀（DELETE 排除与 HAVING 判定依据）；
    // 上游伪造同前缀 id 会经 ON CONFLICT 顶撞/覆盖历史聚合行主键——入口统一换 uuid。
    // 判定与 SQLite GLOB（NOT GLOB 'agg:*'，ASCII 大小写敏感）同口径：小写化后
    // 前缀匹配，AGG:x 等大小写变体同样拦截（此前 starts_with 大小写敏感而
    // LIKE 不敏感，AGG:x 会落库但永不被合并删除，credits 永久双计——S2）
    let request_id = if request_id.to_ascii_lowercase().starts_with("agg:") {
        uuid::Uuid::new_v4().to_string()
    } else {
        request_id.to_string()
    };
    s.with_conn(|c| {
        c.execute(
            "INSERT INTO qoder_sessions
             (request_id, session_id, uid, date, ts, model, credits, pt, ct, duration_ms, stream, ok, preview, record_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(request_id) DO UPDATE SET
               uid = excluded.uid, date = excluded.date, ts = excluded.ts,
               model = excluded.model, credits = excluded.credits,
               pt = excluded.pt, ct = excluded.ct,
               duration_ms = excluded.duration_ms, stream = excluded.stream,
               ok = excluded.ok, preview = excluded.preview, record_id = excluded.record_id
             WHERE excluded.ts > qoder_sessions.ts",
            rusqlite::params![
                request_id, session_id, uid, date, ts, model, credits, pt, ct,
                duration_ms, stream as i64, ok as i64, preview, record_id
            ],
        )?;
        Ok(())
    })
}

/// qoder_sessions 保留期裁剪（与 api_usage 同口径 90 天；低频附带执行）
pub fn qoder_sessions_prune(s: &Store, keep_days: i64) -> Result<usize, String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(keep_days))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| Ok(c.execute("DELETE FROM qoder_sessions WHERE date < ?1", [cutoff.as_str()])?))
}

// ── Custom 网关会话流水（issue #149 P2：custom_sessions 表）──────────────────

/// 单请求会话行插入（request_id 由调用方内部生成 uuid，无冲突可能，纯 INSERT）。
/// 记账热路径直写，失败由调用方静默（与 qoder_session_insert 同策略）；
/// 每次 attempt 各记一行（成功/失败如实落账）。
#[allow(clippy::too_many_arguments)]
pub fn custom_session_insert(
    s: &Store,
    request_id: &str,
    session_id: &str,
    uid: &str,
    date: &str,
    ts: i64,
    model: &str,
    stage: &str,
    key_name: &str,
    pt: i64,
    ct: i64,
    duration_ms: i64,
    stream: bool,
    ok: bool,
    preview: &str,
) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute(
            "INSERT INTO custom_sessions
             (request_id, session_id, uid, date, ts, model, stage, key_name, pt, ct, duration_ms, stream, ok, preview)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                request_id, session_id, uid, date, ts, model, stage, key_name, pt, ct,
                duration_ms, stream as i64, ok as i64, preview
            ],
        )?;
        Ok(())
    })
}

/// 阶段2：CodeArts 网关单请求会话行插入（request_id 内部生成 uuid，纯 INSERT）。
/// 记账热路径直写，失败由调用方静默（与 custom_session_insert 同策略）
#[allow(clippy::too_many_arguments)]
pub fn codearts_session_insert(
    s: &Store,
    request_id: &str,
    session_id: &str,
    uid: &str,
    date: &str,
    ts: i64,
    model: &str,
    pt: i64,
    ct: i64,
    duration_ms: i64,
    stream: bool,
    ok: bool,
    preview: &str,
) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute(
            "INSERT INTO codearts_sessions
             (request_id, session_id, uid, date, ts, model, pt, ct, duration_ms, stream, ok, preview)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                request_id, session_id, uid, date, ts, model, pt, ct, duration_ms,
                stream as i64, ok as i64, preview
            ],
        )?;
        Ok(())
    })
}

/// codearts_sessions 保留期裁剪（与 api_usage 同口径 90 天；低频附带执行）
pub fn codearts_sessions_prune(s: &Store, keep_days: i64) -> Result<usize, String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(keep_days))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| Ok(c.execute("DELETE FROM codearts_sessions WHERE date < ?1", [cutoff.as_str()])?))
}

/// 宽容数值解析：官方字段为数值，但若以字符串数字形态返回（"123"），此前
/// as_i64().unwrap_or(0) 会静默落 0 使看板合计虚低且无告警——字符串可 parse 则接受
fn usage_num_i64(v: Option<&Value>) -> i64 {
    v.and_then(|x| {
        x.as_i64()
            .or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))
    })
    .unwrap_or(0)
}

fn usage_num_f64(v: Option<&Value>) -> f64 {
    v.and_then(|x| {
        x.as_f64()
            .or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))
    })
    .unwrap_or(0.0)
}

/// codearts_usage_daily 保留期裁剪（天×账号×模型粒度行只增不减；随 upsert 低频附带执行，
/// 对齐 credits 快照 365 天口径）
pub fn codearts_usage_daily_prune(s: &Store, keep_days: i64) -> Result<usize, String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(keep_days))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| Ok(c.execute("DELETE FROM codearts_usage_daily WHERE dt < ?1", [cutoff.as_str()])?))
}

/// CodeArts 官网每日用量批量落库（SyncUserDailyIndicators 增量同步；pk_id 主键幂等）。
pub fn codearts_usage_daily_upsert(s: &Store, rows: &[Value]) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let synced_at = now_iso();
    let mut n = 0usize;
    s.with_conn(|c| {
        for r in rows {
            let pk = r.get("pk_id").and_then(Value::as_str).unwrap_or("");
            let dt = r.get("dt").and_then(Value::as_str).unwrap_or("");
            let uid = r.get("user_id").and_then(Value::as_str).unwrap_or("");
            if pk.is_empty() || dt.is_empty() || uid.is_empty() {
                continue;
            }
            c.execute(
                "INSERT INTO codearts_usage_daily
                 (pk_id, dt, user_id, user_name, model_id, model_name, service_function,
                  input_tokens, output_tokens, total_tokens, credits, agent_duration, synced_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                 ON CONFLICT(pk_id) DO UPDATE SET
                   user_name=excluded.user_name, model_name=excluded.model_name,
                   input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens,
                   total_tokens=excluded.total_tokens, credits=excluded.credits,
                   agent_duration=excluded.agent_duration, synced_at=excluded.synced_at",
                rusqlite::params![
                    pk,
                    dt,
                    uid,
                    r.get("user_name").and_then(Value::as_str).unwrap_or(""),
                    r.get("model_id").and_then(Value::as_str).unwrap_or(""),
                    r.get("model_name").and_then(Value::as_str).unwrap_or(""),
                    r.get("service_function").and_then(Value::as_str).unwrap_or(""),
                    usage_num_i64(r.get("input_token_cnt")),
                    usage_num_i64(r.get("output_token_cnt")),
                    usage_num_i64(r.get("total_token_cnt")),
                    usage_num_f64(r.get("total_credit_cnt")),
                    usage_num_i64(r.get("agent_duration")),
                    synced_at,
                ],
            )?;
            n += 1;
        }
        Ok(())
    })?;
    // 低频附带保留期裁剪（失败不阻断落库）。必须在 with_conn 闭包外调用：
    // prune 内部再次 with_conn，Store::conn 是 std Mutex 不可重入，
    // 闭包内调用必自死锁且永不释放连接锁（冻结全应用 SQLite 操作）。
    let _ = codearts_usage_daily_prune(s, 365);
    Ok(n)
}

/// CodeArts 官网每日用量区间查询（天粒度行；看板官方源读取）。
pub fn codearts_usage_daily_query(
    s: &Store,
    start: &str,
    end: &str,
    user_id: Option<&str>,
    model: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut sql = String::from(
        "SELECT pk_id, dt, user_id, user_name, model_id, model_name, service_function,
                input_tokens, output_tokens, total_tokens, credits, agent_duration
         FROM codearts_usage_daily WHERE dt >= ?1 AND dt <= ?2",
    );
    if user_id.is_some() {
        sql.push_str(" AND user_id = ?3");
    }
    if model.is_some() {
        sql.push_str(if user_id.is_some() { " AND model_name = ?4" } else { " AND model_name = ?3" });
    }
    sql.push_str(" ORDER BY dt DESC, user_id, model_name");
    s.with_conn(|c| {
        let mut stmt = c.prepare(&sql)?;
        let mut params: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(start.to_string()), Box::new(end.to_string())];
        if let Some(u) = user_id {
            params.push(Box::new(u.to_string()));
        }
        if let Some(m) = model {
            params.push(Box::new(m.to_string()));
        }
        let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(refs.as_slice(), |r| {
                Ok(json!({
                    "pk_id": r.get::<_, String>(0)?,
                    "date": r.get::<_, String>(1)?,
                    "user_id": r.get::<_, String>(2)?,
                    "user_name": r.get::<_, String>(3)?,
                    "model_id": r.get::<_, String>(4)?,
                    "model": r.get::<_, String>(5)?,
                    "service_function": r.get::<_, String>(6)?,
                    "pt": r.get::<_, i64>(7)?,
                    "ct": r.get::<_, i64>(8)?,
                    "tokens": r.get::<_, i64>(9)?,
                    "credits": r.get::<_, f64>(10)?,
                    "agent_duration": r.get::<_, i64>(11)?,
                }))
            })?;
        // 本函数是看板官方源唯一数据源：行级/DB 级错误必须显式上抛——此前
        // filter_map(Result::ok) + unwrap_or_default 双层吞错，表损坏/锁 Busy 时
        // 看板静默显示空数据，与「从未同步」无法区分且合计虚低
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
}

/// CodeArts 官网每日用量：最早落库日期（无数据返回 None；前端引导口径用）。
pub fn codearts_usage_daily_min_date(s: &Store) -> Option<String> {
    s.with_conn(|c| {
        let v: Option<String> = c
            .query_row("SELECT MIN(dt) FROM codearts_usage_daily", [], |r| r.get(0))
            .ok()
            .flatten();
        Ok(v)
    })
    .ok()
    .flatten()
}

/// custom_sessions 保留期裁剪（与 qoder_sessions 同口径 90 天；低频附带执行）
pub fn custom_sessions_prune(s: &Store, keep_days: i64) -> Result<usize, String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(keep_days))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| Ok(c.execute("DELETE FROM custom_sessions WHERE date < ?1", [cutoff.as_str()])?))
}

/// 合并保留窗默认值（天）：早于 N 天的请求级流水参与合并（date < today-N），
/// 近 N 天保留请求级明细供排查；实际窗口经 settings.qoder_sessions_compact_days
/// 可配（环境配置页，非法/越界回退本值并 clamp 1..=90）
pub const QODER_SESSIONS_COMPACT_AFTER_DAYS: i64 = 3;

/// qoder_sessions 定时合并（幂等，qoder-sessions-compact 调度任务调用）：
/// 早于 before_days 的请求行按 **(date, uid, preview)** 合并为单行
/// （request_id = "agg:<date>:<uid>:<hex(preview)>"，hex 编码防 preview 冒号
/// 与超长污染主键）。
///
/// 分组键不含 session_id 是刻意的：历史落库行 session_id 为每请求随机值
/// （修复前的 seed 缺口），按 session_id 分组对旧行「每组一行」等于没合并；
/// 同轮请求 preview 恒相同（末条 user 消息），同轮归并即可压缩体积，
/// 页面读时聚合（aggregate_session_rows 两遍归并）再按 session_id 恢复会话级。
///
/// - SUM(credits/pt/ct)：合并前后行和恒一致；
/// - ts/session_id/model/preview：取组内最新请求（ORDER BY ts DESC,
///   request_id DESC，相关子查询引用 GROUP BY 列，SQLite 合法）；
/// - duration_ms/stream/ok：合并行不携带请求级语义，落 0/0/1（查询层不消费）；
/// - 幂等：已合并组（仅含 agg 行）经 HAVING 剔除不再重写；迟到行并入组后
///   下次运行 OR REPLACE 覆盖聚合行，累计正确不双计；
/// - 两步同事务（审查修复）：INSERT 与 DELETE 原子提交，中断整体回滚，
///   绝不遗留「聚合行+原始行」并存——并存会使读时聚合双倍展示，且下次
///   重跑 SUM 把旧聚合行自身计入而双倍固化（HAVING 仅要求组内有非 agg 行，
///   拦不住该场景，依赖事务保证）；
/// - 空 preview 行（失败早退）同组归并（同日同账号），合计诚实不隐藏。
///
/// 返回 (本次合并的会话组数, 删除的原始请求行数)。
pub fn qoder_sessions_compact(s: &Store, before_days: i64) -> Result<(usize, usize), String> {
    // 守卫（审查 S1 附带）：pub fn 无调用方保证，负数/0 会把当天活跃会话一并
    // 合并删除；调度器/设置层已 clamp 1..=90，此处再兜底 clamp 1..=365
    let before_days = before_days.clamp(1, 365);
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(before_days))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| {
        // 两步同事务（审查修复）：INSERT 与 DELETE 原子提交——中断（进程退出/
        // 语句报错）整体回滚，绝不遗留「聚合行+原始行」并存（并存会读时双倍
        // 展示，且下次重跑 SUM 把旧聚合行计入而双倍固化）
        let tx = c.unchecked_transaction()?;
        let merged = tx.execute(
            "INSERT OR REPLACE INTO qoder_sessions
             (request_id, session_id, uid, date, ts, model, credits, pt, ct, duration_ms, stream, ok, preview)
             SELECT 'agg:' || date || ':' || uid || ':' || hex(CAST(preview AS BLOB)),
                    (SELECT x.session_id FROM qoder_sessions x
                      WHERE x.date = q.date AND x.uid = q.uid AND x.preview = q.preview
                      ORDER BY x.ts DESC, x.request_id DESC LIMIT 1),
                    uid, date, MAX(ts),
                    (SELECT x.model FROM qoder_sessions x
                      WHERE x.date = q.date AND x.uid = q.uid AND x.preview = q.preview
                      ORDER BY x.ts DESC, x.request_id DESC LIMIT 1),
                    SUM(credits), SUM(pt), SUM(ct), 0, 0, 1,
                    preview
             FROM qoder_sessions q
             WHERE q.date < ?1
             GROUP BY q.date, q.uid, q.preview
             HAVING SUM(request_id NOT GLOB '[aA][gG][gG]:*') > 0",
            [&cutoff],
        )?;
        let deleted = tx.execute(
            "DELETE FROM qoder_sessions
             WHERE date < ?1 AND request_id NOT GLOB '[aA][gG][gG]:*'",
            [&cutoff],
        )?;
        tx.commit()?;
        Ok((merged, deleted))
    })
}

// ── Trae 积分流水（credits_history.json → credits_history 表）────────────────

pub fn credits_history_load(s: &Store) -> CreditsFile {
    let records = s
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT date, user_id, credits, delta FROM credits_history ORDER BY id")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(CreditRecord {
                        date: r.get(0)?,
                        user_id: r.get(1)?,
                        credits: r.get(2)?,
                        delta: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    CreditsFile { records }
}

/// 追加流水（替代原「整文件读改写」追加；同日内多条合法）
pub fn credits_history_append(s: &Store, records: &[CreditRecord]) -> Result<(), String> {
    s.with_conn(|c| {
        let mut stmt = c
            .prepare("INSERT INTO credits_history(date, user_id, credits, delta) VALUES(?1, ?2, ?3, ?4)")?;
        for r in records {
            stmt.execute(rusqlite::params![r.date, r.user_id, r.credits, r.delta])?;
        }
        Ok(())
    })
}

/// 整表替换（原「读取历史文件→整体覆盖」语义的等价物）
pub fn credits_history_save(s: &Store, f: &CreditsFile) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute_batch("BEGIN; DELETE FROM credits_history;")?;
        {
            let mut stmt = c
                .prepare("INSERT INTO credits_history(date, user_id, credits, delta) VALUES(?1, ?2, ?3, ?4)")?;
            for r in &f.records {
                stmt.execute(rusqlite::params![r.date, r.user_id, r.credits, r.delta])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── 每日积分快照（credits_daily.json → credits_daily 表）─────────────────────

pub fn credits_daily_load(s: &Store) -> CreditsDailyFile {
    let snapshots = s
        .with_conn(|c| {
            let mut stmt =
                c.prepare("SELECT date, total, earned, consumed, accounts FROM credits_daily ORDER BY date")?;
            let rows = stmt
                .query_map([], |r| {
                    let accounts_json: Option<String> = r.get(4)?;
                    let accounts = accounts_json
                        .as_deref()
                        .and_then(|t| serde_json::from_str(t).ok())
                        .unwrap_or_default();
                    Ok(crate::models::CreditsDailySnapshot {
                        date: r.get(0)?,
                        total: r.get(1)?,
                        earned: r.get(2)?,
                        consumed: r.get(3)?,
                        accounts,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    CreditsDailyFile { snapshots }
}

pub fn credits_daily_save(s: &Store, f: &CreditsDailyFile) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute_batch("BEGIN; DELETE FROM credits_daily;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO credits_daily(date, total, earned, consumed, accounts) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for x in &f.snapshots {
                let accounts_json = serde_json::to_string(&x.accounts).unwrap_or_else(|_| "{}".to_string());
                stmt.execute(rusqlite::params![x.date, x.total, x.earned, x.consumed, accounts_json])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── 签到结果（checkin_results.json → checkin_results 表）─────────────────────

pub fn checkin_results_load(s: &Store) -> crate::checkin_results::ResultsFile {
    use std::collections::BTreeMap;
    let mut days: BTreeMap<String, crate::checkin_results::DayRecord> = BTreeMap::new();
    let rows = s
        .with_conn(|c| {
            let mut stmt = c
                .prepare("SELECT day, uid, name, status, updated_at FROM checkin_results ORDER BY day, uid")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    for (day, uid, name, status, updated_at) in rows {
        days.entry(day).or_default().accounts.insert(
            uid,
            crate::checkin_results::AccountResult { name, status, updated_at },
        );
    }
    crate::checkin_results::ResultsFile { days }
}

pub fn checkin_results_save(s: &Store, f: &crate::checkin_results::ResultsFile) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute_batch("BEGIN; DELETE FROM checkin_results;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO checkin_results(day, uid, name, status, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (day, rec) in &f.days {
                for (uid, a) in &rec.accounts {
                    stmt.execute(rusqlite::params![day, uid, a.name, a.status, a.updated_at])?;
                }
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── 豆包签到结果（按日落库 → doubao_checkin_results 表）─────────────────────

pub fn doubao_checkin_results_load(
    s: &Store,
) -> crate::doubao_checkin_results::ResultsFile {
    doubao_checkin_results_try_load(s).unwrap_or_default()
}

/// 带失败透传的加载：DB 错误返回 None（读路径展示可用 load 回空；
/// 写路径 record_today 遇 None 必须中止——否则「load 失败回空 + 全量写」
/// 会把历史清空。配合 save 的按日 upsert 双保险）
pub fn doubao_checkin_results_try_load(
    s: &Store,
) -> Option<crate::doubao_checkin_results::ResultsFile> {
    use std::collections::BTreeMap;
    let mut days: BTreeMap<String, crate::doubao_checkin_results::DayRecord> = BTreeMap::new();
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT day, uid, name, status, reward, message, updated_at FROM doubao_checkin_results ORDER BY day, uid",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .ok()?;
    for (day, uid, name, status, reward, message, updated_at) in rows {
        days.entry(day).or_default().accounts.insert(
            uid,
            crate::doubao_checkin_results::AccountResult { name, status, reward, message, updated_at },
        );
    }
    Some(crate::doubao_checkin_results::ResultsFile { days })
}

pub fn doubao_checkin_results_save(
    s: &Store,
    f: &crate::doubao_checkin_results::ResultsFile,
) -> Result<(), String> {
    s.with_conn(|c| {
        c.execute_batch("BEGIN;")?;
        // 按日裁剪保留期外的历史（替代原「全表 DELETE + 重插」：
        // load 失败回空时全表替换会把 90 天历史清成仅当日，数据静默丢失）
        c.execute(
            "DELETE FROM doubao_checkin_results WHERE day < ?1",
            rusqlite::params![f.cutoff_day(crate::doubao_checkin_results::RETENTION_DAYS)],
        )?;
        {
            let mut stmt = c.prepare(
                "INSERT OR REPLACE INTO doubao_checkin_results(day, uid, name, status, reward, message, updated_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (day, rec) in &f.days {
                for (uid, a) in &rec.accounts {
                    stmt.execute(rusqlite::params![day, uid, a.name, a.status, a.reward, a.message, a.updated_at])?;
                }
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── WorkBuddy 签到结果（workbuddy_checkin_results.json → wb_checkin_results 表）──

/// 读回 {results: [...]}（按 id 升序 = 原追加序）
pub fn wb_checkin_results_load(s: &Store) -> Value {
    wb_checkin_results_rows(s).map_or(json!({ "results": [] }), |rows| json!({ "results": rows }))
}

/// 读回结果行（失败透传 None）：调用方需区分「空表」与「读失败」——写路径若把
/// 读失败当空表继续 save，会以残缺视图清库覆盖（P2 审查修复，对齐
/// doubao_checkin_results_try_load 口径）
pub fn wb_checkin_results_try_load(s: &Store) -> Option<Value> {
    wb_checkin_results_rows(s).map(|rows| json!({ "results": rows }))
}

/// 结果行读取本体（成功 Some(rows)，失败 None）
fn wb_checkin_results_rows(s: &Store) -> Option<Vec<Value>> {
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT date, time, user_id, name, status, message, reward, reward_pending, pre_balance, pre_wb_credits FROM wb_checkin_results ORDER BY id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let reward: Option<f64> = r.get(6)?;
                    let pending: Option<i64> = r.get(7)?;
                    let mut o = json!({
                        "date": r.get::<_, String>(0)?,
                        "time": r.get::<_, String>(1)?,
                        "user_id": r.get::<_, String>(2)?,
                        "name": r.get::<_, String>(3)?,
                        "status": r.get::<_, String>(4)?,
                        "message": r.get::<_, String>(5)?,
                        "reward": reward,
                    });
                    // issue #180：pending 标记 + 签到前余额基准仅在有值时携带
                    //（存量行/无 pending 行保持原 7 字段形态，回填检索按 ==true 判定）
                    if pending == Some(1) {
                        o["reward_pending"] = json!(true);
                        for (k, i) in [("pre_balance", 8usize), ("pre_wb_credits", 9)] {
                            let v: Option<f64> = r.get(i)?;
                            if let Some(f) = v {
                                o[k] = json!(f);
                            }
                        }
                    }
                    Ok(o)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .ok()?;
    Some(rows)
}

/// 整表替换（原「读改写 results 数组 + 90 天裁剪」的落库等价物，裁剪仍由调用方计算）
pub fn wb_checkin_results_save(s: &Store, root: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = root.get("results").and_then(Value::as_array).unwrap_or(&empty);
    s.with_conn(|c| {
        c.execute_batch("BEGIN; DELETE FROM wb_checkin_results;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO wb_checkin_results(date, time, user_id, name, status, message, reward, reward_pending, pre_balance, pre_wb_credits) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for r in arr {
                let reward = r.get("reward").and_then(Value::as_f64);
                // issue #180：pending 标记 + 签到前余额基准随行落库（此前被 7 列
                // INSERT 静默丢弃，T+1 差值回填失效）；无 pending 行三值恒 NULL
                let pending = r.get("reward_pending").and_then(Value::as_bool);
                let (pre_balance, pre_wb_credits) = if pending == Some(true) {
                    (
                        r.get("pre_balance").and_then(Value::as_f64),
                        r.get("pre_wb_credits").and_then(Value::as_f64),
                    )
                } else {
                    (None, None)
                };
                stmt.execute(rusqlite::params![
                    r.get("date").and_then(Value::as_str).unwrap_or(""),
                    r.get("time").and_then(Value::as_str).unwrap_or(""),
                    r.get("user_id").and_then(Value::as_str).unwrap_or(""),
                    r.get("name").and_then(Value::as_str).unwrap_or(""),
                    r.get("status").and_then(Value::as_str).unwrap_or(""),
                    r.get("message").and_then(Value::as_str).unwrap_or(""),
                    reward,
                    pending.map(|p| p as i64),
                    pre_balance,
                    pre_wb_credits,
                ])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── buddy-ai 每日活跃打卡结果（P2 对齐 wb_checkin_results；镜像同构）──

/// 读回 {results: [...]}（按 id 升序 = 原追加序）
pub fn buddy_ai_checkin_results_load(s: &Store) -> Value {
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT date, time, user_id, name, status, message, reward FROM buddy_ai_checkin_results ORDER BY id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let reward: Option<f64> = r.get(6)?;
                    Ok(json!({
                        "date": r.get::<_, String>(0)?,
                        "time": r.get::<_, String>(1)?,
                        "user_id": r.get::<_, String>(2)?,
                        "name": r.get::<_, String>(3)?,
                        "status": r.get::<_, String>(4)?,
                        "message": r.get::<_, String>(5)?,
                        "reward": reward,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    json!({ "results": rows })
}

/// 整表替换（裁剪由调用方计算）
pub fn buddy_ai_checkin_results_save(s: &Store, root: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = root.get("results").and_then(Value::as_array).unwrap_or(&empty);
    s.with_conn(|c| {
        c.execute_batch("BEGIN; DELETE FROM buddy_ai_checkin_results;")?;
        {
            let mut stmt = c.prepare(
                "INSERT INTO buddy_ai_checkin_results(date, time, user_id, name, status, message, reward) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for r in arr {
                let reward = r.get("reward").and_then(Value::as_f64);
                stmt.execute(rusqlite::params![
                    r.get("date").and_then(Value::as_str).unwrap_or(""),
                    r.get("time").and_then(Value::as_str).unwrap_or(""),
                    r.get("user_id").and_then(Value::as_str).unwrap_or(""),
                    r.get("name").and_then(Value::as_str).unwrap_or(""),
                    r.get("status").and_then(Value::as_str).unwrap_or(""),
                    r.get("message").and_then(Value::as_str).unwrap_or(""),
                    reward,
                ])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── P8：buddy-ai 每日积分快照（镜像 wb_credits_history 同构）───────────────

/// 读回 {snapshots: [...]}（按日期升序）
pub fn buddy_ai_credits_history_load(s: &Store) -> Value {
    let rows = s
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT date, ts, total_balance, accounts, earned FROM buddy_ai_credits_history ORDER BY date",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let accounts: String = r.get(3)?;
                    Ok(json!({
                        "date": r.get::<_, String>(0)?,
                        "ts": r.get::<_, i64>(1)?,
                        "total_balance": r.get::<_, f64>(2)?,
                        "accounts": serde_json::from_str::<Value>(&accounts)
                            .unwrap_or(Value::Array(vec![])),
                        "earned": r.get::<_, Option<f64>>(4)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    json!({ "snapshots": rows })
}

/// 同日覆盖 UPSERT（打卡回写/手动同步双挂点调用，当日多账号回写自然收敛为最终态）
pub fn buddy_ai_credits_history_upsert(s: &Store, snap: &Value) -> Result<(), String> {
    let date = snap.get("date").and_then(Value::as_str).unwrap_or("").to_string();
    if date.is_empty() {
        return Err("快照缺 date 字段".into());
    }
    let ts = snap.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let total = snap.get("total_balance").and_then(Value::as_f64).unwrap_or(0.0);
    let accounts = serde_json::to_string(
        snap.get("accounts").unwrap_or(&Value::Array(vec![])),
    )
    .map_err(|e| format!("序列化失败: {e}"))?;
    let earned = snap.get("earned").and_then(Value::as_f64);
    s.with_conn(move |c| {
        c.execute(
            "INSERT INTO buddy_ai_credits_history(date, ts, total_balance, accounts, earned) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(date) DO UPDATE SET ts = excluded.ts, total_balance = excluded.total_balance, accounts = excluded.accounts, earned = excluded.earned",
            rusqlite::params![date, ts, total, accounts, earned],
        )?;
        Ok(())
    })
}

/// 365 天滚动裁剪
pub fn buddy_ai_credits_history_prune(s: &Store) -> Result<(), String> {
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(365))
        .format("%Y-%m-%d")
        .to_string();
    s.with_conn(|c| {
        c.execute("DELETE FROM buddy_ai_credits_history WHERE date < ?1", [cutoff.as_str()])?;
        Ok(())
    })
}

// ── 豆包运维历史（doubao_health_history.json → doubao_health_events 表）──────

pub fn doubao_health_load(s: &Store) -> Vec<Value> {
    s.with_conn(|c| {
        let mut stmt = c.prepare("SELECT payload FROM doubao_health_events ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|p| serde_json::from_str(&p).ok())
            .collect())
    })
    .unwrap_or_default()
}

/// 整表替换（cap 由调用方裁剪后传入；原「超限 drain 最旧」语义保留在调用方）
pub fn doubao_health_save(s: &Store, events: &[Value]) -> Result<(), String> {
    // 序列化在事务外完成
    let mut payloads: Vec<String> = Vec::with_capacity(events.len());
    for e in events {
        payloads.push(serde_json::to_string(e).map_err(|e| format!("序列化失败: {e}"))?);
    }
    s.with_conn(move |c| {
        c.execute_batch("BEGIN; DELETE FROM doubao_health_events;")?;
        {
            let mut stmt = c.prepare("INSERT INTO doubao_health_events(payload) VALUES(?1)")?;
            for p in &payloads {
                stmt.execute(rusqlite::params![p])?;
            }
        }
        c.execute_batch("COMMIT;")?;
        Ok(())
    })
    .or_else(|e| {
        s.rollback_cleanup();
        Err(e)
    })
}

// ── Qoder 账号池（F-80 M1；qoder_accounts 表，Value 语义，与 wb_pool 同款）──

/// 读整池（结构 {accounts: [...]}；账号对象原样保真）
pub fn qoder_pool_load(s: &Store) -> Value {
    let accounts: Vec<Value> = s
        .rows_all("qoder_accounts")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect();
    json!({ "accounts": accounts })
}

/// 可失败口径读整池（审查 M-4，同 wb_pool_load_checked）
pub fn qoder_pool_load_checked(s: &Store) -> Result<Value, String> {
    let rows = s.rows_all("qoder_accounts")?;
    let mut damaged = 0usize;
    let accounts: Vec<Value> = rows
        .into_iter()
        .filter(|(_, data)| {
            let ok = data.is_object();
            if !ok {
                damaged += 1;
            }
            ok
        })
        .map(|(_, data)| data)
        .collect();
    // 损坏行剔除留痕（同 wb_pool_load_checked：整池写回消费方会随写回丢失该行）
    if damaged > 0 {
        crate::fs_utils::app_log_once(
            &s.data_dir,
            "store:qoder_accounts:damaged",
            &format!("[store] qoder_accounts 存在 {damaged} 条损坏行（非 JSON 对象），checked 读取剔除留痕"),
        );
    }
    Ok(json!({ "accounts": accounts }))
}

/// 写整池（pk = 账号 id，缺 id 用序号占位）
pub fn qoder_pool_save(s: &Store, pool: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = pool.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
    let rows: Vec<(String, Value)> = arr
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let id = a.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            (id.map(String::from).unwrap_or_else(|| format!("__idx{i}")), a.clone())
        })
        .collect();
    s.rows_replace("qoder_accounts", &rows)
}

// ── Qoder token store（qoder_tokens 表；结构 {version, tokens: {id: rec}}）──

/// 读整库（损坏行过滤丢弃，不混入消费方；version 存 kv qoder_tokens_meta）
pub fn qoder_token_store_load(s: &Store) -> Value {
    let tokens: serde_json::Map<String, Value> = s
        .rows_all("qoder_tokens")
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| v.is_object())
        .collect();
    let version = s.kv_get_raw("qoder_tokens_meta").and_then(|v| v.parse::<i64>().ok());
    let mut root = serde_json::Map::new();
    root.insert("tokens".into(), Value::Object(tokens));
    if let Some(v) = version {
        root.insert("version".into(), json!(v));
    }
    Value::Object(root)
}

/// 写整库（version 闸门由调用方维持，此处整表替换）
pub fn qoder_token_store_save(s: &Store, store_val: &Value) -> Result<(), String> {
    let empty = serde_json::Map::new();
    let tokens = store_val.get("tokens").and_then(Value::as_object).unwrap_or(&empty);
    let rows: Vec<(String, Value)> =
        tokens.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // 审查修复：行表替换与 version 闸门同事务（对齐 wb_token_store_save 收口）
    let kv = store_val
        .get("version")
        .and_then(Value::as_i64)
        .map(|v| v.to_string());
    s.rows_replace_with_kv("qoder_tokens", &rows, "qoder_tokens_meta", kv.as_deref())
}

/// 单行 UPSERT（qoder_tokens 表；审查 P2 跨进程 last-writer-wins 修复）：整表
/// rows_replace 为「DELETE 全表 + 重插」，他进程在窗口内并发写入的其他账号行会被
/// 整体吞掉；逐行 upsert（INSERT ... ON CONFLICT(pk) DO UPDATE）仅覆盖目标 pk 行，
/// 跨进程并发保存互不丢行。version 闸门与 qoder_tokens_meta 维护仍由调用方负责
pub fn qoder_token_store_row_upsert(s: &Store, id: &str, row: &Value) -> Result<(), String> {
    s.row_upsert("qoder_tokens", id, row)
}

/// 单行读取（qoder_tokens 表；行级读改写原语配套，防整表 load→replace 覆盖窗口）
pub fn qoder_token_store_row_get(s: &Store, id: &str) -> Result<Option<Value>, String> {
    s.row_get("qoder_tokens", id)
}

/// 单行删除（qoder_tokens 表；remove_token 消费——仅移除目标 pk 行，不经整表
/// rows_replace，防吞掉他进程并发写入的其他账号行）
pub fn qoder_token_store_row_delete(s: &Store, id: &str) -> Result<(), String> {
    s.row_delete("qoder_tokens", id)
}

// ── Qoder 签到结果（qoder_checkin_results 表；行文档 + 90 天滚动由调用方裁剪）──

/// 读回 {results: [...]}（rows_all 按 rowid 序 = 原追加序）
pub fn qoder_checkin_results_load(s: &Store) -> Value {
    let results: Vec<Value> = s
        .rows_all("qoder_checkin_results")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect();
    json!({ "results": results })
}

/// 单条签到结果 UPSERT + 90 天滚动裁剪。
/// pk = `date|user_id|time_ms`（内容派生）：原 `date|user_id|idx` 的 idx 是「载入时数组
/// 下标」，计划任务与 UI 触发两进程各自从 0 计数，同日同账号并发写入必然互相覆盖；
/// 秒级 time 同账号同秒仍会碰撞，故优先毫秒级 time_ms（旧记录/旧调用方回退 time 兼容）。
/// 裁剪为逐 pk DELETE，仅删过期行不触碰新写入（对齐 qoder_credits_history_upsert 模式）。
pub fn qoder_checkin_results_upsert(s: &Store, rec: &Value) -> Result<(), String> {
    let date = rec.get("date").and_then(Value::as_str).unwrap_or("").to_string();
    let uid = rec.get("user_id").and_then(Value::as_str).unwrap_or("").to_string();
    let tail = match rec.get("time_ms").and_then(Value::as_i64) {
        Some(ms) => ms.to_string(),
        None => rec
            .get("time")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    };
    if date.is_empty() || uid.is_empty() || tail.is_empty() {
        return Err("签到结果缺少 date/user_id/time_ms(time)".into());
    }
    s.row_upsert("qoder_checkin_results", &format!("{date}|{uid}|{tail}"), rec)?;
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let stale: Vec<String> = s
        .rows_all("qoder_checkin_results")
        .unwrap_or_default()
        .into_iter()
        .map(|(pk, _)| pk)
        .filter(|pk| pk.as_str() < cutoff.as_str())
        .collect();
    let mut fail = 0usize;
    let mut first_err = String::new();
    for pk in stale {
        if let Err(e) =
            s.with_conn(|c| c.execute("DELETE FROM qoder_checkin_results WHERE pk = ?1", [&pk]))
        {
            fail += 1;
            if first_err.is_empty() {
                first_err = e;
            }
        }
    }
    if fail > 0 {
        // 裁剪失败不影响本次写入，过期行留待下次；app_log 留痕（GUI 打包环境
        // 无控制台，eprintln 不可见）
        crate::fs_utils::app_log(
            &s.data_dir,
            &format!("[qoder] 签到结果滚动裁剪删除失败 {fail} 条（首错: {first_err}），过期行将留待下次裁剪"),
        );
    }
    Ok(())
}

// ── Qoder 每日积分快照（qoder_credits_history 表；pk = date，同日覆盖）──────

/// 读全部快照（按 pk 升序 = 日期升序）
pub fn qoder_credits_history_load(s: &Store) -> Vec<Value> {
    s.rows_all("qoder_credits_history")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect()
}

/// 同日覆盖 upsert + 365 天裁剪（pk 即 date，YYYY-MM-DD 字符串比较即时间序）
pub fn qoder_credits_history_upsert(s: &Store, snap: &Value) -> Result<(), String> {
    let date = snap.get("date").and_then(Value::as_str).unwrap_or("").to_string();
    if date.is_empty() {
        return Err("快照缺少 date 字段".into());
    }
    s.row_upsert("qoder_credits_history", &date, snap)?;
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(365))
        .format("%Y-%m-%d")
        .to_string();
    let stale: Vec<String> = s
        .rows_all("qoder_credits_history")
        .unwrap_or_default()
        .into_iter()
        .map(|(pk, _)| pk)
        .filter(|pk| pk.as_str() < cutoff.as_str())
        .collect();
    let mut fail = 0usize;
    let mut first_err = String::new();
    for pk in stale {
        if let Err(e) =
            s.with_conn(|c| c.execute("DELETE FROM qoder_credits_history WHERE pk = ?1", [&pk]))
        {
            fail += 1;
            if first_err.is_empty() {
                first_err = e;
            }
        }
    }
    if fail > 0 {
        crate::fs_utils::app_log(
            &s.data_dir,
            &format!("[qoder] 积分快照滚动裁剪删除失败 {fail} 条（首错: {first_err}），过期行将留待下次裁剪"),
        );
    }
    Ok(())
}

// ── CodeArts（华为云码道，国内站）────────────────────────────────────────────
// 与 Qoder 同构的四张行文档表：账号池 / token store / 签到结果（90 天）/ 积分快照（365 天）。

/// 读整池（结构 {accounts: [...]}；账号对象原样保真）
pub fn codearts_pool_load(s: &Store) -> Value {
    let accounts: Vec<Value> = s
        .rows_all("codearts_accounts")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect();
    json!({ "accounts": accounts })
}

/// 可失败口径读整池（写路径把关，防损坏行被整池覆盖）
pub fn codearts_pool_load_checked(s: &Store) -> Result<Value, String> {
    let rows = s.rows_all("codearts_accounts")?;
    let mut damaged = 0usize;
    let accounts: Vec<Value> = rows
        .into_iter()
        .filter(|(_, data)| {
            let ok = data.is_object();
            if !ok {
                damaged += 1;
            }
            ok
        })
        .map(|(_, data)| data)
        .collect();
    // 损坏行剔除留痕（同 wb_pool_load_checked：整池写回消费方会随写回丢失该行）
    if damaged > 0 {
        crate::fs_utils::app_log_once(
            &s.data_dir,
            "store:codearts_accounts:damaged",
            &format!("[store] codearts_accounts 存在 {damaged} 条损坏行（非 JSON 对象），checked 读取剔除留痕"),
        );
    }
    Ok(json!({ "accounts": accounts }))
}

/// 写整池（pk = 账号 id）
pub fn codearts_pool_save(s: &Store, pool: &Value) -> Result<(), String> {
    let empty = Vec::new();
    let arr = pool.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
    let rows: Vec<(String, Value)> = arr
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let id = a.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            (id.map(String::from).unwrap_or_else(|| format!("__idx{i}")), a.clone())
        })
        .collect();
    s.rows_replace("codearts_accounts", &rows)
}

/// 读 token store（结构 {version, tokens: {id: rec}}；AK/SK 明文由 tasks 层从 vault 回填）
pub fn codearts_token_store_load(s: &Store) -> Value {
    let tokens: serde_json::Map<String, Value> = s
        .rows_all("codearts_tokens")
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| v.is_object())
        .collect();
    let version = s.kv_get_raw("codearts_tokens_meta").and_then(|v| v.parse::<i64>().ok());
    let mut root = serde_json::Map::new();
    root.insert("tokens".into(), Value::Object(tokens));
    if let Some(v) = version {
        root.insert("version".into(), json!(v));
    }
    Value::Object(root)
}

/// 写 token store（整表替换 + version）
pub fn codearts_token_store_save(s: &Store, store_val: &Value) -> Result<(), String> {
    let empty = serde_json::Map::new();
    let tokens = store_val.get("tokens").and_then(Value::as_object).unwrap_or(&empty);
    let rows: Vec<(String, Value)> = tokens.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // 审查修复：行表替换与 version 闸门同事务（对齐 wb_token_store_save 收口）
    let kv = store_val
        .get("version")
        .and_then(Value::as_i64)
        .map(|v| v.to_string());
    s.rows_replace_with_kv("codearts_tokens", &rows, "codearts_tokens_meta", kv.as_deref())
}

/// 读签到结果（返回行数组 Vec<Value>，按 rowid 追加序；pk = date|user_id|time_ms）
pub fn codearts_checkin_results_load(s: &Store) -> Vec<Value> {
    s.rows_all("codearts_checkin_results")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect()
}

/// 批量签到结果 UPSERT + 90 天裁剪。pk = date|uid|time_ms（毫秒防并发碰撞）。
pub fn codearts_checkin_results_upsert(s: &Store, recs: &[Value]) -> Result<(), String> {
    for rec in recs {
        let date = rec.get("date").and_then(Value::as_str).unwrap_or("").to_string();
        let uid = rec.get("user_id").and_then(Value::as_str).unwrap_or("").to_string();
        let tail = match rec.get("time_ms").and_then(Value::as_i64) {
            Some(ms) => ms.to_string(),
            None => rec.get("time").and_then(Value::as_str).unwrap_or("").to_string(),
        };
        if date.is_empty() || uid.is_empty() || tail.is_empty() {
            return Err("签到结果缺少 date/user_id/time_ms(time)".into());
        }
        s.row_upsert("codearts_checkin_results", &format!("{date}|{uid}|{tail}"), rec)?;
    }
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let stale: Vec<String> = s
        .rows_all("codearts_checkin_results")
        .unwrap_or_default()
        .into_iter()
        .map(|(pk, _)| pk)
        .filter(|pk| pk.as_str() < cutoff.as_str())
        .collect();
    // 裁剪失败留痕（qoder 同族口径）：不影响本次写入，过期行留待下次裁剪；
    // GUI 打包环境（无控制台）eprintln 不可见，走 app_log
    let mut fail = 0usize;
    let mut first_err = String::new();
    for pk in stale {
        if let Err(e) =
            s.with_conn(|c| c.execute("DELETE FROM codearts_checkin_results WHERE pk = ?1", [&pk]))
        {
            fail += 1;
            if first_err.is_empty() {
                first_err = e;
            }
        }
    }
    if fail > 0 {
        crate::fs_utils::app_log(
            &s.data_dir,
            &format!("[codearts] 签到结果滚动裁剪删除失败 {fail} 条（首错: {first_err}），过期行将留待下次裁剪"),
        );
    }
    Ok(())
}

/// 读积分快照（按 pk = date 升序）
pub fn codearts_credits_history_load(s: &Store) -> Vec<Value> {
    s.rows_all("codearts_credits_history")
        .unwrap_or_default()
        .into_iter()
        .map(|(_, data)| data)
        .collect()
}

/// 批量积分快照 UPSERT（pk = date 同日覆盖）+ 365 天裁剪
pub fn codearts_credits_history_upsert(s: &Store, snaps: &[Value]) -> Result<(), String> {
    for snap in snaps {
        let date = snap.get("date").and_then(Value::as_str).unwrap_or("").to_string();
        if date.is_empty() {
            return Err("快照缺少 date 字段".into());
        }
        s.row_upsert("codearts_credits_history", &date, snap)?;
    }
    let cutoff = (chrono::Local::now().date_naive() - chrono::Duration::days(365))
        .format("%Y-%m-%d")
        .to_string();
    let stale: Vec<String> = s
        .rows_all("codearts_credits_history")
        .unwrap_or_default()
        .into_iter()
        .map(|(pk, _)| pk)
        .filter(|pk| pk.as_str() < cutoff.as_str())
        .collect();
    // 裁剪失败留痕（qoder 同族口径）
    let mut fail = 0usize;
    let mut first_err = String::new();
    for pk in stale {
        if let Err(e) =
            s.with_conn(|c| c.execute("DELETE FROM codearts_credits_history WHERE pk = ?1", [&pk]))
        {
            fail += 1;
            if first_err.is_empty() {
                first_err = e;
            }
        }
    }
    if fail > 0 {
        crate::fs_utils::app_log(
            &s.data_dir,
            &format!("[codearts] 积分快照滚动裁剪删除失败 {fail} 条（首错: {first_err}），过期行将留待下次裁剪"),
        );
    }
    Ok(())
}
