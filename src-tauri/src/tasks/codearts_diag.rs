//! CodeArts 诊断任务（--task-run codearts-diag）：用真实凭据请求关键端点，
//! 把原始响应写入 <data_dir>/data/codearts_diag.json（macOS 为
//! ~/Library/Application Support/AIWorkAssistant/data/，Windows 为
//! %APPDATA%\AIWorkAssistant\data\）。
//! 仅用于排查积分解析 / 模型目录 / 反代签名，不参与正常业务。

use serde_json::{json, Value};
use std::io::Write;

use crate::state::AppState;
use crate::tasks::codearts_common;
use crate::tasks::codearts_sign;

/// 签名 GET，返回 (status, body 文本)。
fn signed_get(identity: &codearts_sign::CodeartsIdentity, url: &str, extra: &[(&str, &str)]) -> (u16, String) {
    let signed = match codearts_sign::sign(identity, "GET", url, b"", extra) {
        Ok(s) => s,
        Err(e) => return (0, format!("SIGN_ERR: {e}")),
    };
    let agent = crate::tasks::http_agent(20);
    let mut req = agent.get(url)
        .set("Authorization", &signed.authorization)
        .set("x-sdk-date", &signed.x_sdk_date)
        .set("content-type", &signed.content_type);
    if let Some(st) = &signed.x_security_token { req = req.set("x-security-token", st.as_str()); }
    if let Some(sha) = &signed.x_sdk_content_sha256 { req = req.set("x-sdk-content-sha256", sha.as_str()); }
    for (k, v) in &signed.extra { req = req.set(k.as_str(), v.as_str()); }
    for (k, v) in identity.client_headers() { req = req.set(k, v.as_str()); }
    match req.call() {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => (0, format!("NET_ERR: {e}")),
    }
}

/// 无签名 GET（IAM token 直查类端点用 `X-Auth-Token`，不走 AK/SK 签名）。
fn plain_get_with_token(url: &str, token: &str) -> (u16, String) {
    let agent = crate::tasks::http_agent(20);
    match agent.get(url).set("X-Auth-Token", token).call() {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => (0, format!("NET_ERR: {e}")),
    }
}

/// 从任意响应体里尽力抽取 user_id / domain_id（多候选键，宽容解析）。
///
/// 为什么不在探针阶段定死字段名：三个候选端点的信封各不相同（STS 是
/// `{user:{...}}` / snap-manager 是业务信封），先取证再定口径，避免凭猜测
/// 写死一个错的键名。
fn extract_identity(body: &str) -> (String, String) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return (String::new(), String::new());
    };
    // 递归找第一个字符串值：候选键按优先级
    fn find(v: &Value, keys: &[&str], depth: usize) -> String {
        if depth > 4 {
            return String::new();
        }
        if let Some(o) = v.as_object() {
            for k in keys {
                if let Some(s) = o.get(*k).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return s.to_string();
                    }
                }
            }
            for (_, child) in o {
                let hit = find(child, keys, depth + 1);
                if !hit.is_empty() {
                    return hit;
                }
            }
        } else if let Some(a) = v.as_array() {
            for child in a {
                let hit = find(child, keys, depth + 1);
                if !hit.is_empty() {
                    return hit;
                }
            }
        }
        String::new()
    }
    let uid = find(&v, &["user_id", "userId", "userid", "user_account_id", "account_id", "id"], 0);
    let dom = find(&v, &["domain_id", "domainId", "domainid", "domain"], 0);
    (uid, dom)
}

/// 身份探针：只用只读 GET，不改任何请求路径。
///
/// 三个候选来源（按「与真实客户端同源」优先级）：
/// ① snap-manager/v1/user/project —— 真实 IDE 启动时必调，AK/SK 签名；
/// ② snap-manager/v1/member/roles —— 同域业务信封；
/// ③ STS v5/caller-identity —— IAM token 直查（走 X-Auth-Token，不签名）。
///
/// 只要任一来源给出非空 user_id/domain_id 即可判定账号归属主账号。
fn probe_identity(identity: &codearts_sign::CodeartsIdentity, creds: &codearts_common::CodeartsCreds) -> Value {
    let base = "https://snap-access.cn-north-4.myhuaweicloud.com";
    let mut out = json!({});

    // ① 真实客户端同源：user/project（无 agent-type，只需 X-Language）
    let (st1, b1) = signed_get(identity, &format!("{base}/snap-manager/v1/user/project"), &[]);
    let (u1, d1) = extract_identity(&b1);
    out["user_project"] = json!({
        "status": st1, "user_id": u1, "domain_id": d1,
        "body": b1.chars().take(1500).collect::<String>(),
    });

    // ② member/roles
    let (st2, b2) = signed_get(identity, &format!("{base}/snap-manager/v1/member/roles"), &[]);
    let (u2, d2) = extract_identity(&b2);
    out["member_roles"] = json!({
        "status": st2, "user_id": u2, "domain_id": d2,
        "body": b2.chars().take(1500).collect::<String>(),
    });

    // ③ STS caller-identity：只认 IAM token，绝不发 Authorization
    let (st3, b3) = plain_get_with_token(
        "https://sts.cn-north-4.myhuaweicloud.com/v5/caller-identity",
        &creds.security_token,
    );
    let (u3, d3) = extract_identity(&b3);
    out["sts_caller_identity"] = json!({
        "status": st3, "user_id": u3, "domain_id": d3,
        "body": b3.chars().take(1500).collect::<String>(),
    });

    // 汇总：按优先级取第一个非空组合
    let (uid, dom, src) = if !u1.is_empty() || !d1.is_empty() {
        (u1, d1, "user_project")
    } else if !u2.is_empty() || !d2.is_empty() {
        (u2, d2, "member_roles")
    } else if !u3.is_empty() || !d3.is_empty() {
        (u3, d3, "sts_caller_identity")
    } else {
        (String::new(), String::new(), "")
    };
    out["resolved"] = json!({ "user_id": uid, "domain_id": dom, "source": src });
    out
}

/// 签名 POST（body 字节级一致），返回 (status, body)。
fn signed_post(identity: &codearts_sign::CodeartsIdentity, url: &str, body: &[u8]) -> (u16, String) {
    let signed = match codearts_sign::sign(identity, "POST", url, body, &[]) {
        Ok(s) => s,
        Err(e) => return (0, format!("SIGN_ERR: {e}")),
    };
    let agent = crate::tasks::http_agent(60);
    let mut req = agent.post(url)
        .set("Authorization", &signed.authorization)
        .set("x-sdk-date", &signed.x_sdk_date)
        .set("content-type", &signed.content_type);
    if let Some(st) = &signed.x_security_token { req = req.set("x-security-token", st.as_str()); }
    if let Some(sha) = &signed.x_sdk_content_sha256 { req = req.set("x-sdk-content-sha256", sha.as_str()); }
    // 社区参考：Chat-Id/Session-Id/lang 头不参与签名
    req = req.set("Chat-Id", "diag-chat-001").set("Session-Id", "diag-session-001").set("lang", "zh-cn");
    // 账号级客户端指纹头：与生产路径 `send_signed_request` 同口径，
    // 让诊断验证的是完整生产头集合而不是精简子集
    for (k, v) in identity.client_headers() {
        req = req.set(k, v.as_str());
    }
    match req.send_bytes(body) {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => (0, format!("NET_ERR: {e}")),
    }
}

/// 诊断入口：对所有有凭据的 CodeArts 账号抓三个端点原始响应。
pub fn run(state: &AppState) -> i32 {
    // 诊断会把上游原始响应（含对话内容片段）落盘，默认关闭；需在设置
    // （codearts_settings.diag_enabled）显式打开后才允许采集。
    let settings = crate::commands::codearts::common::load_settings(state);
    if !settings.diag_enabled {
        println!(
            "{}",
            json!({
                "ok": false,
                "error": "诊断落盘未开启（默认关闭，避免上游原始响应含对话内容驻留磁盘）。\
                          请在应用内打开 CodeArts 诊断开关后重试，排查完成后建议关闭。"
            })
        );
        return 1;
    }
    // 让 codearts_catalog::resolve 能读到真实目录缓存
    crate::tasks::codearts_catalog::set_data_dir(&state.data_dir);
    let pool = crate::store::docs::codearts_pool_load(&crate::store::db(&state.data_dir));
    let accounts = pool.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default();
    if accounts.is_empty() {
        println!("{}", json!({"ok":false,"error":"无 CodeArts 账号"}));
        return 1;
    }
    let mut out = json!({ "generated_at": chrono::Local::now().to_rfc3339(), "accounts": [] });
    for a in &accounts {
        let id = a.get("id").and_then(Value::as_str).unwrap_or("");
        let creds = match codearts_common::ensure_fresh_creds(&state.data_dir, id) {
            Ok(c) => c,
            Err(e) => {
                out["accounts"].as_array_mut().unwrap().push(json!({"id":id,"error":format!("creds: {e}")}));
                continue;
            }
        };
        if !creds.is_valid() {
            out["accounts"].as_array_mut().unwrap().push(json!({"id":id,"error":"无有效凭据"}));
            continue;
        }
        let identity = codearts_sign::identity_from_creds(&creds, id);
        let base = "https://snap-access.cn-north-4.myhuaweicloud.com";
        let mut rec = json!({ "id": id, "is_oauth": creds.is_oauth(), "expires_at": creds.expires_at });

        // 指纹设备段：验证「不同账号 = 不同调用来源」（不含凭据明文）
        rec["fingerprint"] = json!({
            "device_segment": identity.fingerprint.device_segment(),
            "ide_name": codearts_sign::IDE_NAME,
            "ide_version": codearts_sign::IDE_VERSION,
            "plugin_name": codearts_sign::PLUGIN_NAME,
            "plugin_version": codearts_sign::PLUGIN_VERSION,
        });

        // 身份探针（只读 GET）：判定账号归属主账号 / 子账号
        rec["identity"] = probe_identity(&identity, &creds);

        // 积分统计
        let (st, body) = signed_get(&identity, &format!("{base}/snap-manager/v1/statistics/plugin"), &[("agent-type","PromptCenter")]);
        rec["stats_status"] = json!(st);
        rec["stats_body"] = json!(body.chars().take(8000).collect::<String>());

        // 模型目录（builtin）：必须带小写 agent-type 头，否则 400 TM.00001001
        let (st2, body2) = signed_get(&identity, &format!("{base}/v1/model/builtin"), &[("agent-type","PromptCenter")]);
        rec["builtin_status"] = json!(st2);
        rec["builtin_body"] = json!(body2.chars().take(12000).collect::<String>());

        // ops delivery（签到活动，顺带验证 ops 签名）
        let (st3, body3) = signed_get(&identity, &format!("{base}/v1/ops/delivery?channel=IDE"), &[("agent-type","PromptCenter")]);
        rec["ops_status"] = json!(st3);
        rec["ops_body"] = json!(body3.chars().take(6000).collect::<String>());

        // 逐包到期探针（只读 POST）：验证 AK/SK 签名平面是否暴露 credit/page
        // （portal 平面已实证含 expiredTime 逐包到期字段，见 2026-12-18 抓包）
        let cp_body = serde_json::json!({
            "sortField": "created_time",
            "sortOrder": "desc",
            "packageTypes": ["basic", "ondemand"]
        })
        .to_string();
        let (st5, body5) = signed_post(&identity, &format!("{base}/snap-manager/v1/package/credit/page"), cp_body.as_bytes());
        rec["credit_page_status"] = json!(st5);
        rec["credit_page_body"] = json!(body5.chars().take(8000).collect::<String>());

        // 活动福利概览探针（只读 GET）：campaign/overview 同源补到期数据
        let (st6, body6) = signed_get(&identity, &format!("{base}/v1/ops/credit/overview"), &[("agent-type","PromptCenter")]);
        rec["credit_overview_status"] = json!(st6);
        rec["credit_overview_body"] = json!(body6.chars().take(4000).collect::<String>());

        // BSS 官方计费平面探针（OCE v3）：查询资源包列表，响应含逐包
        // expire_time/effective_time/status/free_resources[].amount。
        // 若 CodeArts 积分包在此可见，到期数据可完全复用 AK/SK 平面，无需 portal cookie。
        // 不带 service_type_code 过滤（CodeArts 的编码未知），limit=100 全量看。
        let bss = "https://bss.myhuaweicloud.com";
        let fr_body = serde_json::json!({ "offset": 0, "limit": 100 }).to_string();
        let (st7, body7) = signed_post(&identity, &format!("{bss}/v3/payments/free-resources/query"), fr_body.as_bytes());
        rec["bss_free_resources_status"] = json!(st7);
        rec["bss_free_resources_body"] = json!(body7.chars().take(8000).collect::<String>());

        // BSS 二次探测：用 service_type_code_list 按 CodeArts/DevCloud 编码过滤，
        // 排除「全量列表 total_count=0 是过滤条件误伤」的疑虑（两个编码有一个命中即可见）。
        let fr_body2 = serde_json::json!({
            "offset": 0,
            "limit": 100,
            "service_type_code_list": ["hws.service.type.devcloud", "hws.service.type.codearts"]
        }).to_string();
        let (st9, body9) = signed_post(&identity, &format!("{bss}/v3/payments/free-resources/query"), fr_body2.as_bytes());
        rec["bss_free_resources_devcloud_status"] = json!(st9);
        rec["bss_free_resources_devcloud_body"] = json!(body9.chars().take(6000).collect::<String>());

        // portal 平面 IAM token 探针：OAuth STS 临时凭据能否直接过 portal 鉴权？
        // 若可（部分华为门户接受 X-Auth-Token），到期数据可完全自动拉取，零 cookie。
        // 只读 GET，不带 cbc-sid/cftk，纯 IAM token。
        let pt = "https://codearts.huaweicloud.com/portal";
        let token_get = |path: &str, extra_headers: &[(&str, &str)]| -> (u16, String, String) {
            let agent = crate::tasks::http_agent(20);
            let mut req = agent.get(&format!("{pt}{path}"))
                .set("Accept", "application/json, text/plain, */*")
                .set("x-requested-with", "XMLHttpRequest")
                .set("language", "zh-cn")
                .set("x-language", "zh-cn")
                .set("X-Auth-Token", &creds.security_token)
                .set("X-Security-Token", &creds.security_token);
            for (k, v) in extra_headers { req = req.set(k, v); }
            // 审查 L-3：body 落盘同规则脱敏——响应体若回显 security_token（portal
            // 错误页 echo 场景）与 headers 红线口径对齐；token 为空串（永久 AK/SK）
            // 不做包含判断避免整篇误脱敏
            let redact_body = |b: String| -> String {
                let st = &creds.security_token;
                if !st.is_empty() && b.contains(st.as_str()) {
                    b.replace(st.as_str(), "<redacted>")
                } else {
                    b
                }
            };
            let hdrs_of = |resp: &ureq::Response| -> String {
                let st = &creds.security_token;
                resp.headers_names()
                    .iter()
                    .filter(|n| {
                        let ln = n.to_ascii_lowercase();
                        // cookie 一并在列：Set-Cookie 可能下发 portal 会话
                        // cookie（同 security_token 同级的凭证），不采即不落盘；
                        // redirect/auth/session 维持原取证口径
                        ln.contains("redirect") || ln.contains("auth") || ln.contains("session") || ln.contains("cookie")
                    })
                    .map(|n| {
                        let v = resp.header(n).unwrap_or("");
                        // 红线：响应头若回显 security_token，落盘前脱敏（永久 AK/SK 账号
                        // token 为空串，不做包含判断避免整头误脱敏）
                        if !st.is_empty() && v.contains(st.as_str()) {
                            format!("{n}=<redacted>")
                        } else {
                            format!("{n}={}", v)
                        }
                    })
                    .collect::<Vec<_>>().join("; ")
            };
            match req.call() {
                Ok(r) => { let h = hdrs_of(&r); (r.status(), h, redact_body(r.into_string().unwrap_or_default())) }
                Err(ureq::Error::Status(c, r)) => { let h = hdrs_of(&r); (c, h, redact_body(r.into_string().unwrap_or_default())) }
                Err(e) => (0, String::new(), format!("NET_ERR: {e}")),
            }
        };
        let (st10, h10, b10) = if creds.security_token.is_empty() {
            // 永久 AK/SK 账号无 IAM token：发空 X-Auth-Token 必然 401，落盘记录反而误导排查 → 跳过
            (0u16, String::new(), "SKIPPED: 无 IAM security_token（永久 AK/SK 账号），跳过 portal token 探针".to_string())
        } else {
            token_get("/snap-manager/v1/package/credit/page?probe=1", &[])
        };
        rec["portal_token_credit_page_status"] = json!(st10);
        rec["portal_token_credit_page_headers"] = json!(h10);
        rec["portal_token_credit_page_body"] = json!(b10.chars().take(3000).collect::<String>());
        let (st11, _h11, b11) = if creds.security_token.is_empty() {
            (0u16, String::new(), "SKIPPED: 无 IAM security_token（永久 AK/SK 账号）".to_string())
        } else {
            token_get("/promptcenter/v1/ops/credit/overview", &[("agent-type", "PromptCenter")])
        };
        rec["portal_token_credit_overview_status"] = json!(st11);
        rec["portal_token_credit_overview_body"] = json!(b11.chars().take(2500).collect::<String>());

        // 网关路径完整模拟：dispatch 用客户端模型名 resolve → 拿 upstream model_id → 发 chat。
        // 这验证「客户端发 codearts 模型名 → 网关能路由并真实调用」的整条链路。
        let resolved = crate::tasks::codearts_catalog::resolve("GLM-5.2");
        rec["gateway_resolve"] = json!(resolved);
        let model_id = resolved.as_ref().map(|(_, m)| m.as_str()).unwrap_or("GLM-5.2");
        let chat_body = serde_json::json!({
            "model": model_id,
            "messages": [{"role":"user","content":"hi"}],
            "max_tokens": 8,
            "stream": false
        }).to_string();
        let (st4, body4) = signed_post(&identity, &format!("{base}/api/v2/chat/completions"), chat_body.as_bytes());
        rec["chat_status"] = json!(st4);
        rec["chat_body"] = json!(body4.chars().take(4000).collect::<String>());
        // 判断是否是有效 OpenAI chat 响应
        let valid = body4.contains("chat.completion") && body4.contains("choices");
        rec["gateway_chat_valid"] = json!(valid);

        out["accounts"].as_array_mut().unwrap().push(rec);
    }
    let path = state.data_dir.join("data").join("codearts_diag.json");
    let text = serde_json::to_string_pretty(&out).unwrap_or_default();
    match std::fs::File::create(&path).and_then(|mut f| f.write_all(text.as_bytes())) {
        Ok(()) => {
            println!("{}", json!({"ok":true,"path":path.to_string_lossy()}));
            0
        }
        Err(e) => {
            println!("{}", json!({"ok":false,"error":format!("写诊断文件失败: {e}")}));
            1
        }
    }
}
