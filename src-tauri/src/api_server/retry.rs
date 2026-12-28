//! 分级重试策略表（T2.2/F-33 v1.2，吸收 antigravity-tools 设计）
//!
//! 错误三态：
//! - `RETRY_SAME`（同 Key 重试：502/503/超时/限频等待窗口）
//! - `SWITCH_KEY`（401/403/429 重试耗尽后 → 刷新换号）
//! - `FATAL`（400 context_too_long 等 → 终止，换号无意义）
//!
//! 本模块为纯函数（无 IO），便于单测；调用方负责 sleep 与换号。

/// 重试决策
#[derive(Debug, Clone, PartialEq)]
pub enum RetryAction {
    /// 同账号重试，等待 delay_ms 后再试
    RetrySame { delay_ms: u64 },
    /// 换号（含刷新凭证重试一次）
    SwitchKey,
    /// 终止：把错误透传给客户端
    Fatal,
}

/// 判定错误体是否为上游偶发签名校验抖动（§3.9 ③ 重试表第 3 行）
pub fn is_thinking_signature_error(body: &str) -> bool {
    body.contains("thinking.signature")
}

/// 11128 渠道风控识别（issue #57）：上游判定「非授权渠道调用」全量拦截。
/// 以报文关键词匹配（不裸匹配数字 11128，避免与 token 里的数字误撞）。
/// 该拦截按请求指纹判定、与账号/模型无关，正确处置是「强制指纹清洗后
/// 同号重试一次」（retry_plan 不感知清洗状态，升级逻辑在调用方）
pub fn is_illegal_channel_error(body: &str) -> bool {
    body.contains("Illegal API invocation")
        || body.contains("unapproved channel")
        || contains_code_value(body, "11128")
}

/// 11140 账号级风控识别（issue #136 反馈）：上游判定「账号存在异常行为，
/// 已被限制使用」，账号整体被限制、需申诉恢复。与 11128 渠道级（按请求
/// 指纹、与账号无关、换号无意义）相反——11140 换号有意义，受限账号由
/// classify → Forbidden 禁用（内存态，无手动启用入口——申诉处理后重启
/// 应用或重新登录账号即随池快照重建恢复调度）。
/// 中文关键词 + code 数字边界匹配（报文可能只带关键词或只带 code）
pub fn is_account_restricted_error(body: &str) -> bool {
    body.contains("账号存在异常")
        || body.contains("已被限制使用")
        || contains_code_value(body, "11140")
}

/// 传输层连接重置识别（issue #212）：上游（或中间链路）在读取响应状态行阶段
/// 强制关闭连接（Windows `os error 10054`）。与账号质量无关——正确处置是
/// 同号退避重试（重试本身会丢弃池内 stale 连接新建连接），而非按 502 既有
/// 口径「试一次就换号」把传输故障误归账号维度轮换。
/// Windows 中文 locale 的 io::Error 文本是「远程主机强迫关闭了一个现有的连接」，
/// 须与英文 `connection reset` 关键词一并命中
pub fn is_transport_reset_error(body: &str) -> bool {
    let m = body.to_ascii_lowercase();
    // 中文关键词不受 lowercase 影响，原文补充匹配
    body.contains("远程主机强迫关闭")
        || m.contains("os error 10054")
        || m.contains("forcibly closed")
        || m.contains("connection reset")
}

/// 本地网络/传输层故障（DNS 解析失败 / TLS 握手失败 / 连接超时）：
/// 由本机网络或代理抖动引起，与 Trae 账号质量无关。按 `Server` 冷却账号会把
/// 唯一健康账号误熔断 30 分钟，网络恢复后仍持续 503。
/// 正确处理：同号短退避重试后 Fatal 透传，不冷却、不换号。
pub fn is_local_transport_error(body: &str) -> bool {
    body.contains("DNS解析失败")
        || body.contains("TLS证书验证失败")
        || body.contains("连接超时（")
}

/// Trae 上游「access_rejected」（issue #277 评论，2026-12-24）：HTTP 403 +
/// JSON 报文 `{"code":4011,"message":"access_rejected [U002]"}` = Trae 上游
/// 端点/通道策略级拒绝（同批账号直连 create_agent_task 正常），与账号质量
/// 无关——正确处置是 Fatal 快速失败（不冷却、不换号、透传上游错误体），
/// 恰与 11140 账号级风控（换号有意义）相反。
/// **仅限 Trae 池路径调用**：retry_plan 是 wb/qoder/codearts/trae 四池共享
/// 纯函数，Trae 专属短语不得挪进共享判定——判定在 routes.rs 两处 Trae
/// retry_plan 调用点前置改判 Fatal + classify_trae_error 门控，共享口径不动
pub fn is_access_rejected_error(body: &str) -> bool {
    // 按报告的 message 原文短语匹配，大小写不敏感；to_ascii_lowercase 仅
    // ASCII，无多字节 panic 面
    body.to_ascii_lowercase().contains("access_rejected")
}

/// 上游瞬态重试类业务码识别（issue #212/#151）：4054「模型请求失败，请稍后
/// 重试」为模型侧瞬态过载（语义等同 5xx），既不该按 400 → Fatal 透传终止，
/// 也不该按未知 4xx → Client 误冷却 10 分钟。数字边界匹配复用
/// contains_code_value，防 40540 等更长数字误撞；「请稍后重试」短语兜底
/// 报文不带 code 的形态
pub fn is_retry_later_error(body: &str) -> bool {
    // 短语兜底须双词同现：单独「请稍后重试」会误撞复合文案（积分不足/
    // context_too_long 等附带「请稍后重试」），完整报文语义才识别
    contains_code_value(body, "4054")
        || (body.contains("模型请求失败") && body.contains("请稍后重试"))
}

/// `"code": <code>` 宽松匹配：容忍键/冒号/值之间的序列化空白差异
/// （Go encoding/json 紧凑无空格，但报文可能经中间层重序列化）；
/// 数字值须带数字边界（`111280`/`111289` 不误撞），键名引号边界天然排除
/// `some_code` 等字段名；字符串值形态（`"code":"11128"`，含冒号后带空格的
/// 重序列化形态）以闭引号边界精确匹配（审查修复：此前仅无空格紧凑形态命中）
pub(crate) fn contains_code_value(body: &str, code: &str) -> bool {
    const KEY: &str = "\"code\"";
    let mut rest = body;
    while let Some(pos) = rest.find(KEY) {
        let after_key = rest[pos + KEY.len()..].trim_start();
        if let Some(after_colon) = after_key.strip_prefix(':') {
            let after_colon = after_colon.trim_start();
            if let Some(tail) = after_colon.strip_prefix(code) {
                if !tail.starts_with(|c: char| c.is_ascii_digit()) {
                    return true;
                }
            }
            // 字符串值形态："code": "<code>"——闭引号即数字边界（"111281" 不误撞）
            if let Some(after_quote) = after_colon.strip_prefix('"') {
                if let Some(tail) = after_quote.strip_prefix(code) {
                    if tail.starts_with('"') {
                        return true;
                    }
                }
            }
        }
        rest = &rest[pos + KEY.len()..];
    }
    false
}

/// 分级重试决策（按 §3.9 ③ 表格逐行实现）
///
/// - `attempt`：同一账号已尝试次数（0 = 第一次失败后决策）
/// - `retry_after`：上游 429 响应的 Retry-After 头（秒）
pub fn retry_plan(status: u16, body: &str, attempt: u32, retry_after: Option<u64>) -> RetryAction {
    // 400 + thinking.signature：固定 200ms 后重试一次（仅一次）
    if status == 400 && is_thinking_signature_error(body) {
        return if attempt == 0 {
            RetryAction::RetrySame { delay_ms: 200 }
        } else {
            RetryAction::Fatal
        };
    }
    // 400 + 积分耗尽（issue #67）：请求本身合法、账号积分已尽 → 换号。
    // 默认 400 → Fatal 会把积分耗尽直接透传终止，池内其余账号积压不用
    if status == 400 && super::is_credit_exhausted_error(body) {
        return RetryAction::SwitchKey;
    }
    // 400 + 11140 账号级风控（issue #136 反馈）：账号被上游限制使用，与 11128
    // 渠道级相反——换号有意义（受限账号由 classify → Forbidden 禁用），
    // Fatal 会把请求卡死在受限账号上每问必败
    if status == 400 && is_account_restricted_error(body) {
        return RetryAction::SwitchKey;
    }
    // 400 + 4054「模型请求失败，请稍后重试」（issue #212/#151）：上游模型侧
    // 瞬态过载，语义等同 5xx——Fatal 透传会把「请稍后重试」类错误直接终止
    // 请求，换号同样有意义（其余账号可能落在健康分片）
    if status == 400 && is_retry_later_error(body) {
        return if attempt == 0 {
            RetryAction::RetrySame { delay_ms: 500 }
        } else {
            RetryAction::SwitchKey
        };
    }
    // 本地网络/传输故障：同号短退避重试 2 次后终止，不进入换号/账号冷却
    if status == 502 && is_local_transport_error(body) {
        return if attempt >= 2 {
            RetryAction::Fatal
        } else {
            RetryAction::RetrySame {
                delay_ms: 500u64 << attempt.min(1),
            }
        };
    }
    match status {
        // 429：优先 Retry-After；缺省线性退避 1/2/3s；耗尽后换号
        429 => {
            if attempt >= 3 {
                return RetryAction::SwitchKey;
            }
            let delay = retry_after
                .filter(|s| *s > 0)
                .map(|s| s.saturating_mul(1000))
                .unwrap_or(1000 * (attempt as u64 + 1));
            RetryAction::RetrySame { delay_ms: delay }
        }
        // 503 / 529：指数退避 10/20/40s（并入模型级渐进退避），耗尽后换号
        503 | 529 => {
            if attempt >= 3 {
                return RetryAction::SwitchKey;
            }
            RetryAction::RetrySame {
                delay_ms: 10_000u64 << attempt.min(2),
            }
        }
        // 502：同 Key 重试 1 次（错误三态 RETRY_SAME）；传输层连接重置
        // （issue #212：os error 10054）与账号无关，同号退避重试 2 次
        // （重试即新建连接，绕开池内 stale 连接），耗尽后换号兜底
        // 11140 事故批审查修复 F1：账号出站代理失败不走同号重试——重试的
        // 还是同一个坏代理（连接 reset 形态更会白打 RetrySame×2），直接换号
        //（分类侧已判 ErrKind::None 不罚号，此处只管尽快转移）
        502 if body.contains(super::wb_upstream::EGRESS_PROXY_FAIL_TAG) => {
            RetryAction::SwitchKey
        }
        502 => {
            if is_transport_reset_error(body) {
                if attempt >= 2 {
                    return RetryAction::SwitchKey;
                }
                return RetryAction::RetrySame {
                    delay_ms: 300u64 << attempt.min(1),
                };
            }
            if attempt == 0 {
                RetryAction::RetrySame { delay_ms: 500 }
            } else {
                RetryAction::SwitchKey
            }
        }
        // 401/403：凭证失效/封禁 → 刷新换号
        401 | 403 => RetryAction::SwitchKey,
        // 400：请求本身问题（context_too_long 等），换号无意义
        400 => RetryAction::Fatal,
        // 其余 5xx：换号试试
        s if s >= 500 => RetryAction::SwitchKey,
        // 其余 4xx：终止
        _ => RetryAction::Fatal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_signature_retries_once_with_200ms() {
        assert_eq!(
            retry_plan(400, "invalid thinking.signature", 0, None),
            RetryAction::RetrySame { delay_ms: 200 }
        );
        assert_eq!(
            retry_plan(400, "invalid thinking.signature", 1, None),
            RetryAction::Fatal
        );
        // 非 400 的 thinking.signature 不走该分支
        assert_eq!(
            retry_plan(500, "thinking.signature", 0, None),
            RetryAction::SwitchKey
        );
    }

    /// 11140 事故批审查修复 F1：出站代理失败 502 直接换号——同号重试的
    /// 还是同一个坏代理，且 connection reset 形态会命中
    /// is_transport_reset_error 白打 RetrySame×2；无标记的正常传输错误
    /// 保留既有 RetrySame→SwitchKey 语义
    #[test]
    fn egress_proxy_fail_switches_key_immediately() {
        let tag = crate::api_server::wb_upstream::EGRESS_PROXY_FAIL_TAG;
        let refused = format!("{tag}（http://127.0.0.1:7890）: connection refused");
        let reset = format!("{tag}（http://127.0.0.1:7890）: connection reset by peer");
        for body in [&refused, &reset] {
            assert_eq!(retry_plan(502, body, 0, None), RetryAction::SwitchKey);
        }
        // 无标记：普通 502 首次同号重试、连接 reset 同号重试 2 次（既有行为）
        assert_eq!(
            retry_plan(502, "传输错误: connection refused", 0, None),
            RetryAction::RetrySame { delay_ms: 500 }
        );
        assert_eq!(
            retry_plan(502, "远程主机强迫关闭", 0, None),
            RetryAction::RetrySame { delay_ms: 300 }
        );
    }

    #[test]
    fn rate_limit_prefers_retry_after_header() {
        assert_eq!(
            retry_plan(429, "rate limited", 0, Some(7)),
            RetryAction::RetrySame { delay_ms: 7000 }
        );
        // 缺省线性退避 1/2/3s
        assert_eq!(
            retry_plan(429, "", 0, None),
            RetryAction::RetrySame { delay_ms: 1000 }
        );
        assert_eq!(
            retry_plan(429, "", 1, None),
            RetryAction::RetrySame { delay_ms: 2000 }
        );
        assert_eq!(
            retry_plan(429, "", 2, None),
            RetryAction::RetrySame { delay_ms: 3000 }
        );
        // 3 次耗尽后换号
        assert_eq!(retry_plan(429, "", 3, None), RetryAction::SwitchKey);
    }

    #[test]
    fn server_errors_backoff_exponentially() {
        assert_eq!(
            retry_plan(503, "", 0, None),
            RetryAction::RetrySame { delay_ms: 10_000 }
        );
        assert_eq!(
            retry_plan(529, "", 1, None),
            RetryAction::RetrySame { delay_ms: 20_000 }
        );
        assert_eq!(
            retry_plan(503, "", 2, None),
            RetryAction::RetrySame { delay_ms: 40_000 }
        );
        assert_eq!(retry_plan(529, "", 3, None), RetryAction::SwitchKey);
    }

    #[test]
    fn bad_gateway_retries_same_once() {
        assert_eq!(
            retry_plan(502, "", 0, None),
            RetryAction::RetrySame { delay_ms: 500 }
        );
        assert_eq!(retry_plan(502, "", 1, None), RetryAction::SwitchKey);
    }

    /// 502 + 传输层连接重置（issue #212）：同号退避重试 2 次（300/600ms）
    /// 后换号兜底——重试本身即新建连接，绕开池内 stale 连接
    #[test]
    fn transport_reset_502_retries_same_twice() {
        // issue #212 原始报文形态（Windows 中文 locale io::Error 文本）
        let body = "传输错误: https://copilot.tencent.com/v2/chat/completions: \
                    Network Error: Error encountered in the status line: \
                    远程主机强迫关闭了一个现有的连接。 (os error 10054)";
        assert_eq!(
            retry_plan(502, body, 0, None),
            RetryAction::RetrySame { delay_ms: 300 }
        );
        assert_eq!(
            retry_plan(502, body, 1, None),
            RetryAction::RetrySame { delay_ms: 600 }
        );
        assert_eq!(retry_plan(502, body, 2, None), RetryAction::SwitchKey);
        // 英文 locale 形态与裸 code 形态均命中
        assert_eq!(
            retry_plan(502, "connection reset by peer", 0, None),
            RetryAction::RetrySame { delay_ms: 300 }
        );
        assert_eq!(
            retry_plan(502, "os error 10054", 1, None),
            RetryAction::RetrySame { delay_ms: 600 }
        );
        // 非 502 状态不受影响
        assert_eq!(retry_plan(500, body, 0, None), RetryAction::SwitchKey);
    }

    /// 400 + 4054「模型请求失败，请稍后重试」（issue #212/#151）：瞬态重试类，
    /// 同号重试 1 次后换号，不得按 400 → Fatal 透传终止
    #[test]
    fn retry_later_4054_not_fatal() {
        // code 形态（紧凑与空白两种序列化均命中）与纯文案形态
        let bodies = [
            r#"{"error":{"code":4054,"msg":"模型请求失败，请稍后重试。"}}"#,
            r#"{"error":{"code": 4054 }}"#,
            "模型请求失败，请稍后重试。",
        ];
        for b in bodies {
            assert_eq!(
                retry_plan(400, b, 0, None),
                RetryAction::RetrySame { delay_ms: 500 },
                "应同号重试: {b}"
            );
            assert_eq!(retry_plan(400, b, 1, None), RetryAction::SwitchKey);
        }
        // 数字边界：更长数字不误撞（40540 归 400 → Fatal 既有口径）
        assert!(!is_retry_later_error(r#"{"code":40540}"#));
        assert_eq!(
            retry_plan(400, r#"{"code":40540}"#, 0, None),
            RetryAction::Fatal
        );
        // 非 400 状态不受影响（500 维持 SwitchKey 既有口径）
        assert_eq!(
            retry_plan(500, r#"{"code":4054}"#, 0, None),
            RetryAction::SwitchKey
        );
        // 复合文案不误撞：其他错误附带「请稍后重试」不命中双词兜底
        assert!(!is_retry_later_error("context_too_long，请稍后重试"));
        assert!(!is_retry_later_error("积分不足，请稍后重试"));
    }

    #[test]
    fn auth_errors_switch_and_bad_request_is_fatal() {
        assert_eq!(retry_plan(401, "", 0, None), RetryAction::SwitchKey);
        assert_eq!(retry_plan(403, "", 0, None), RetryAction::SwitchKey);
        assert_eq!(retry_plan(400, "context_too_long", 0, None), RetryAction::Fatal);
        assert_eq!(retry_plan(404, "", 0, None), RetryAction::Fatal);
        assert_eq!(retry_plan(422, "", 0, None), RetryAction::Fatal);
    }

    #[test]
    fn credit_exhausted_400_switches_key() {
        // issue #67：400 + 积分耗尽短语 → 换号（非 Fatal）
        assert_eq!(
            retry_plan(400, "insufficient credit balance", 0, None),
            RetryAction::SwitchKey
        );
        assert_eq!(retry_plan(400, "积分不足，请充值", 0, None), RetryAction::SwitchKey);
        assert_eq!(retry_plan(400, "账户额度不足", 0, None), RetryAction::SwitchKey);
        // 同号重试（attempt>0）后耗尽仍换号——issue #67 核心场景
        assert_eq!(
            retry_plan(400, "insufficient credit", 1, None),
            RetryAction::SwitchKey
        );
        // quota exceeded 有意不命中（4008 频率限流走 SoftRate 口径）
        assert_eq!(retry_plan(400, "quota exceeded", 0, None), RetryAction::Fatal);
        // 非 400 状态码不受影响
        assert_eq!(retry_plan(500, "insufficient credit", 0, None), RetryAction::SwitchKey);
    }

    #[test]
    fn illegal_channel_code_match_tolerates_whitespace() {
        // 紧凑与空白两种序列化形态均命中（issue #57 审查修复）
        assert!(is_illegal_channel_error(r#"{"error":{"code":11128,"msg":"x"}}"#));
        assert!(is_illegal_channel_error(r#"{"error":{"code": 11128 }}"#));
        assert!(is_illegal_channel_error(r#"{"error" : {"code"
: 11128}}"#));
        // 字符串值形态（含冒号后带空格的重序列化形态）均命中（审查修复）
        assert!(is_illegal_channel_error(r#"{"code":"11128"}"#));
        assert!(is_illegal_channel_error(r#"{"code": "11128" }"#));
        // 数字边界：更长数字不误撞
        assert!(!is_illegal_channel_error(r#"{"code":111280}"#));
        assert!(!is_illegal_channel_error(r#"{"code":111289}"#));
        // 字符串值数字边界：更长字符串数字/非闭合形态不误撞
        assert!(!is_illegal_channel_error(r#"{"code":"111280"}"#));
        assert!(!is_illegal_channel_error(r#"{"code":"111281"}"#));
        // 键名引号边界：some_code 等字段不误撞
        assert!(!is_illegal_channel_error(r#"{"some_code":11128}"#));
        // 关键词兜底仍有效
        assert!(is_illegal_channel_error("Illegal API invocation from channel"));
        assert!(!is_illegal_channel_error("normal upstream error"));
    }

    #[test]
    fn account_restricted_error_and_retry_plan() {
        // 11140 账号级风控识别（issue #136 反馈）：code 形态 + 关键词形态
        assert!(is_account_restricted_error(
            r#"{"error":{"code":11140,"msg":"账号存在异常行为，已被限制使用"}}"#
        ));
        assert!(is_account_restricted_error(
            "系统检测到该账号存在异常使用行为，如需申诉请提交反馈 11140"
        ));
        assert!(is_account_restricted_error("账号已被限制使用"));
        // 数字边界：更长/相邻数字不误撞
        assert!(!is_account_restricted_error(r#"{"code":111400}"#));
        assert!(!is_account_restricted_error(r#"{"code":11141}"#));
        assert!(!is_account_restricted_error("insufficient credit"));
        // 400 + 11140 → SwitchKey（换号接替），不得 Fatal 卡死在受限账号
        assert_eq!(
            retry_plan(400, r#"{"code":11140,"msg":"账号存在异常行为，已被限制使用"}"#, 0, None),
            RetryAction::SwitchKey
        );
        // 与 11128 渠道级互不误撞
        assert!(!is_illegal_channel_error(
            r#"{"code":11140,"msg":"账号存在异常行为"}"#
        ));
        assert!(!is_account_restricted_error(
            r#"{"code":11128,"msg":"request illegal"}"#
        ));
    }

    /// U002 判别（issue #277 评论，2026-12-24）：Trae 通道策略级拒绝短语识别 +
    /// 共享 retry_plan 口径钉死——若短语被误挪进共享函数，本测试即失败
    /// （wb/qoder/codearts 三个调用方的 403 行为会随之静默改变）
    #[test]
    fn access_rejected_identified_and_shared_plan_unchanged() {
        let body = r#"{"code":4011,"message":"access_rejected [U002]"}"#;
        assert!(is_access_rejected_error(body));
        // 大小写不敏感
        assert!(is_access_rejected_error("ACCESS_REJECTED"));
        assert!(!is_access_rejected_error("normal forbidden page"));
        // 共享 retry_plan 对 403 维持既有换号口径（U002 改判 Fatal 仅发生在
        // routes.rs 两处 Trae 调用点的前置判别）
        assert_eq!(retry_plan(403, body, 0, None), RetryAction::SwitchKey);
        assert_eq!(retry_plan(401, body, 0, None), RetryAction::SwitchKey);
    }

    /// 本地 DNS/TLS/连接超时失败（2026-12-28）：属本机网络问题，不应按
    /// Server 冷却账号；Trae 路由同号短退避重试后 Fatal，不换号不落池。
    #[test]
    fn local_transport_502_retries_same_then_fatal() {
        for body in [
            "DNS解析失败（trae-api-cn.mchost.guru 无法解析），请检查网络或代理设置",
            "TLS证书验证失败: handshake failed",
            "连接超时（trae-api-cn.mchost.guru 10秒内未响应），请检查网络连通性",
        ] {
            assert!(is_local_transport_error(body));
            assert_eq!(
                retry_plan(502, body, 0, None),
                RetryAction::RetrySame { delay_ms: 500 }
            );
            assert_eq!(
                retry_plan(502, body, 1, None),
                RetryAction::RetrySame { delay_ms: 1000 }
            );
            assert_eq!(retry_plan(502, body, 2, None), RetryAction::Fatal);
        }
        assert!(!is_local_transport_error("connection reset"));
    }
}
