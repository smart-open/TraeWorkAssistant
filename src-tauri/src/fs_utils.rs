//! 文件读写工具：原子替换 + 容错加载 + 时间辅助。
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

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
/// state.rs 同源规则（%APPDATA%\AIWorkAssistant）定位数据目录；解析失败静默
/// 放弃（日志失败不影响读取主流程）。
/// 审查修复：改为公开，供无 data_dir 上下文的一次性降级观测
/// （如 Qoder 原生风控身份解析失败时落 app.log）。
pub fn app_log_default(msg: &str) {
    if let Ok(appdata) = std::env::var("APPDATA") {
        app_log(&PathBuf::from(appdata).join(crate::state::DATA_DIR_NAME), msg);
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

/// 去重集上限（2026-12 审查修复，长驻进程防内存单调涨）：消息含动态变量
///（serde 行号/DB 错误文本）会绕过按消息去重、逐条新变体无限新增；集满后
/// 未见过的新消息一并静默跳过——防逐请求刷屏 + 省文件 IO 本意不变，进程
/// 重启自然重置
const APP_LOG_ONCE_MAX_SEEN: usize = 1024;

/// 同一消息进程内只落一次日志（vault::log_once 已并入此实现、共享同一去重集，
/// docker 批审查修复）：供每请求热路径（config_cache 重载失败、org_index 读库
/// 失败）使用——「不缓存失败结果」语义下持续故障会逐请求刷屏 + 文件 IO；仅
/// 首条落盘，恢复后再次故障（进程重启或消息含变化变量）重新可见
/// 去重判定共享实现（W5 修复抽出）：同一消息进程内只应落盘一次。
/// 锁内只做集合判定/插入，调用方把文件 IO 放在返回之后（锁已释放）
fn log_once_should_emit(msg: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
    guard.len() < APP_LOG_ONCE_MAX_SEEN && guard.insert(msg.to_string())
}

pub fn app_log_once(data_dir: &Path, msg: &str) {
    if log_once_should_emit(msg) {
        app_log(data_dir, msg);
    }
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
/// opaque token / bearer·token 键后跟随串）→ 控制字符剔除 + 空白压缩单行
///（app_log 单行格式红线）→ 截断。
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
    // run 形态的值部（16–63 字符、非 hex 非 JWT）两路都不命中，原样落日志
    let is_sensitive_key = |key: &str| {
        key.contains("token")
            || key.contains("secret")
            || key.contains("password")
            || key.contains("passwd")
            || key.contains("bearer")
            // 审查修复（docker sec 批）：谓词面补缺口——authorization/session/cookie/
            // sid_guard/ttwid/accesskey 等凭证形态键名此前原样落日志
            || key.contains("auth")
            || key.contains("credential")
            || key.contains("session")
            || key.contains("cookie")
            || key.contains("sid_guard")
            || key.contains("ttwid")
            // contains 口径（审查修复：starts_with 漏掩 x-accesskey-id 等带前缀形态，
            // 与其余谓词统一）
            || key.contains("accesskey")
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
            } else if run.starts_with("sk-") && run.len() >= 16 {
                // 审查修复（docker sec 批）：sk- 裸串（OpenAI 风格密钥）即使不满足
                // 64 字符 opaque 下限也掩码（sk- + 40+ 字符 run 常见形态）
                Some("<token>".to_string())
            } else if prev_token_key
                && (run.chars().any(|c| c.is_ascii_digit()) || run.len() >= 16)
                && !(run.chars().all(|c| c.is_ascii_digit()) && run.len() <= 6)
            {
                // 审查修复（docker sec 批）：取消 16 字符绝对下限——真实短 token
                // 几乎必含数字（shorttok123 等），含数字即掩；纯字母 ≥16 的长
                // opaque 词也掩。纯字母短 run（revoked/rotated/is/not 等自然
                // 语言词）透传：保护 refresh_fail_hint（"token is not active"
                // 会话分类）与 is_revoked_detail（invalid_grant+revoked 换源
                // 自愈判定）的关键词语义不被掩码破坏；纯数字 ≤6 位豁免
                //（total_tokens: 4096 等用量字段保真，
                // access_token: 1234567890123456 含数字掩码）
                Some("<token>".to_string())
            } else {
                None
            };
            // 武装态重置加特判（docker sec 批 s7 实证）："authorization":"Basic
            // <凭证>" 中 scheme 词 basic/bearer 是非掩码短 run，按原逻辑会重置
            // 武装态，紧随的凭证 run 漏掩——scheme 词保持武装态不变
            prev_token_key = if lc == "basic" || lc == "bearer" {
                prev_token_key
            } else {
                masked.is_none() && is_sensitive_key(&lc)
            };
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
        // 普通 URL/域名/错误文本不受影响
        let keep = sanitize_upstream_body_for_log(
            "gateway.qoder.com.cn/algo/api/v2/model/list 403 Signature invalid",
        );
        assert!(keep.contains("gateway.qoder.com.cn/algo/api/v2/model/list"));
        assert!(keep.contains("Signature invalid"));
    }

    /// docker sec 批回归：authorization Basic / sessionid / accessKeyId /
    /// 裸 sk- / 短 token 掩码与用量数字豁免
    #[test]
    fn sanitize_upstream_body_masks_credential_key_forms() {
        // s7："authorization":"Basic <凭证>"——scheme 词 basic 不重置武装态
        //（紧随的凭证 run 掩码），凭证不落日志
        let s7 = sanitize_upstream_body_for_log(
            r#""authorization":"Basic AbCdEf1234567890123456""#,
        );
        assert!(
            s7.contains("<token>") && !s7.contains("AbCdEf1234567890123456"),
            "Basic 凭证须掩码: {s7}"
        );
        // s8：sessionid 键名
        let s8 = sanitize_upstream_body_for_log(r#""sessionid":"opaque-session-value-123""#);
        assert!(
            s8.contains("<token>") && !s8.contains("opaque-session-value-123"),
            "sessionid 值须掩码: {s8}"
        );
        // s9：accessKeyId 前缀键名
        let s9 = sanitize_upstream_body_for_log(r#""accessKeyId":"AKIDEXAMPLE123456""#);
        assert!(
            s9.contains("<token>") && !s9.contains("AKIDEXAMPLE123456"),
            "accessKeyId 值须掩码: {s9}"
        );
        // s10：裸 sk- 串（无键名跟随）也掩码
        let s10 = sanitize_upstream_body_for_log("got sk-AbCdEf1234567890123 in response");
        assert!(
            s10.contains("<token>") && !s10.contains("sk-AbCdEf1234567890123"),
            "裸 sk- 串须掩码: {s10}"
        );
        // 短 token（<16 字符）键后跟随串掩码——含数字即掩（原 16 字符下限漏掩）
        let s11 = sanitize_upstream_body_for_log(r#""token":"shorttok123""#);
        assert!(s11.contains("<token>") && !s11.contains("shorttok123"), "{s11}");
        // 纯数字 ≤6 位豁免：用量字段保真
        let s12 = sanitize_upstream_body_for_log(r#""total_tokens": 4096"#);
        assert!(s12.contains("4096"), "用量数字须保真: {s12}");
        // 审查复核（2026-12-25）：纯字母短 run 透传——保护 refresh_fail_hint
        //（"token is not active" 会话分类）与 is_revoked_detail（invalid_grant
        // + revoked 换源自愈判定）的关键词不被掩码破坏；含数字 run 仍掩
        let s13 = sanitize_upstream_body_for_log(
            r#"{"error":"invalid_grant","error_description":"token is not active (revoked)"}"#,
        );
        assert!(s13.contains("invalid_grant"), "{s13}");
        assert!(s13.contains("revoked") && s13.contains("is not active"), "{s13}");
        // 纯字母 ≥16 的长 opaque 串仍掩（不对自然语言误放行长串）
        let s14 = sanitize_upstream_body_for_log(r#""token":"AbCdEfGhIjKlMnOp""#);
        assert!(s14.contains("<token>") && !s14.contains("AbCdEfGhIjKlMnOp"), "{s14}");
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
