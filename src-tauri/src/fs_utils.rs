//! 文件读写工具：原子替换 + 容错加载 + 时间辅助。
use std::fs;
use std::io::Write;
use std::path::Path;

/// 读取 JSON，文件不存在或解析失败返回默认值。
/// P1（审查）：解析前剥 UTF-8 BOM（Windows 记事本编辑过的配置带 EF BB BF 前缀，
/// 不剥会解析失败→静默回退默认值→后续写回覆盖用户配置）；解析失败经 app_log
/// 打印文件名与原因（可见化），仍返回默认值不 panic。
pub fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match fs::read_to_string(path) {
        Ok(s) if !s.trim().is_empty() => {
            let s = s.trim_start_matches('\u{feff}');
            match serde_json::from_str(s) {
                Ok(v) => v,
                Err(e) => {
                    app_log_default(&format!(
                        "JSON 解析失败（已回退默认值）: {}: {e}",
                        path.display()
                    ));
                    T::default()
                }
            }
        }
        _ => T::default(),
    }
}

/// 无 data_dir 入参场景的兜底 app_log：fs_utils 多数调用方只持文件路径，按
/// state.rs 同源规则（platform::app_support_root：Windows=%APPDATA%、macOS=
/// $HOME/Library/Application Support）定位数据目录；定位失败或写日志失败均
/// 静默放弃（日志失败不影响读取主流程）。
/// 审查修复（main 侧并入）：改为公开，供无 data_dir 上下文的一次性降级观测
/// （如 Qoder 原生风控身份解析失败时落 app.log）。
pub fn app_log_default(msg: &str) {
    if let Ok(root) = crate::platform::app_support_root() {
        app_log(&root.join(crate::state::DATA_DIR_NAME), msg);
    }
}

// （SQLite 化 P3：read_json_cached 解析缓存随 6 个热路径文件迁入 store 后删除；
//  write_json 的 evict 调用一并移除）

/// 原子写：先写临时文件再 rename，避免断电损坏。
/// 临时文件名带 pid+纳秒后缀：并发写者（如模型列表的读取自愈与官网同步）互不踩踏。
pub fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), nanos));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败: {e}"))?;
        let buf = serde_json::to_vec_pretty(value).map_err(|e| format!("序列化失败: {e}"))?;
        f.write_all(&buf).map_err(|e| format!("写入失败: {e}"))?;
        f.flush().map_err(|e| format!("刷新失败: {e}"))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("替换文件失败: {e}"))?;
    Ok(())
}

/// 文本原子写（同 write_json 的 temp+rename 模型；供 machineid / storage.json 等
/// 非 JSON 序列化路径复用，防断电产生半截指纹文件）。
pub fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), nanos));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败: {e}"))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("写入失败: {e}"))?;
        f.flush().map_err(|e| format!("刷新失败: {e}"))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("替换文件失败: {e}"))?;
    Ok(())
}

/// 掩码：保留前4后4，中间用 … 代替。
pub fn mask(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        return s.to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{}…{}", head, tail)
}

/// 凭证级掩码（审查 P1）：无论长度一律不返回原文——短 token 也全掩码。
/// 用于 JWT / sessionid / sid_guard / ttwid 等等同密码的字段的列表展示。
pub fn mask_secret(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{}****{}", head, tail)
}

/// user_id / 账号 id / 快照槽位作文件系统路径段时的安全校验（审查 P0-1 全仓统一入口）。
/// 只做字符集白名单（字母数字 - _ .），杜绝 `..`、绝对路径、分隔符注入导致的目录逃逸；
/// 池内存在性校验由各调用方按各自账号池补充（wb_chat_uid_guard 模式）。
/// 注：`.` 用于快照槽位轮转后缀（<slot>.bak / <slot>.bak2，switcher/copy.rs），
/// `..` 与裸 `.` 仍被显式拒绝——后者 join 后退化为目录本身，而 profile_delete 对
/// 校验后的槽位整目录删除（remove_dir_all），放行裸 `.` 等于放行整目录清除。
pub fn ensure_uid_safe(uid: &str) -> Result<(), String> {
    if uid.is_empty()
        || uid.len() > 64
        || !uid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || uid.contains("..")
        || uid == "."
    {
        return Err(format!("非法账号标识: {}", &uid.chars().take(24).collect::<String>()));
    }
    Ok(())
}

pub fn now_iso() -> String {
    // B1（审查 2026-10-13）：补时区偏移（+08:00）——此前输出的本地裸串无偏移，
    // DateTime::parse_from_rfc3339 解析恒失败，消费端 credits_fetched_at 恒 None，
    // reserve 过滤与 24h 陈旧判定整体失效（fail-open）。带偏移后 rfc3339 直接可解析；
    // 存量裸串由 parse_ts_loose 二级兜底覆盖。
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

pub fn now_ts() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 宽容时间戳解析 → Unix 秒（B1 修复公共入口）。
/// 兼容：RFC3339（必须带偏移 Z / ±HH:MM）、本地裸串（空格或 'T' 分隔、无偏移，
/// 假定东八区——历史 now_ts()/now_iso() 产出形态）、数字字符串时间戳。
/// 解析失败返回 None。消费 credits_fetched_at / updated_at 等快照时间戳统一走此函数，
/// 禁止裸用 parse_from_rfc3339（生产端历史数据无偏移会恒解析失败）。
pub fn parse_ts_loose(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // 纯数字：按时间戳秒/毫秒解释（毫秒 ≥1e12）
    if s.chars().all(|c| c.is_ascii_digit()) {
        let n: f64 = s.parse().ok()?;
        return if n >= 1e12 {
            Some((n / 1000.0) as i64)
        } else {
            Some(n as i64)
        };
    }
    let s = s.replace('Z', "+00:00").replace('/', "-");
    use chrono::TimeZone;
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&s) {
        return Some(d.timestamp());
    }
    let cn = chrono::FixedOffset::east_opt(8 * 3600)?;
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(&s, fmt) {
            return cn.from_local_datetime(&d).single().map(|dt| dt.timestamp());
        }
    }
    None
}

pub fn today_prefix() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// 按保留天数清理日志文件（proxy / checkin / switcher / app）。
/// 仅丢弃带 `[YYYY-MM-DD` 前缀且日期早于 cutoff 的行；无日期前缀的行（如部分外部脚本输出）一律保留。
/// 任何错误静默忽略——日志清理失败不应影响主流程。
pub fn trim_logs(data_dir: &Path, retention_days: u64) {
    if retention_days == 0 {
        return;
    }
    let cutoff = chrono::Local::now().date_naive() - chrono::Duration::days(retention_days as i64);
    let logs_dir = data_dir.join("logs");
    for name in ["proxy.log", "checkin.log", "switcher.log", "app.log"] {
        let p = logs_dir.join(name);
        let content = match fs::read(&p) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
            Err(_) => continue,
        };
        let mut kept: Vec<&str> = Vec::new();
        for line in content.lines() {
            let date_part = line.strip_prefix('[').and_then(|s| s.get(..10));
            let drop = if let Some(d) = date_part {
                chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
                    .map(|parsed| parsed < cutoff)
                    .unwrap_or(false)
            } else {
                false
            };
            if !drop {
                kept.push(line);
            }
        }
        let new_content = kept.join("\n");
        if new_content != content {
            let _ = fs::write(&p, new_content);
        }
    }
}

/// app.log 大小轮转阈值（10MB）：超过即重命名为 app.log.old（覆盖旧档）。
/// trim_logs 仅启动期按保留天数清理，长驻进程需靠此防止热路径日志无限增长
const APP_LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// 追加一行到 data_dir/logs/app.log，用于托盘/通知等关键路径排查。
/// 超过 APP_LOG_ROTATE_BYTES 时先轮转为 app.log.old 再追加。
pub fn app_log(data_dir: &Path, msg: &str) {
    let log_path = data_dir.join("logs").join("app.log");
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > APP_LOG_ROTATE_BYTES {
            let old = data_dir.join("logs").join("app.log.old");
            let _ = fs::rename(&log_path, &old);
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        // 先整行格式化再一次 write_all：writeln! 对多片段格式串会拆成多次
        // write 系统调用，多线程/多进程并发追加时行中交错（2026-10-04 实测
        // 出现两行前缀互相嵌入的串行错乱行）；单次 write_all 同行不拆分
        let line = format!("[{}] {}\n", now_ts(), msg);
        let _ = f.write_all(line.as_bytes());
    }
}

/// 去重集上限（2026-12 审查修复，长驻进程防内存单调涨）：key 含动态变量
///（serde 行号/DB 错误文本）会绕过按 key 去重、逐条新变体无限新增；集满后
/// 未见过的新 key 一并静默跳过——防逐请求刷屏 + 省文件 IO 本意不变，进程
/// 重启自然重置
const APP_LOG_ONCE_MAX_SEEN: usize = 1024;

/// 去重判定共享实现（W5 修复抽出）：同一 key 进程内只应落盘一次。
/// 锁内只做集合判定/插入，调用方把文件 IO 放在返回之后（锁已释放）。
/// mac 合并注：保留本分支 3 参（dir, key, msg）签名（docs.rs×4、api_server.rs、
/// oauth.rs 等既有调用面），上游 2 参按消息去重版本调用点已适配补稳定 key；
/// 本助手泛化为按 key 判定，app_log_default_once 沿用按消息去重语义。
fn log_once_should_emit(key: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
    guard.len() < APP_LOG_ONCE_MAX_SEEN && guard.insert(key.to_string())
}

/// 进程级一次留痕（第六轮审查修复）：同 key 只落第一条日志。损坏行留痕类
/// 日志挂在热读取通道上（accounts_load 被几乎所有命令调用、池 checked 读取
/// 被调度器每 tick 调用），行存续期间每次读取都会触发——不去重会随 10MB
/// 轮转把真正需要的排查日志挤掉。重启后重置：修复后重新验证时首条必现。
/// 2026-12 上游加固并入：去重集上限 + 锁内只做集合判定、文件 IO 移出锁外。
pub fn app_log_once(data_dir: &Path, key: &str, msg: &str) {
    if !log_once_should_emit(key) {
        return;
    }
    app_log(data_dir, msg);
}

/// app_log_once 的默认目录变体（W5 修复）：无 state.data_dir 的纯函数路径
///（如网关 payload 改写观测）也可用 once 语义防逐请求刷屏
pub fn app_log_default_once(msg: &str) {
    if log_once_should_emit(msg) {
        app_log_default(msg);
    }
}

// ── 上游异常响应详情落盘（2026-12-24 需求：外部请求 API 响应非正确处理
// 返回时，输出返回的详细信息日志）────────────────────────────────────────────

/// 响应体落日志的截断上限（字符数）：排障保真与日志体积的平衡点——
/// app.log 有 10MB 轮转兜底（APP_LOG_ROTATE_BYTES），2000 字符足够容纳
/// 典型 WAF 拦截页 / OAuth 错误信封全文
const UPSTREAM_BODY_LOG_MAX_CHARS: usize = 2000;

/// 上游响应体日志净化：掩去可能回显的敏感串（JWT / ≥32 位 hex / ≥64 位
/// opaque token / 敏感键（token/secret/password/auth/credential/key 系）后
/// 跟随串）→ 控制字符剔除 + 空白压缩单行（app_log 单行格式红线）→ 截断。
/// 逐 token-run 扫描而非正则：不引入 regex 依赖；run = 连续的
/// base64url/hex/JWT 常见字符（字母数字 + . _ - + / ~ =），标点原样保留。
/// 键名-跟随串相邻关系跨标点（`":"`）保持：只在遇到另一个非掩码 run 时重置。
pub fn sanitize_upstream_body_for_log(body: &str) -> String {
    let is_run_char = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '/' | '~' | '=')
    };
    let mut out = String::with_capacity(body.len().min(8192));
    let mut prev_token_key = false;
    // M 审查修复（2026-12-24）：键值两路敏感键判定统一为同一谓词——此前
    // `key=value` 同 run 分支含 secret/password/passwd，而键名-跟随串分支
    // （prev_token_key）只认 bearer/token/key，`"password":"…"` 等键值异
    // run 形态的值部（16–63 字符、非 hex 非 JWT）两路都不命中，原样落日志。
    // B 审查修复 M1（2026-12-24）：补 auth/credential 子串——
    // `"authorization":"<16–63 opaque>"`、`"credentials":"…"` 形态此前两路
    // 都不命中（非 hex 非 JWT、不足 64 位），凭证原样落日志
    let is_sensitive_key = |key: &str| {
        key.contains("token")
            || key.contains("secret")
            || key.contains("password")
            || key.contains("passwd")
            || key.contains("bearer")
            || key.contains("auth")
            || key.contains("credential")
            || key.contains("api_key")
            || key.contains("apikey")
            || key.ends_with("key")
    };
    let mut last_ws = false; // 连续空白压缩为单空格
    let mut iter = body.chars().peekable();
    while let Some(&c) = iter.peek() {
        if is_run_char(c) {
            let mut run = String::new();
            while let Some(&nc) = iter.peek() {
                if is_run_char(nc) {
                    run.push(nc);
                    iter.next();
                } else {
                    break;
                }
            }
            let lc = run.to_ascii_lowercase();
            // T2 修复（2026-12-24 审查）：`token=value` 查询串形态——`=` 是
            // run 字符，`token=abcd…` 整体构成一个 run，既有分支对同 run 内
            // 的值全部漏掩。键部（首个 `=` 之前）含 token/secret/password/
            // passwd/bearer/api_key/apikey 字样或以 key 结尾时，掩去 `=` 之
            // 后的值部（JWT 前缀判断在前不受影响）
            let eq_masked = match run.find('=') {
                Some(eq) => {
                    let key = run[..eq].to_ascii_lowercase();
                    if is_sensitive_key(&key) {
                        Some(format!("{}<token>", &run[..=eq]))
                    } else {
                        None
                    }
                }
                None => None,
            };
            // JWT 头固定以字面 "eyJ"（{"alg 的 base64）开头——对原始 run 判断，
            // 不能用 to_ascii_lowercase 后的 lc（'J'→'j' 使前缀永不命中）
            let masked: Option<String> = if run.starts_with("eyJ") && run.matches('.').count() >= 2
            {
                Some("<jwt>".to_string())
            } else if let Some(m) = eq_masked {
                Some(m)
            } else if run.len() >= 32 && run.chars().all(|c| c.is_ascii_hexdigit()) {
                Some("<hex>".to_string())
            } else if run.len() >= 64 {
                // 长 opaque 串（base64 access token 等）；URL 查询参数被掩属
                // 可接受代价（URL 路径含标点 `:/` 会拆成短 run 不受影响）
                Some("<token>".to_string())
            } else if prev_token_key
                && (!run.chars().all(|c| c.is_ascii_digit()) || run.len() > 6)
            {
                // B 审查修复 L1 + 二轮审查修复 M2（2026-12-24）：键后跟随串不再设
                // 16 字符下限——与 eq 同 run 分支（键命中即全掩，不限长度）口径统一，
                // 短 token 也掩；纯数字 run 豁免仅限 ≤6 位（total_tokens/max_tokens
                // 等用量字段保真），>6 位纯数字串仍掩——16 位纯数字 access_token 是
                // 现实凭证形态，不得经豁免漏掩
                Some("<token>".to_string())
            } else {
                None
            };
            prev_token_key = masked.is_none() && is_sensitive_key(&lc);
            out.push_str(&masked.unwrap_or(run));
            last_ws = false;
        } else {
            iter.next();
            if c.is_whitespace() {
                if !last_ws {
                    out.push(' ');
                    last_ws = true;
                }
            } else if c.is_control() {
                continue; // 其余控制字符剔除，防破坏单行格式
            } else {
                out.push(c);
                last_ws = false;
            }
        }
    }
    let char_count = out.chars().count();
    if char_count <= UPSTREAM_BODY_LOG_MAX_CHARS {
        return out;
    }
    let cut = out
        .char_indices()
        .nth(UPSTREAM_BODY_LOG_MAX_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(out.len());
    // 截断长度取自净化后文本（char_count 按字符计），文案如实标注——
    // 「原始」会误导排障对上游体积的判断
    format!("{}…(净化后 {} 字符已截断)", &out[..cut], char_count)
}

/// 上游 API 异常响应详情落 logs/app.log（供各外部请求收口在非 2xx / 响应形态
/// 异常时调用）。tag 建议含链路名与 URL（URL 不含凭证——token 全在请求头）。
/// data_dir 恒为 APPDATA 下固定目录（state.rs 单源，无自定义数据目录），故
/// 直接走 app_log_default。
pub fn log_upstream_response_detail(tag: &str, status: u16, body: &str) {
    let msg = format!(
        "上游异常响应[{tag}] HTTP {status}: {}",
        sanitize_upstream_body_for_log(body)
    );
    app_log_default(&msg);
}

// ── F-49：响应宽容解析（信封解包 + 递归键查找）────────────────────────────
// 官方接口字段可能被 data/result/resp/response 等包裹键任意一层包裹
// （参考 oss-ecosystem-research.md §5.5 dig() 规范），解析层统一采用以抗字段变动。
// 语义：对 keys 逐个尝试；每个键先在当前层查找，未命中则沿包裹键逐层下钻
//（数组元素同层展开），限深 8 层防止病态响应拖垮解析。

// "auth"/"account"：CodeBuddy 桌面端 auth 文件为嵌套结构（token/到期在 .auth.*，
// 账号信息在 .account.*，实测 2026-09 结构 {account, accounts, allAccounts, auth}），
// 追加这两个包裹键后 dig() 为原 workbuddy 本地实现的超集，语义安全。
const ENVELOPE_KEYS: [&str; 7] = ["data", "result", "resp", "response", "info", "auth", "account"];
const DIG_MAX_DEPTH: usize = 8;

/// 在 `v` 中按顺序查找 keys 中的任一键，返回第一个命中值。
/// **语义红线**：keys 是「同义键名候选」（任一命中即可），不是路径。
/// 需要固定嵌套层级取值时用 [`path`]，否则只会返回第一个命中的**容器对象**
/// （如 `dig(&body, &["ResponseMetadata", "Error", "Code"])` 命中的是
/// `ResponseMetadata` 对象本身，「信封错误码」判定会恒不成立）。
pub fn dig<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<&'a serde_json::Value> {
    keys.iter().find_map(|k| dig_key(v, k, 0))
}

/// 严格路径取值：按 `keys` 逐段下钻（不做全树搜索、不沿包裹键跳层），
/// 任一段缺失即返回 None。用于「确有固定嵌套层级」的字段
/// （如火山信封 `ResponseMetadata.Error.Code`）。
pub fn path<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<&'a serde_json::Value> {
    let mut cur = v;
    for k in keys {
        cur = cur.get(*k)?;
    }
    Some(cur)
}

fn dig_key<'a>(v: &'a serde_json::Value, key: &str, depth: usize) -> Option<&'a serde_json::Value> {
    if depth > DIG_MAX_DEPTH {
        return None;
    }
    match v {
        serde_json::Value::Object(map) => {
            if let Some(hit) = map.get(key) {
                return Some(hit);
            }
            // 沿信封包裹键下钻
            ENVELOPE_KEYS
                .iter()
                .find_map(|wk| map.get(*wk).and_then(|child| dig_key(child, key, depth + 1)))
        }
        // 列表包裹：同层展开各元素查找
        serde_json::Value::Array(arr) => arr
            .iter()
            .find_map(|item| dig_key(item, key, depth + 1)),
        _ => None,
    }
}

/// 生成并行测试专用的唯一临时目录（仅测试可用）：`<temp>/<tag>_<pid>_<自增序号>`。
///
/// 唯一性必须用进程内原子计数器保证，不依赖系统时钟——macOS 实时时钟粒度约
/// 1µs，cargo 并行测试在同一微秒窗口内各自建 fixture 时会得到同名目录（同
/// pid），共享同一 SQLite 后 kv 种子互相覆盖，偶发断言失败（CI 实录：
/// unified_catalog t02 读到 t03 的种子 → len 3≠1）。
#[cfg(test)]
pub fn test_temp_dir(tag: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "{tag}_{}_{}",
        std::process::id(),
        n
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 账号 id / 快照槽位白名单（`-` `_` `.`）：
    /// `.bak`/`.bak2` 为快照轮转槽位合法形态（此前误拒导致快照无法删除）
    #[test]
    fn uid_safe_allows_snapshot_bak_suffix() {
        assert!(ensure_uid_safe("qd-443681d83879").is_ok());
        assert!(ensure_uid_safe("qd-443681d83879.bak").is_ok());
        assert!(ensure_uid_safe("qd-443681d83879.bak2").is_ok());
    }

    /// 路径穿越/分隔符/空串/裸点仍一律拒绝（`..` 防目录逃逸；裸 `.` join 后退化
    /// 为目录本身，防 profile_delete 类整目录删除误清快照根）
    #[test]
    fn uid_safe_rejects_traversal_and_separators() {
        assert!(ensure_uid_safe("").is_err());
        assert!(ensure_uid_safe("..").is_err());
        assert!(ensure_uid_safe(".").is_err());
        assert!(ensure_uid_safe("a..b").is_err());
        assert!(ensure_uid_safe("a/b").is_err());
        assert!(ensure_uid_safe(r"a\b").is_err());
        assert!(ensure_uid_safe("qd-443681d83879.bak/../../etc").is_err());
    }

    /// B1 回归：生产端时间串必须能被 parse_ts_loose 解析出时间戳——
    /// rfc3339-only 消费端对无偏移裸串恒 Err 导致 credits_fetched_at 恒 None，
    /// reserve 过滤 fail-open（issue #91 结构性失效根因）
    #[test]
    fn parse_ts_loose_parses_produced_formats() {
        use chrono::TimeZone;
        // now_iso() 产出串（含偏移）
        let iso = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string();
        assert!(parse_ts_loose(&iso).is_some());
        // 历史 now_iso() 裸串（无偏移）
        let bare_iso = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        assert!(parse_ts_loose(&bare_iso).is_some());
        // 历史 now_ts() 空格分隔裸串
        assert!(parse_ts_loose(&now_ts()).is_some());
        // RFC3339 标准形态与 Unix 秒/毫秒（2026-10-13T00:00:00Z = 1791849600）
        assert_eq!(parse_ts_loose("2026-10-13T00:00:00Z"), Some(1791849600));
        assert_eq!(parse_ts_loose("1791849600"), Some(1791849600));
        assert_eq!(parse_ts_loose("1791849600000"), Some(1791849600));
        // 东八区裸串：2026-10-13 08:00:00 +08:00 = 2026-10-13T00:00:00Z
        let cn = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let expect = cn.from_local_datetime(
            &chrono::NaiveDateTime::parse_from_str("2026-10-13 08:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
        ).single().unwrap().timestamp();
        assert_eq!(parse_ts_loose("2026-10-13 08:00:00"), Some(expect));
        // 非法输入
        assert_eq!(parse_ts_loose(""), None);
        assert_eq!(parse_ts_loose("not-a-date"), None);
    }

    /// 上游响应体日志净化（2026-12-24 需求）：JWT/长 hex/opaque token 掩码、
    /// bearer·token 键后跟随串掩码，普通文本与 URL 保真
    #[test]
    fn sanitize_upstream_body_masks_sensitive_runs() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig-part";
        let s = sanitize_upstream_body_for_log(&format!(
            "{{\"authorization\":\"Bearer {jwt}\",\"id\":\"{}\",\"short\":\"keep-me\"}}",
            "a".repeat(64)
        ));
        assert!(!s.contains("eyJhbGciOiJIUzI1NiJ9"), "JWT 须掩码: {s}");
        assert!(s.contains("<jwt>"), "JWT 掩码标记: {s}");
        assert!(!s.contains(&"a".repeat(64)), "长 hex 须掩码: {s}");
        assert!(s.contains("<hex>"), "hex 掩码标记: {s}");
        assert!(s.contains("keep-me"), "短值须保留: {s}");
        // token 键后跟随串（opaque，非 hex 非 JWT）掩码
        let s2 = sanitize_upstream_body_for_log("\"accessToken\":\"AbCdEf1234567890123456\"");
        assert!(s2.contains("<token>") && !s2.contains("AbCdEf1234567890123456"));
        // T2 修复：`token=value` 查询串形态（`=` 是 run 字符，键值同 run）
        let s3 = sanitize_upstream_body_for_log(
            "https://x.example/callback?token=abcd1234abcd1234&x=1",
        );
        assert!(
            s3.contains("token=<token>") && !s3.contains("abcd1234abcd1234"),
            "查询串 token 值须掩码: {s3}"
        );
        let s4 = sanitize_upstream_body_for_log("api_key=0123456789abcdef&q=hello");
        assert!(
            s4.contains("api_key=<token>") && !s4.contains("0123456789abcdef"),
            "api_key 查询串值须掩码: {s4}"
        );
        // M 审查修复（2026-12-24）：键值异 run 形态的 password/secret 值与 token
        // 同一敏感键谓词（此前 prev_token_key 不认这两个键名，值部原样落日志）
        let s5 = sanitize_upstream_body_for_log("\"password\":\"AbCdEf1234567890123456\"");
        assert!(
            s5.contains("<token>") && !s5.contains("AbCdEf1234567890123456"),
            "password 键后跟随串须掩码: {s5}"
        );
        let s6 = sanitize_upstream_body_for_log("\"secret\":\"ShortOpaque123456\"");
        assert!(
            s6.contains("<token>") && !s6.contains("ShortOpaque123456"),
            "secret 键后跟随串须掩码: {s6}"
        );
        // B 审查修复 M1（2026-12-24）：auth/credential 键名两路命中——
        // `"authorization":"<16–63 opaque>"` / `"credentials":"…"` 形态此前
        // 非 hex 非 JWT、不足 64 位，两路都不命中原样落日志
        let s7 = sanitize_upstream_body_for_log("\"authorization\":\"OpqTok1234567890abcdef\"");
        assert!(
            s7.contains("<token>") && !s7.contains("OpqTok1234567890abcdef"),
            "authorization 键后跟随串须掩码: {s7}"
        );
        let s8 = sanitize_upstream_body_for_log("\"credentials\":\"ShortOpaque123456\"");
        assert!(
            s8.contains("<token>") && !s8.contains("ShortOpaque123456"),
            "credentials 键后跟随串须掩码: {s8}"
        );
        // B 审查修复 L1（2026-12-24）：键后跟随串不再设 16 字符下限（短 token
        // 也掩）；纯数字 run 豁免（total_tokens 等用量字段保真）
        let s9 = sanitize_upstream_body_for_log("\"api_token\":\"ab12cd34\"");
        assert!(
            s9.contains("<token>") && !s9.contains("ab12cd34"),
            "短 token 跟随串须掩码: {s9}"
        );
        let s10 = sanitize_upstream_body_for_log("\"total_tokens\": 4096");
        assert!(s10.contains("4096"), "纯数字用量值须保留: {s10}");
        // 二轮审查修复 M2（2026-12-24）：数字豁免收窄为 ≤6 位——16 位纯数字
        // access_token 是现实凭证形态，不得经豁免漏掩
        let s11 = sanitize_upstream_body_for_log("\"access_token\":\"1234567890123456\"");
        assert!(
            s11.contains("<token>") && !s11.contains("1234567890123456"),
            "纯数字短凭证须掩码: {s11}"
        );
        // 普通 URL/域名/错误文本不受影响
        let keep = sanitize_upstream_body_for_log(
            "gateway.qoder.com.cn/algo/api/v2/model/list 403 Signature invalid",
        );
        assert!(keep.contains("gateway.qoder.com.cn/algo/api/v2/model/list"));
        assert!(keep.contains("Signature invalid"));
    }

    /// 净化的单行化与截断：控制字符剔除、空白压缩、超长截断带原始长度标记
    #[test]
    fn sanitize_upstream_body_collapses_and_truncates() {
        let s = sanitize_upstream_body_for_log("<html>\r\n  <body>Blocked\x01</body>\n</html>");
        assert!(!s.contains('\n') && !s.contains('\r') && !s.contains('\x01'));
        assert!(s.contains("<html> <body>Blocked</body> </html>"));
        // 长 run 会被掩码，截断测试用短 run 文本
        let long = "word ".repeat(600);
        let t = sanitize_upstream_body_for_log(&long);
        assert!(t.chars().count() < 3000, "须截断: {}", t.chars().count());
        assert!(t.contains("已截断"));
    }

    /// 定级回归（2026-10-06）：`path` 逐段严格下钻，`dig` 是「候选键名」全树查找。
    /// 路径式误用 dig 只会命中第一个键所在的容器对象（字符串化得空串）——
    /// 火山信封判定曾因此整段失效，此处以单测锁定两者语义差异。
    #[test]
    fn path_walks_literally_while_dig_searches_candidate_keys() {
        let v = serde_json::json!({
            "ResponseMetadata": {"Error": {"Code": "20101", "Message": "refresh token is invalid"}}
        });
        assert_eq!(
            path(&v, &["ResponseMetadata", "Error", "Code"]).and_then(|x| x.as_str()),
            Some("20101")
        );
        // dig 命中 ResponseMetadata 对象本身 → as_str() 为 None（非字符串）
        assert!(dig(&v, &["ResponseMetadata", "Error", "Code"]).and_then(|x| x.as_str()).is_none());
        assert!(dig(&v, &["ResponseMetadata"]).map(|x| x.is_object()).unwrap_or(false));
        // 路径首段不存在时不沿包裹键跳层（严格语义）
        assert!(path(&v, &["Error", "Code"]).is_none());
        // 数字 code 经 path 取值同样可用
        let n = serde_json::json!({"ResponseMetadata": {"Error": {"Code": 20403}}});
        assert_eq!(
            path(&n, &["ResponseMetadata", "Error", "Code"]).and_then(|x| x.as_i64()),
            Some(20403)
        );
    }
}

// （read_json_cached 随 SQLite 化 P3 迁入 store 后删除，缓存契约测试一并移除）
