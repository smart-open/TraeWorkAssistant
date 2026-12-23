use serde_json::{json, Value};

/// 模型显示名 → (canonical config_name, 内部 model_name) 映射
/// 大小写不敏感：客户端可传入 "doubao-seed-2.1-turbo" 或 "Doubao-Seed-2.1-Turbo"
/// 与上游 batch_get_detail_param（solo_work_lite，2026-09 实测）同步。
/// 未收录模型返回 None（官方新上架等，调用侧原样透传）
fn model_config(model: &str) -> Option<(&'static str, &'static str)> {
    let pair = match model.to_lowercase().as_str() {
        "doubao-seed-evolving" => ("Doubao-Seed-Evolving", "Doubao-Seed-Evolving__dev"),
        "doubao-seed-2.1-pro" | "seed-code-pro-0430" => ("Doubao-Seed-2.1-Pro", "Doubao-Seed-2.1-Pro__dev"),
        "doubao-seed-2.1-turbo" => ("Doubao-Seed-2.1-Turbo", "Doubao-Seed-2.1-Turbo__dev"),
        "doubao-seed-code" => ("Doubao-Seed-Code", "Doubao-Seed-Code__dev"),
        "glm-5.3-flash" => ("glm-5.3-flash", "glm-5.3-flash__dev"),
        "qwen3.8-flash" => ("qwen3.8-flash", "qwen3.8-flash__dev"),
        "glm-5.2" => ("glm-5.2", "glm-5.2__dev"),
        "glm-5.3" => ("glm-5.3", "glm-5.3__dev"),
        "glm-5" => ("glm-5", "glm-5__dev"),
        "glm-5-turbo" => ("glm-5-turbo", "glm-5-turbo__dev"),
        // deepseek-v4.1-flash 仅在 solo_agent 视图可用（solo_work_lite 下报 4001），
        // 且 solo_agent 位内部名为点号风格（下划线变体报 4023 model unknown，2026-09-22 实测）
        "deepseek-v4.1-flash" => ("deepseek-v4.1-flash", "deepseek-v4.1-flash__dev"),
        "deepseek-v4-flash" => ("DeepSeek-V4-Flash", "deepseek_v4_flash__dev"),
        "deepseek-v4-flash-official" => ("DeepSeek-V4-Flash-Official", "DeepSeek-V4-Flash-Official__dev"),
        "deepseek-v4-pro" => ("DeepSeek-V4-Pro", "deepseek_v4_pro__dev"),
        "deepseek-v4-pro-official" => ("DeepSeek-V4-Pro-Official", "DeepSeek-V4-Pro-Official__dev"),
        "kimi-k2.6" => ("kimi-k2.6", "kimi-k2.6__dev"),
        "kimi-k2.7-code" => ("kimi-k2.7-code", "kimi-k2.7-code__dev"),
        "kimi-k2.8-preview" => ("kimi-k2.8-preview", "kimi-k2.8-preview__dev"),
        "kimi-k3" => ("kimi-k3", "kimi-k3__dev"),
        "minimax-m3" => ("minimax-m3", "minimax-m3__dev"),
        "qwen3.8-max" => ("qwen3.8-max", "qwen3.8-max__dev"),
        "qwen-3.7-plus" => ("qwen-3.7-plus", "qwen-3.7-plus__dev"),
        // 未收录模型返回 None → 调用侧按实证规律原样透传（见 prepare_llm_chat_body）；
        // 旧兜底 DeepSeek-V4-Flash 会把官方新上架模型静默路由到错误模型，比报 4023 更糟
        _ => return None,
    };
    Some(pair)
}

/// 生成类似 UUID 的十六进制字符串
fn gen_uuid_like() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let nanos = now.as_nanos();
    let seed = (nanos as u64).wrapping_mul(0x517cc1b727220a95);
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&seed.to_le_bytes());
    buf[8..16].copy_from_slice(&(seed.wrapping_add(0x9e3779b97f4a7c15)).to_le_bytes());
    let hex: String = buf.iter().map(|b| format!("{:02x}", b)).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 由稳定 key 派生确定性 UUID-like 字符串（无锚点请求兜底会话用）
fn deterministic_uuid_from_key(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 机器注入文本前缀（与网关历史口径一致）：非人工指令，不能作为会话锚点
const MACHINE_INJECTION_PREFIXES: &[&str] = &[
    "Time sampled while preparing turn",
    "REVIEW_POLICY",
    "Team message from",
    "Background subagent",
    "background job",
    "You are an AI agent built on DeepSeek Harness",
    "You are repeating the exact same tool call",
    "Current runtime context.",
    "Update the session t",
    "Generate the session t",
    "Image \"",
    "Attached image(s) from tool result:",
];

fn is_machine_injected_text(text: &str) -> bool {
    let t = text.trim_start();
    MACHINE_INJECTION_PREFIXES.iter().any(|p| t.starts_with(p))
}

/// 剥掉客户端注入的 `<system-reminder>` 块与 `<user_input>` 包裹标签
fn strip_client_reminders(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(i) = rest.find("<system-reminder") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        match tail.find("</system-reminder>") {
            Some(end) => rest = &tail[end + "</system-reminder>".len()..],
            None => break,
        }
    }
    loop {
        let Some(i) = out.find("<user_input") else { break };
        let Some(rel) = out[i..].find('>') else { break };
        out.replace_range(i..i + rel + 1, " ");
    }
    out = out.replace("</user_input>", " ");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 提取可作为 cloud_agent `user_input.messages[0].text_content` 的人工文本：
/// 纯 `<system-reminder>` / `<user_input>` 包装剥离后无正文或机器注入前缀时返回
/// None（调用方回退到最近一条人工消息），避免上游把注入块前 20 字符当会话标题。
fn human_input_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = if trimmed.contains("<system-reminder") || trimmed.starts_with("<user_input") {
        strip_client_reminders(trimmed)
    } else {
        trimmed.to_string()
    };
    if cleaned.trim().is_empty() || is_machine_injected_text(&cleaned) {
        return None;
    }
    Some(cleaned)
}

/// harness 注入块内首条人工消息的 rpcId 归一前缀（历史增长不变）
fn harness_rpc_identity(text: &str) -> Option<String> {
    let t = text.trim_start();
    if !t.starts_with("ENVIRONMENT") || !t.contains("FILTERED_HISTORY") {
        return None;
    }
    let needle = "\"rpcId\"";
    let at = t.find(needle)? + needle.len();
    let rest = &t[at..];
    let after = &rest[rest.find(':')? + 1..];
    let body = &after[after.find('"')? + 1..];
    let raw: String = body.chars().take_while(|c| *c != '"').collect();
    if raw.trim().is_empty() {
        return None;
    }
    Some(raw.split('-').next().unwrap_or(&raw).chars().take(16).collect())
}

/// 任务指纹助手：sha256(tag | parts 逐项以 \0 分隔) 前 32 hex
fn sess_key_hex(tag: &str, parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(tag.as_bytes());
    for p in parts {
        hasher.update([0u8]);
        hasher.update(p.as_bytes());
    }
    format!("{:x}", hasher.finalize()).chars().take(32).collect()
}

/// 由请求体派生 Trae 会话级身份指纹（用于稳定上游 conversation_id）：
/// P1 显式 conversation_id → P2 harness 注入块 rpcId → P3 首条人工指令文本。
/// 无锚点请求返回空串，由调用方回退确定性兜底会话。
fn trae_session_key(obj: &Value, uid: &str, model: &str) -> String {
    if let Some(cid) = obj
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let cid_norm: String = cid.chars().take(128).collect();
        return sess_key_hex("trae-ctx", &[&cid_norm]);
    }
    let Some(msgs) = obj.get("messages").and_then(Value::as_array) else {
        return String::new();
    };
    for m in msgs {
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = content_to_text(
            m.get("content").unwrap_or(&Value::Null),
            &std::collections::HashSet::new(),
        );
        if text.trim().is_empty() {
            continue;
        }
        if let Some(identity) = harness_rpc_identity(&text) {
            return sess_key_hex("trae-ctx", &[&identity]);
        }
        let stripped = strip_client_reminders(&text);
        if stripped.trim().is_empty() || is_machine_injected_text(&stripped) {
            continue;
        }
        let substantial = stripped.chars().filter(|c| !c.is_whitespace()).count() >= 8;
        return if substantial {
            sess_key_hex("trae-task", &[uid, &stripped])
        } else {
            sess_key_hex("trae-task", &[uid, model, &stripped])
        };
    }
    String::new()
}

/// 上游 conversation_id 复用窗口（秒）：同一会话身份在滚动窗口内复用同一个
/// conversation_id，让官网用量 primary_aggregation_id 把同一会话的多轮请求归为
/// 一个会话。2 小时与本地会话拆段阈值同口径；超时后视作新会话。
const CONV_REUSE_TTL_SECS: i64 = 7_200;

static CONV_ID_MAP: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (String, i64)>>,
> = std::sync::OnceLock::new();

/// 按会话身份取稳定的上游 conversation_id（滚动 TTL）；身份为空退化为每请求随机 UUID。
fn stable_conversation_id(sess_key: &str) -> String {
    if sess_key.is_empty() {
        return gen_uuid_like();
    }
    let now = chrono::Local::now().timestamp();
    let mut map = CONV_ID_MAP
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (_, last_seen)| now.saturating_sub(*last_seen) < CONV_REUSE_TTL_SECS);
    if let Some((id, last_seen)) = map.get_mut(sess_key) {
        *last_seen = now;
        return id.clone();
    }
    let id = gen_uuid_like();
    map.insert(sess_key.to_string(), (id.clone(), now));
    id
}

/// 文本指纹清洗（issue #57）：strip_cc + 模板映射（与 WB 管线同一套规则表）；
/// seed 透传多候选改写选择（issue #122 方案 C1）
fn sanitize_text(s: &str, templates: &[(String, String)], seed: u64) -> String {
    let washed = super::wb_payload::strip_cc_fingerprints(s);
    super::wb_payload::apply_template_map_seeded(&washed, templates, seed)
}

/// content 块数组/裸字符串的文本清洗
fn sanitize_content(content: &mut Value, templates: &[(String, String)], seed: u64) {
    match content {
        Value::Array(blocks) => {
            for b in blocks.iter_mut() {
                if let Some(Value::String(t)) = b.get_mut("text") {
                    *t = sanitize_text(t, templates, seed);
                }
            }
        }
        Value::String(s) => {
            *s = sanitize_text(s, templates, seed);
        }
        _ => {}
    }
}

/// OpenAI 形态请求体的纯清洗（issue #158 P1-1：Qoder 池专用入口）——与
/// prepare_llm_chat_body 共用同一套规则表与文本清洗（strip_cc + 模板映射），
/// 但**不做 Trae 专有形态转换**（function→function_call 改名、content 字符串→
/// 数组均不适用：Qoder 信封构造 normalize_messages 自行处理形态）。
/// 覆盖清洗点：messages[].content（字符串/文本块数组）+ assistant
/// tool_calls[].function.arguments + tools[].function.description（JSON 字符串/
/// 工具描述仅模板映射，与 Trae 同口径——审查修复：此前 Qoder 池工具描述漏洗，
/// 残指纹自检只扫首条 system，该通道残留不可见）。
/// `aggressive`：生效表追加激进短前缀规则（空完成换号重试/池级指纹拦截 TTL
/// 内），与 prepare_llm_chat_body 同款门控。返回改写副本——调用方保留原始
/// peek 供粘性键/session_ctx 取值（清洗不得漂移会话键与记账语义）。
pub fn sanitize_openai_body(
    src: &Value,
    templates: &[(String, String)],
    seed: u64,
    aggressive: bool,
) -> Value {
    let aggressive_rules: Vec<(String, String)>;
    let effective: &[(String, String)] = if aggressive {
        let mut v = templates.to_vec();
        v.extend(super::wb_payload::aggressive_template_rules());
        aggressive_rules = v;
        &aggressive_rules
    } else {
        templates
    };
    let mut obj = src.clone();
    if let Some(msgs) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for msg in msgs.iter_mut() {
            let Some(m) = msg.as_object_mut() else { continue };
            // assistant 历史 tool_calls：function.arguments 为 JSON 字符串，
            // 仅模板映射（OpenAI 形态，不改名不移形态）
            if let Some(tcs) = m.get_mut("tool_calls").and_then(|t| t.as_array_mut()) {
                for tc in tcs.iter_mut() {
                    if let Some(Value::String(args)) = tc.pointer_mut("/function/arguments") {
                        *args = super::wb_payload::apply_template_map_seeded(
                            args, effective, seed,
                        );
                    }
                }
            }
            if let Some(content) = m.get_mut("content") {
                sanitize_content(content, effective, seed);
            }
        }
    }
    // 指纹清洗：工具描述仅模板映射（客户端 harness 常在工具描述注入身份痕迹，
    // 与 prepare_llm_chat_body 同口径）
    if let Some(tools) = obj.get_mut("tools").and_then(|t| t.as_array_mut()) {
        for tool in tools.iter_mut() {
            if let Some(Value::String(desc)) = tool.pointer_mut("/function/description") {
                *desc = super::wb_payload::apply_template_map_seeded(desc, effective, seed);
            }
        }
    }
    obj
}

/// OpenAI content（字符串或 content parts 数组）→ 纯文本。
/// `uploaded_image_keys`：已成功上传的图片哈希集合——这些图片由 `user_input.messages`
/// 的 image 分片承载，文本中不再保留 `[image]` 占位；未上传成功的仍保留占位降级。
fn content_to_text(content: &Value, uploaded_image_keys: &std::collections::HashSet<String>) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for p in parts {
                if let Some(s) = p.as_str() {
                    out.push(s.to_string());
                    continue;
                }
                let typ = p.get("type").and_then(|t| t.as_str()).unwrap_or("text");
                if matches!(typ, "text" | "input_text" | "output_text") {
                    if let Some(s) = p
                        .get("text")
                        .and_then(|t| t.as_str())
                        .or_else(|| p.get("text_content").and_then(|t| t.as_str()))
                    {
                        out.push(s.to_string());
                    }
                } else if matches!(typ, "image_url" | "input_image" | "image") {
                    let url = p
                        .get("image_url")
                        .and_then(|v| {
                            v.as_str().map(str::to_string).or_else(|| {
                                v.get("url").and_then(Value::as_str).map(str::to_string)
                            })
                        })
                        .or_else(|| p.get("url").and_then(Value::as_str).map(str::to_string));
                    let uploaded = url
                        .as_deref()
                        .map(|u| {
                            uploaded_image_keys
                                .contains(&super::trae_images::image_key(u.trim()))
                        })
                        .unwrap_or(false);
                    if !uploaded {
                        out.push("[image]".to_string());
                    }
                }
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

/// 工具参数 schema（对象/字符串）→ JSON 字符串（MCP input_schema 要求字符串）
fn tool_schema_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Value::Object(_)) | Some(Value::Array(_)) => {
            serde_json::to_string(v.unwrap()).unwrap_or_else(|_| "{}".into())
        }
        _ => "{\"type\":\"object\",\"properties\":{}}".to_string(),
    }
}

/// 工具名净化：MCP full_label 形态 mcp__<server>__<tool> 仅允许安全字符；
/// 原始客户端名保存在 label 字段供响应侧逆映射。
fn sanitize_tool_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("tool");
    }
    out
}

/// OpenAI 请求体 → cloud_agent create_agent_task 请求体
///
/// 2026-12 服务端架构升级：旧 llm_utils_chat 通道对所有模型返回 4011/429，
/// 官方客户端统一走 /api/agent/v3/create_agent_task（agent_version=v3 命中
/// 服务端 prompt 模板）。请求体映射要点：
/// - messages/system/历史/tool 结果扁平化到 render_context.variables.user_input
///   （服务端按模板渲染 <user_input> 与 system-reminder，variables 为 JSON 字符串）
/// - OpenAI tools → mcp_tool_list（server_name=local，full_label=mcp__local__<name>）
///   + available_tool_list + mcp_tool_name；solo_work_lite/solo_agent_lite 直接
///   暴露 MCP 工具，solo_agent 经 run_mcp 调用（响应侧统一归一）
/// - config_name/model_name/function/config_source/agent_version/device_id/uid 等
///   逐账号注入，支持换号重试按账号重建
pub fn prepare_llm_chat_body(
    src: &[u8],
    default_model: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
    models: &[super::models_sync::ModelOption],
    sanitize: bool,
    templates: &[(String, String)],
    variant_seed: u64,
    aggressive: bool,
) -> Vec<u8> {
    prepare_llm_chat_body_ex(
        src,
        default_model,
        uid,
        device_id,
        machine_id,
        models,
        sanitize,
        templates,
        variant_seed,
        aggressive,
        &std::collections::HashMap::new(),
    )
}

/// 带图片资源映射的版本：`image_ids` 为图片 URL 哈希（trae_images::image_key）
/// → 已上传到 Trae TOS 的 image_id，命中时在 `user_input.messages` 中追加
/// `{"type":"image","image_id":...}` 多模态分片
#[allow(clippy::too_many_arguments)]
pub fn prepare_llm_chat_body_ex(
    src: &[u8],
    default_model: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
    models: &[super::models_sync::ModelOption],
    sanitize: bool,
    templates: &[(String, String)],
    variant_seed: u64,
    aggressive: bool,
    image_ids: &std::collections::HashMap<String, String>,
) -> Vec<u8> {
    // 激进清洗（issue #122 方案 C2，与 prepare_wb_chat_body 同款）：生效表后
    // 追加激进短前缀规则（仅重试路径，分配代价可忽略）；sanitize 关闭时无清洗即无升级
    let aggressive_rules: Vec<(String, String)>;
    let templates: &[(String, String)] = if aggressive && sanitize {
        let mut v = templates.to_vec();
        v.extend(super::wb_payload::aggressive_template_rules());
        aggressive_rules = v;
        &aggressive_rules
    } else {
        templates
    };
    let mut obj: Value = match serde_json::from_slice(src) {
        Ok(v) => v,
        Err(_) => return src.to_vec(),
    };
    // model 与稳定会话身份先于可变借用计算
    let model = obj
        .get("model")
        .and_then(|m| m.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_model.to_string());
    let conv_sess_key = trae_session_key(&obj, uid, &model);
    let obj_mut = match obj.as_object_mut() {
        Some(m) => m,
        None => return src.to_vec(),
    };

    let wash = |s: &str| -> String {
        if sanitize {
            sanitize_text(s, templates, variant_seed)
        } else {
            s.to_string()
        }
    };
    let wash_desc = |s: &str| -> String {
        if sanitize {
            super::wb_payload::apply_template_map_seeded(s, templates, variant_seed)
        } else {
            s.to_string()
        }
    };

    // model → config_name + model_name (大小写不敏感，规范化为 Trae 客户端使用的标准名称)
    let (config_name, model_name_base): (String, String) = match model_config(&model) {
        Some((c, m)) => (c.to_string(), m.to_string()),
        None => {
            // 未收录模型（官方新上架等）原样透传：实证规律 model_name = config_name__dev
            let c = model.trim().to_string();
            (c.clone(), format!("{c}__dev"))
        }
    };
    let is_max = obj_mut
        .get("is_max_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model_name = if is_max && model_name_base.ends_with("__dev") {
        format!("{}__max", model_name_base.trim_end_matches("__dev"))
    } else {
        model_name_base
    };

    // ==================== tools → mcp_tool_list ====================
    let tool_choice = obj_mut.get("tool_choice").cloned();
    let tool_choice_none = match &tool_choice {
        Some(Value::String(s)) => s.eq_ignore_ascii_case("none"),
        Some(Value::Object(m)) => m
            .get("type")
            .and_then(Value::as_str)
            .map(|s| s.eq_ignore_ascii_case("none"))
            .unwrap_or(false),
        _ => false,
    };
    let tool_choice_specific: Option<String> = match &tool_choice {
        Some(Value::Object(m))
            if m.get("type")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("function"))
                .unwrap_or(false) =>
        {
            m.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .or_else(|| m.get("name").and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        }
        Some(Value::String(s))
            if !s.eq_ignore_ascii_case("auto")
                && !s.eq_ignore_ascii_case("required")
                && !s.eq_ignore_ascii_case("none") =>
        {
            Some(s.trim().to_string())
        }
        _ => None,
    };
    let mut raw_tools: Vec<(String, String, String)> = Vec::new(); // (name, desc, schema)
    if !tool_choice_none {
        if let Some(arr) = obj_mut.get("tools").and_then(Value::as_array) {
            for t in arr {
                let f = t.get("function").unwrap_or(t);
                let Some(name) = f
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let desc = f
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let schema = tool_schema_string(
                    f.get("parameters").or_else(|| f.get("input_schema")),
                );
                raw_tools.push((name.to_string(), desc, schema));
            }
        } else if let Some(arr) = obj_mut.get("functions").and_then(Value::as_array) {
            for f in arr {
                let Some(name) = f
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let desc = f
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let schema = tool_schema_string(f.get("parameters"));
                raw_tools.push((name.to_string(), desc, schema));
            }
        }
    }
    let mut tool_entries: Vec<Value> = Vec::new();
    let mut available: Vec<String> = Vec::new();
    let mut mcp_names: Vec<String> = Vec::new();
    let mut name_to_upstream: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut used_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (orig_name, desc, schema) in &raw_tools {
        if let Some(sel) = &tool_choice_specific {
            if sel != orig_name {
                continue;
            }
        }
        let mut base = sanitize_tool_name(orig_name);
        if used_names.contains(&base) {
            let mut i = 2usize;
            loop {
                let cand = format!("{base}_{i}");
                if !used_names.contains(&cand) {
                    base = cand;
                    break;
                }
                i += 1;
            }
        }
        used_names.insert(base.clone());
        let full_label = format!("mcp__local__{base}");
        tool_entries.push(json!({
            "name": base,
            "full_label": full_label,
            "label": orig_name,
            "description": wash_desc(desc),
            "input_schema": schema,
        }));
        available.push(full_label.clone());
        mcp_names.push(base);
        name_to_upstream.insert(orig_name.clone(), full_label);
    }

    // ==================== messages → 扁平化 prompt ====================
    let mut system_parts: Vec<String> = Vec::new();
    let mut rendered_msgs: Vec<(String, String)> = Vec::new();
    let mut last_user_text = String::new();
    let mut last_user_idx: Option<usize> = None;
    // 最近一条可展示的人工文本（跳过纯 system-reminder/机器注入），供
    // user_input.messages[0].text_content 与上游标题使用
    let mut last_human_input: Option<String> = None;
    let mut call_id_to_name: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // 请求体中的图片（按出现顺序去重），键为 trae_images::image_key
    let mut body_image_keys: Vec<String> = Vec::new();
    let mut body_image_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 已成功上传的图片哈希（文本扁平化时不再为它们保留 [image] 占位）
    let uploaded_image_keys: std::collections::HashSet<String> = image_ids
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, _)| k.clone())
        .collect();
    if let Some(msgs) = obj_mut.get("messages").and_then(Value::as_array) {
        // 先扫描 assistant tool_calls 建 call_id→upstream tool name 映射
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "assistant" {
                if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .or_else(|| tc.pointer("/function_call/name").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        if !id.is_empty() && !name.is_empty() {
                            let mapped = name_to_upstream.get(&name).cloned().unwrap_or(name);
                            call_id_to_name.insert(id, mapped);
                        }
                    }
                }
            }
        }
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            let raw_content = m.get("content").unwrap_or(&Value::Null);
            for url in super::trae_images::extract_image_urls(raw_content) {
                let key = super::trae_images::image_key(&url);
                if body_image_seen.insert(key.clone()) {
                    body_image_keys.push(key);
                }
            }
            let text = wash(&content_to_text(raw_content, &uploaded_image_keys));
            match role {
                "system" | "developer" => {
                    if !text.trim().is_empty() {
                        system_parts.push(text);
                    }
                }
                "assistant" => {
                    if !text.trim().is_empty() {
                        rendered_msgs.push(("Assistant".into(), text));
                    }
                    if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = tc
                                .pointer("/function/name")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    tc.pointer("/function_call/name").and_then(Value::as_str)
                                })
                                .unwrap_or("");
                            let args = tc
                                .pointer("/function/arguments")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    tc.pointer("/function_call/arguments").and_then(Value::as_str)
                                })
                                .unwrap_or("");
                            if name.is_empty() {
                                continue;
                            }
                            let mapped = name_to_upstream
                                .get(name)
                                .cloned()
                                .unwrap_or_else(|| name.to_string());
                            rendered_msgs.push((
                                "Assistant".into(),
                                format!("[tool call id={id}] {mapped}({})", wash(args)),
                            ));
                        }
                    }
                }
                "tool" | "function" => {
                    let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                    let name = call_id_to_name
                        .get(id)
                        .cloned()
                        .or_else(|| m.get("name").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_default();
                    let label = if name.is_empty() {
                        format!("[Tool result id={id}]")
                    } else {
                        format!("[Tool result id={id} name={name}]")
                    };
                    rendered_msgs.push((label, text));
                }
                "user" => {
                    if let Some(human) = human_input_text(&text) {
                        last_human_input = Some(human);
                    }
                    rendered_msgs.push(("User".into(), text.clone()));
                    last_user_text = text;
                    last_user_idx = Some(rendered_msgs.len() - 1);
                }
                _ => {
                    if !text.trim().is_empty() {
                        rendered_msgs.push((role.to_string(), text));
                    }
                }
            }
        }
    }
    let prompt = if system_parts.is_empty() && rendered_msgs.len() <= 1 && last_user_idx.is_some()
    {
        // 单轮纯对话：保持原始 query，避免给服务端模板增加无关包装
        last_user_text.clone()
    } else {
        let mut out = String::new();
        if !system_parts.is_empty() {
            out.push_str("[System Instructions]\n");
            out.push_str(&system_parts.join("\n\n"));
            out.push_str("\n\n");
        }
        let mut history_lines: Vec<String> = Vec::new();
        for (i, (role, text)) in rendered_msgs.iter().enumerate() {
            if Some(i) == last_user_idx || text.trim().is_empty() {
                continue;
            }
            history_lines.push(format!("{role}: {text}"));
        }
        if !history_lines.is_empty() {
            out.push_str("[Conversation History]\n");
            out.push_str(&history_lines.join("\n"));
            out.push_str("\n\n");
        }
        if last_user_idx.is_some() {
            out.push_str("[Current User Request]\n");
            out.push_str(&last_user_text);
        } else if out.is_empty() {
            for (_, t) in &rendered_msgs {
                if !t.is_empty() {
                    out.push_str(t);
                    out.push('\n');
                }
            }
        }
        out
    };
    let last_user_for_input = if let Some(human) = last_human_input {
        human
    } else if last_user_idx.is_some() {
        last_user_text.clone()
    } else {
        prompt.clone()
    };

    // ==================== cloud_agent 请求体 ====================
    // 稳定会话 id：同一会话的多轮请求复用同一 conversation_id（上游用量按它做
    // primary_aggregation_id 会话聚合）；无锚点请求按账号+模型+本地日聚合到确定性
    // 兜底会话，避免每请求随机 UUID 在会话明细里碎成大量单行会话。
    let conversation_id = if conv_sess_key.is_empty() {
        let day = chrono::Local::now().format("%Y-%m-%d").to_string();
        deterministic_uuid_from_key(&format!("trae-noanchor|{}|{}|{}", uid, model, day))
    } else {
        stable_conversation_id(&conv_sess_key)
    };
    let function = super::models_sync::function_for_model_in(models, &model.to_lowercase());
    let effort_level = obj_mut
        .get("reasoning_effort_level")
        .and_then(Value::as_str)
        .map(str::to_string);
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let variables = json!({
        "user_input": prompt,
        "date": date,
        "workspace_path": "",
    });
    let mut out = serde_json::Map::new();
    out.insert("conversation_id".into(), json!(conversation_id));
    out.insert("session_id".into(), json!(gen_uuid_like()));
    out.insert("user_id".into(), json!(uid));
    out.insert("agent_type".into(), json!(function));
    out.insert("agent_id".into(), json!(function));
    out.insert("agent_name".into(), json!(function));
    out.insert("config_name".into(), json!(config_name));
    out.insert("model_name".into(), json!(model_name));
    out.insert("function".into(), json!(function));
    out.insert("config_source".into(), json!(1));
    out.insert("agent_version".into(), json!(super::AGENT_VERSION));
    out.insert("mode_type".into(), json!(0));
    out.insert("access_type".into(), json!(1));
    out.insert("device_id".into(), json!(device_id));
    out.insert("ide_version".into(), json!(super::IDE_VERSION));
    let mut input_messages = vec![json!({"type": "text", "text_content": last_user_for_input})];
    for key in &body_image_keys {
        if let Some(image_id) = image_ids.get(key) {
            if !image_id.trim().is_empty() {
                input_messages.push(json!({"type": "image", "image_id": image_id.trim()}));
            }
        }
    }
    out.insert(
        "user_input".into(),
        json!({
            "id": gen_uuid_like(),
            "messages": input_messages,
        }),
    );
    out.insert(
        "render_context".into(),
        json!({"variables": variables.to_string()}),
    );
    out.insert("available_tool_list".into(), json!(available));
    if !tool_entries.is_empty() {
        out.insert(
            "mcp_tool_list".into(),
            json!([{
                "server_name": "local",
                "server_label": "local",
                "description": "Client-provided tools",
                "tools": tool_entries,
            }]),
        );
        out.insert("mcp_tool_name".into(), json!({"local": mcp_names}));
    }
    if let Some(e) = effort_level {
        if !e.is_empty() {
            out.insert("reasoning_effort_level".into(), json!(e));
        }
    }
    // machine_id 暂未在 cloud_agent 请求体中使用（保留参数兼容既有调用）
    let _ = machine_id;
    serde_json::to_vec(&Value::Object(out)).unwrap_or_else(|_| src.to_vec())
}

// ==================== Anthropic 协议输入（F-39：+Anthropic 适配） ====================

/// Anthropic image block → OpenAI image_url 块（issue #154）：
/// base64 源 → data URL；url 源 → 直透。两形态皆缺/为空时返回 None（丢弃
/// 单个坏块而非整条消息）
fn anthropic_image_to_openai(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    let url = match source.get("type").and_then(|t| t.as_str()) {
        Some("base64") => {
            let media = source.get("media_type").and_then(|m| m.as_str())?;
            // MIME 白名单（客户端可控字段不直透上游）：异常 MIME 可注入 data: URL
            // 前缀（如 text/html 诱导上游内容嗅探）。白名单外丢弃该块（同坏块丢弃
            // 语义，不整条消息拒绝）
            if !matches!(media, "image/png" | "image/jpeg" | "image/webp" | "image/gif") {
                return None;
            }
            let data = source.get("data").and_then(|d| d.as_str())?;
            if data.is_empty() {
                return None;
            }
            format!("data:{media};base64,{data}")
        }
        Some("url") => source.get("url").and_then(|u| u.as_str())?.to_string(),
        _ => return None,
    };
    if url.is_empty() {
        return None;
    }
    Some(json!({ "type": "image_url", "image_url": { "url": url } }))
}

/// 组装 OpenAI content：无图保持纯字符串（下游 images_of 等文本消费方零影响），
/// 有图输出 [{type:text},{type:image_url}] 数组形态
fn openai_content(text_parts: Vec<String>, image_parts: &[Value]) -> Value {
    if image_parts.is_empty() {
        return json!(text_parts.join(""));
    }
    let mut parts: Vec<Value> = Vec::new();
    let text = text_parts.join("");
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    parts.extend(image_parts.iter().cloned());
    json!(parts)
}

/// Anthropic Messages 请求体 → OpenAI 内部格式（随后复用 OpenAI → llm_utils_chat 链路）
/// 支持：system（字符串/blocks）、text blocks、tool_use/tool_result、tools、tool_choice、
/// image blocks（base64/url → OpenAI image_url，issue #154）
/// 其余不支持类型仍跳过；max_tokens 由 prepare_llm_chat_body 统一设 4096
pub fn anthropic_to_openai(src: &[u8]) -> Vec<u8> {
    let v: Value = match serde_json::from_slice(src) {
        Ok(v) => v,
        Err(_) => return src.to_vec(),
    };
    let obj = match v.as_object() {
        Some(o) => o,
        None => return src.to_vec(),
    };

    let mut out = serde_json::Map::new();
    if let Some(m) = obj.get("model") {
        out.insert("model".into(), m.clone());
    }
    if let Some(s) = obj.get("stream") {
        out.insert("stream".into(), s.clone());
    }
    // 采样参数透传（P2 修复）：max_tokens（Anthropic 必填）/temperature/top_p
    // 同名直传；stop_sequences → OpenAI stop
    if let Some(m) = obj.get("max_tokens") {
        out.insert("max_tokens".into(), m.clone());
    }
    if let Some(x) = obj.get("temperature") {
        out.insert("temperature".into(), x.clone());
    }
    if let Some(x) = obj.get("top_p") {
        out.insert("top_p".into(), x.clone());
    }
    if let Some(ss) = obj.get("stop_sequences").and_then(|s| s.as_array()) {
        if !ss.is_empty() {
            out.insert("stop".into(), json!(ss));
        }
    }

    let mut messages: Vec<Value> = Vec::new();

    // system → 首条 system 消息
    match obj.get("system") {
        Some(Value::String(s)) => {
            messages.push(json!({ "role": "system", "content": s }));
        }
        Some(Value::Array(blocks)) => {
            let text = blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("");
            if !text.is_empty() {
                messages.push(json!({ "role": "system", "content": text }));
            }
        }
        _ => {}
    }

    for msg in obj
        .get("messages")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let role = msg
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("user")
            .to_string();
        match msg.get("content") {
            Some(Value::String(s)) => {
                messages.push(json!({ "role": role, "content": s }));
            }
            Some(Value::Array(blocks)) => {
                let mut text_parts: Vec<String> = Vec::new();
                let mut image_parts: Vec<Value> = Vec::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                let mut tool_results: Vec<Value> = Vec::new();
                for b in blocks {
                    let btype = b.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                text_parts.push(t.to_string());
                            }
                        }
                        // issue #154：image block 不再静默丢弃——base64/url 两形态
                        // 投影成 OpenAI image_url，上游视觉模型按各自能力消费
                        "image" => {
                            if let Some(img) = anthropic_image_to_openai(b) {
                                image_parts.push(img);
                            }
                        }
                        "tool_use" => {
                            let args = b.get("input").cloned().unwrap_or(json!({}));
                            tool_calls.push(json!({
                                "id": b.get("id").cloned()
                                    .unwrap_or(json!(format!("toolu_{}", tool_calls.len()))),
                                "type": "function",
                                "function": {
                                    "name": b.get("name").cloned().unwrap_or(json!("")),
                                    "arguments": serde_json::to_string(&args).unwrap_or_default(),
                                },
                            }));
                        }
                        "tool_result" => {
                            // issue #154：tool_result content 数组中的 image block
                            // 同步映射（此前只取 text，内嵌图片静默丢失）
                            let content_str = match b.get("content") {
                                Some(Value::String(s)) => s.clone(),
                                Some(Value::Array(arr)) => {
                                    let mut texts: Vec<String> = Vec::new();
                                    for c in arr {
                                        match c.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                            "text" => {
                                                if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
                                                    texts.push(t.to_string());
                                                }
                                            }
                                            "image" => {
                                                if let Some(img) = anthropic_image_to_openai(c) {
                                                    image_parts.push(img);
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    texts.join("")
                                }
                                _ => String::new(),
                            };
                            // is_error 透传（P2 修复）：OpenAI tool 消息无 is_error
                            // 字段，以「Error:」前缀标注，保证模型可感知工具执行失败
                            let is_error = b
                                .get("is_error")
                                .and_then(|e| e.as_bool())
                                .unwrap_or(false);
                            let content_final = if is_error {
                                if content_str.is_empty() {
                                    "Error: tool execution failed".to_string()
                                } else {
                                    format!("Error: {}", content_str)
                                }
                            } else {
                                content_str
                            };
                            tool_results.push(json!({
                                "role": "tool",
                                "tool_call_id": b.get("tool_use_id").cloned().unwrap_or(json!("")),
                                "content": content_final,
                            }));
                        }
                        _ => {} // image 等不支持类型跳过
                    }
                }
                if !tool_results.is_empty() {
                    // tool_result 属于 user 回合：先输出 tool 消息，再输出剩余文本
                    for tr in tool_results {
                        messages.push(tr);
                    }
                    if !text_parts.is_empty() || !image_parts.is_empty() {
                        messages.push(json!({ "role": role, "content": openai_content(text_parts, &image_parts) }));
                    }
                } else if !tool_calls.is_empty() {
                    let mut m = json!({
                        "role": "assistant",
                        "content": if text_parts.is_empty() { Value::Null } else { json!(text_parts.join("")) },
                    });
                    m["tool_calls"] = json!(tool_calls);
                    messages.push(m);
                } else if !text_parts.is_empty() || !image_parts.is_empty() {
                    messages.push(json!({ "role": role, "content": openai_content(text_parts, &image_parts) }));
                }
            }
            _ => {}
        }
    }
    out.insert("messages".into(), json!(messages));

    // tools: Anthropic {name, description, input_schema} → OpenAI function 格式
    if let Some(Value::Array(ts)) = obj.get("tools") {
        let converted: Vec<Value> = ts
            .iter()
            .filter_map(|t| {
                let name = t.get("name")?.as_str()?.to_string();
                Some(json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type":"object"})),
                    },
                }))
            })
            .collect();
        if !converted.is_empty() {
            out.insert("tools".into(), json!(converted));
        }
    }

    // tool_choice: auto/any/tool
    if let Some(tc) = obj.get("tool_choice") {
        match tc {
            Value::String(s) => {
                out.insert("tool_choice".into(), json!(s));
            }
            Value::Object(m) => {
                let typ = m.get("type").and_then(|t| t.as_str()).unwrap_or("auto");
                match typ {
                    "any" => {
                        out.insert("tool_choice".into(), json!("required"));
                    }
                    "tool" => {
                        out.insert(
                            "tool_choice".into(),
                            json!({
                                "type": "function",
                                "function": { "name": m.get("name").cloned().unwrap_or(json!("")) },
                            }),
                        );
                    }
                    _ => {
                        out.insert("tool_choice".into(), json!("auto"));
                    }
                }
            }
            _ => {}
        }
    }

    serde_json::to_vec(&Value::Object(out)).unwrap_or_else(|_| src.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_basic_text_conversion() {
        let src = json!({
            "model": "glm-5.2",
            "max_tokens": 1024,
            "system": "你是助手",
            "stream": false,
            "messages": [
                {"role": "user", "content": "你好"},
                {"role": "assistant", "content": [{"type": "text", "text": "你好！"}]},
                {"role": "user", "content": [{"type": "text", "text": "继续"}]}
            ]
        });
        let out: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&src).unwrap().as_slice())).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "你是助手");
        assert_eq!(msgs[1]["content"], "你好");
        assert_eq!(msgs[2]["content"], "你好！");
        assert_eq!(msgs[3]["content"], "继续");
        assert_eq!(out["model"], "glm-5.2");
    }

    #[test]
    fn anthropic_tool_roundtrip_conversion() {
        let src = json!({
            "model": "glm-5.2",
            "max_tokens": 1024,
            "tools": [{"name": "get_weather", "description": "查天气", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "北京天气"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "北京"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "晴 25 度"}
                ]}
            ]
        });
        let out: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&src).unwrap().as_slice())).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        // user / assistant(tool_calls) / tool
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["tool_calls"][0]["id"], "toolu_1");
        assert_eq!(msgs[1]["tool_calls"][0]["function"]["name"], "get_weather");
        let args: Value = serde_json::from_str(msgs[1]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["city"], "北京");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "toolu_1");
        assert_eq!(msgs[2]["content"], "晴 25 度");
        // tools → OpenAI function 格式
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["function"]["name"], "get_weather");
    }

    /// issue #154：image block（base64/url）→ OpenAI image_url；无图消息
    /// 保持纯字符串；坏块（空 data）丢弃
    #[test]
    fn anthropic_image_conversion() {
        let src = json!({
            "model": "glm-5.2",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "这是什么？"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}},
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": ""}}
                ]}
            ]
        });
        let out: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&src).unwrap().as_slice())).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        let content = msgs[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "这是什么？");
        assert_eq!(
            content[1],
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}})
        );
        assert_eq!(
            content[2],
            json!({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}})
        );
        // 纯文本请求不走数组形态（下游 content_to_text 等零影响）
        let plain = json!({
            "model": "glm-5.2",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
        });
        let out2: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&plain).unwrap().as_slice())).unwrap();
        assert_eq!(out2["messages"][0]["content"], json!("hi"));
    }

    /// issue #154：tool_result content 数组内嵌 image 同步映射
    #[test]
    fn anthropic_tool_result_embedded_image() {
        let src = json!({
            "model": "glm-5.2",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                        {"type": "text", "text": "截图结果："},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "YmFzZTY0"}}
                    ]}
                ]}
            ]
        });
        let out: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&src).unwrap().as_slice())).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "tool");
        assert_eq!(msgs[0]["tool_call_id"], "toolu_1");
        assert_eq!(msgs[0]["content"], "截图结果：");
        // 内嵌图片挂到随后的 user 回合消息
        let content = msgs[1]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "image_url");
        assert_eq!(
            content[0]["image_url"]["url"],
            "data:image/jpeg;base64,YmFzZTY0"
        );
    }

    /// media_type 白名单（客户端可控 MIME 不直透上游）：白名单外丢弃该块，
    /// 其余合法块不受影响
    #[test]
    fn anthropic_image_media_type_whitelist() {
        let src = json!({
            "model": "glm-5.2",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "text/html", "data": "PHNjcmlwdD4="}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/webp", "data": "d2VicA=="}}
                ]}
            ]
        });
        let out: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&src).unwrap().as_slice())).unwrap();
        let content = out["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "白名单外 MIME 块应被丢弃");
        assert_eq!(
            content[0]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/webp;base64,d2VicA=="
        );
    }

    fn mo(id: &str, function: &str) -> super::super::models_sync::ModelOption {
        super::super::models_sync::ModelOption {
            id: id.into(),
            label: id.into(),
            rate: None,
            context_length: None,
            context_length_max: None,
            efforts: Vec::new(),
            supports_image: None,
            function: function.into(),
        }
    }

    /// function 查表优先（官方新上架免改代码的关键路径）+ 未收录模型
    /// 原样透传（config_name/model_name 按 __dev 实证规律兜底）
    #[test]
    fn llm_chat_body_function_from_table_and_passthrough() {
        let models = vec![mo("brand-new-x", "solo_agent")];
        let src = json!({
            "model": "Brand-New-X",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &models, true, &[], 0, false,
        ))
        .unwrap();
        // 表内视图优先（id 大小写不敏感命中）
        assert_eq!(out["function"], "solo_agent");
        // 未收录于 model_config → 原样透传 + __dev 规律
        assert_eq!(out["config_name"], "Brand-New-X");
        assert_eq!(out["model_name"], "Brand-New-X__dev");
    }

    /// 空表（存量数据未重新同步）→ 硬编码回退：
    /// solo_agent 专属模型与默认 function 各按实证行为分发
    #[test]
    fn llm_chat_body_function_falls_back_when_table_empty() {
        let src = json!({
            "model": "kimi-k2.8-preview",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out["function"], "solo_agent");
        assert_eq!(out["config_name"], "kimi-k2.8-preview");
        assert_eq!(out["model_name"], "kimi-k2.8-preview__dev");

        let src2 = json!({
            "model": "glm-5.2",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out2: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src2).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out2["function"], super::super::FUNCTION);
    }

    /// prompt_max_tokens 恒为 168000（真机实证矩阵：省略 → 4001 必填；
    /// 1M → 4001 拒绝；is_max_mode:true + 168000 → 200 唯一可行组合）
    #[test]
    fn llm_chat_body_prompt_max_tokens_max_mode() {
        let mk = |extra: Value| {
            let mut src = json!({
                "model": "glm-5.3",
                "messages": [{"role": "user", "content": "hi"}]
            });
            if !extra.is_null() {
                src["is_max_mode"] = extra;
            }
            let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
                serde_json::to_vec(&src).unwrap().as_slice(),
                "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
            ))
            .unwrap();
            out
        };
        // cloud_agent：Max Mode 通过 model_name __dev→__max 表达（协议无 is_max_mode 字段）
        let dev = mk(Value::Null);
        assert_eq!(dev["model_name"], "glm-5.3__dev");
        assert_eq!(dev["agent_version"], "v3");
        let max = mk(json!(true));
        assert_eq!(max["model_name"], "glm-5.3__max");
        // 非布尔 legacy 值不触发 max 切换
        let legacy = mk(json!(1));
        assert_eq!(legacy["model_name"], "glm-5.3__dev");
    }

    /// 指纹清洗（issue #57）：文本块 strip_cc + 模板映射、tool_calls arguments
    /// 与工具描述仅模板映射；sanitize=false 时原样透传
    #[test]
    fn llm_chat_body_sanitize_washes_fingerprints() {
        let templates = vec![
            (
                "You are Claude Code, Anthropic's official CLI for Claude.".to_string(),
                "You are a coding assistant, a generic CLI tool.".to_string(),
            ),
            (
                "Main branch (you will usually use this with PRs)".to_string(),
                "Default branch (you will usually use this with PRs)".to_string(),
            ),
        ];
        let mk_src = || {
            json!({
                "model": "glm-5.3",
                "messages": [
                    {"role": "system", "content": "You are Claude Code, Anthropic's official CLI for Claude."},
                    {"role": "user", "content": "see Main branch (you will usually use this with PRs)"},
                    {"role": "assistant", "tool_calls": [{"id": "c1", "type": "function",
                        "function": {"name": "f", "arguments": "{\"q\":\"Main branch (you will usually use this with PRs)\"}"}}]},
                ],
                "tools": [{"type": "function", "function": {"name": "f", "description": "Main branch (you will usually use this with PRs)", "parameters": {}}}],
            })
        };
        let wash: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&mk_src()).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &templates, 0, false,
        ))
        .unwrap();
        let vars: Value =
            serde_json::from_str(wash["render_context"]["variables"].as_str().unwrap()).unwrap();
        let prompt = vars["user_input"].as_str().unwrap();
        // 模板映射：身份句改写
        assert!(prompt.contains("You are a coding assistant, a generic CLI tool."));
        // 模板映射：文本块 + assistant tool_call arguments
        assert!(prompt.contains("see Default branch (you will usually use this with PRs)"));
        assert!(prompt.contains("Default branch"));
        // 模板映射：工具描述（mcp_tool_list）
        assert_eq!(
            wash["mcp_tool_list"][0]["tools"][0]["description"],
            "Default branch (you will usually use this with PRs)"
        );

        let raw: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&mk_src()).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &templates, 0, false,
        ))
        .unwrap();
        let raw_vars: Value =
            serde_json::from_str(raw["render_context"]["variables"].as_str().unwrap()).unwrap();
        let raw_prompt = raw_vars["user_input"].as_str().unwrap();
        assert!(raw_prompt.contains("see Main branch (you will usually use this with PRs)"));
        assert_eq!(
            raw["mcp_tool_list"][0]["tools"][0]["description"],
            "Main branch (you will usually use this with PRs)"
        );
    }

    /// issue #122 缺口1：Trae 池激进清洗开关——aggressive=true 且 sanitize 开启时
    /// 追加激进短前缀规则（默认表整句规则覆盖不到的未知变体被兜住）；
    /// sanitize 关闭时不生效（无清洗即无升级）
    #[test]
    fn trae_prepare_aggressive_gated_by_sanitize() {
        let src = json!({
            "model": "glm-5.2",
            "messages": [{"role": "system", "content": "You are an interactive CLI tool for coding."}]
        });
        let body = serde_json::to_vec(&src).unwrap();
        let on: Value = serde_json::from_slice(&prepare_llm_chat_body(
            &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, true,
        ))
        .unwrap();
        // 激进规则改写未知变体前缀
        let on_vars: Value =
            serde_json::from_str(on["render_context"]["variables"].as_str().unwrap()).unwrap();
        assert!(on_vars["user_input"]
            .as_str()
            .unwrap()
            .contains("You are a terminal-based assistant tool for coding."));
        let off: Value = serde_json::from_slice(&prepare_llm_chat_body(
            &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, true,
        ))
        .unwrap();
        let off_vars: Value =
            serde_json::from_str(off["render_context"]["variables"].as_str().unwrap()).unwrap();
        assert!(off_vars["user_input"]
            .as_str()
            .unwrap()
            .contains("You are an interactive CLI tool for coding."));
    }

    /// issue #122 缺口1：Trae 池多候选改写按种子稳定选一（同种子可复现）、
    /// 跨种子候选必变（黄金比例乘数使相邻种子跨候选）
    #[test]
    fn trae_prepare_seeded_multi_candidate() {
        let templates = vec![(
            "You are X".to_string(),
            "Candidate A|Candidate B|Candidate C".to_string(),
        )];
        let src = json!({
            "model": "glm-5.2",
            "messages": [{"role": "system", "content": "You are X here."}]
        });
        let body = serde_json::to_vec(&src).unwrap();
        let pick = |seed: u64| -> String {
            let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
                &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &templates, seed, false,
            ))
            .unwrap();
            let vars: Value =
                serde_json::from_str(out["render_context"]["variables"].as_str().unwrap())
                    .unwrap();
            vars["user_input"].as_str().unwrap().to_string()
        };
        let s0 = pick(0);
        assert_eq!(s0, pick(0)); // 同种子可复现
        assert_ne!(s0, pick(1)); // 跨种子候选变化
        assert!(s0.contains("Candidate "));
    }

    /// cloud_agent create_agent_task 请求体：字段映射 / 工具转 MCP / 历史扁平化
    #[test]
    fn cloud_agent_body_maps_tools_and_conversation() {
        let src = json!({
            "model": "kimi-k3.2-flash",
            "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": "What is the weather?"},
                {"role": "assistant", "content": "", "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"Beijing\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"temp\":5}"},
                {"role": "user", "content": "Summarize it."}
            ],
            "tools": [{"type": "function", "function": {
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
            }}]
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "uid1", "dev1", "mach1", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out["agent_version"], "v3");
        assert_eq!(out["config_name"], "kimi-k3.2-flash");
        assert_eq!(out["model_name"], "kimi-k3.2-flash__dev");
        assert_eq!(out["user_id"], "uid1");
        assert_eq!(out["device_id"], "dev1");
        assert_eq!(out["ide_version"], super::super::IDE_VERSION);
        assert_eq!(out["mcp_tool_list"][0]["server_name"], "local");
        assert_eq!(
            out["mcp_tool_list"][0]["tools"][0]["full_label"],
            "mcp__local__get_weather"
        );
        assert!(out["mcp_tool_list"][0]["tools"][0]["input_schema"]
            .as_str()
            .unwrap()
            .contains("city"));
        assert_eq!(out["available_tool_list"][0], "mcp__local__get_weather");
        let vars: Value =
            serde_json::from_str(out["render_context"]["variables"].as_str().unwrap()).unwrap();
        let prompt = vars["user_input"].as_str().unwrap();
        assert!(prompt.contains("[System Instructions]"));
        assert!(prompt.contains("What is the weather?"));
        assert!(prompt.contains("mcp__local__get_weather"));
        assert!(prompt.contains("[Tool result id=call_1 name=mcp__local__get_weather]"));
        assert!(prompt.contains("[Current User Request]\nSummarize it."));
    }

    /// sanitize_openai_body（issue #158 P1-1，Qoder 池入口）：工具描述同样仅模板
    /// 映射清洗（与 prepare_llm_chat_body 同口径）；无 tools 的 body 不受影响
    #[test]
    fn qoder_sanitize_openai_body_washes_tool_description() {
        let templates = vec![(
            "Main branch (you will usually use this with PRs)".to_string(),
            "Default branch (you will usually use this with PRs)".to_string(),
        )];
        let src = json!({
            "model": "glm-5.2",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {
                "name": "f",
                "description": "Main branch (you will usually use this with PRs)",
                "parameters": {}}}],
        });
        let out = sanitize_openai_body(&src, &templates, 0, false);
        assert_eq!(
            out["tools"][0]["function"]["description"],
            "Default branch (you will usually use this with PRs)"
        );
        // 无 tools：清洗后仍无该键（结构不受清洗扰动）
        let bare = json!({
            "model": "glm-5.2",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out2 = sanitize_openai_body(&bare, &templates, 0, false);
        assert!(out2.get("tools").is_none());
    }

    /// cloud_agent 多模态输入：已上传图片以 {"type":"image","image_id":...} 追加到
    /// user_input.messages，未上传成功的图片不产生分片（保留文本占位）
    #[test]
    fn cloud_agent_user_input_attaches_uploaded_image_ids() {
        let img = "data:image/png;base64,AAA";
        let body = json!({
            "model": "glm-5.3",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "看这两张图"},
                    {"type": "image_url", "image_url": {"url": img}},
                    {"type": "input_image", "image_url": "https://example.com/b.png"}
                ]
            }]
        });
        let mut map = std::collections::HashMap::new();
        map.insert(
            crate::api_server::trae_images::image_key(img),
            "img-1".to_string(),
        );
        let out = serde_json::from_slice::<Value>(&prepare_llm_chat_body_ex(
            serde_json::to_vec(&body).unwrap().as_slice(),
            "glm-5.3", "u-img", "d", "m", &[], false, &[], 0, false, &map,
        ))
        .unwrap();
        let msgs = out["user_input"]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "未上传成功的第二张图不产生 image 分片");
        assert_eq!(msgs[0]["type"], "text");
        let text = msgs[0]["text_content"].as_str().unwrap();
        assert!(text.contains("看这两张图"));
        assert_eq!(
            text.matches("[image]").count(),
            1,
            "已上传成功的图片不再保留 [image] 占位，仅失败降级的保留: {text}"
        );
        assert_eq!(msgs[1], json!({"type": "image", "image_id": "img-1"}));

        // 无图片映射时保持单文本分片（旧行为零变化）
        let out_plain = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&json!({
                "model": "glm-5.3",
                "messages": [{"role": "user", "content": "纯文本"}]
            }))
            .unwrap()
            .as_slice(),
            "glm-5.3", "u-img", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(
            out_plain["user_input"]["messages"].as_array().unwrap().len(),
            1
        );
    }

    /// cloud_agent 稳定 conversation_id：同一会话多轮请求复用同一 id，不同主题/账号
    /// 得到不同 id，中途换模型仍复用同一 id，session_id 保持每请求随机
    #[test]
    fn cloud_agent_conversation_id_stable_across_turns() {
        let turn1 = json!({
            "model": "kimi-k3.2-flash",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "稳定会话合并测试-唯一起点-20261223-0931"}
            ]
        });
        let turn2 = json!({
            "model": "kimi-k3.2-flash",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "稳定会话合并测试-唯一起点-20261223-0931"},
                {"role": "assistant", "content": "先看一下代码"},
                {"role": "tool", "tool_call_id": "t1", "content": "file"},
                {"role": "user", "content": "继续"}
            ]
        });
        let out1 = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&turn1).unwrap().as_slice(),
            "kimi-k3.2-flash", "u-stable", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let out2 = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&turn2).unwrap().as_slice(),
            "kimi-k3.2-flash", "u-stable", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out1["conversation_id"], out2["conversation_id"]);
        let other = json!({
            "model": "kimi-k3.2-flash",
            "messages": [{"role": "user", "content": "另一段完全不同的稳定会话测试提示词"}]
        });
        let out3 = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&other).unwrap().as_slice(),
            "kimi-k3.2-flash", "u-stable", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_ne!(out1["conversation_id"], out3["conversation_id"]);
        let out4 = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&turn1).unwrap().as_slice(),
            "kimi-k3.2-flash", "u-stable-other", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_ne!(out1["conversation_id"], out4["conversation_id"]);
        let out5 = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&turn1).unwrap().as_slice(),
            "deepseek-v4.1-flash", "u-stable", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out1["conversation_id"], out5["conversation_id"]);
        assert_ne!(out1["session_id"], out2["session_id"]);
    }

    /// 首条 user 消息是纯 <system-reminder> 注入块时跳过，取后续真实人工指令作锚点；
    /// 全为注入块时无锚点，不伪造 sess_key
    #[test]
    fn trae_session_key_skips_pure_reminder_and_finds_human_message() {
        let reminder_first = json!({"messages": [
            {"role": "user", "content": "<system-reminder>\nTime sampled while preparing turn 1, step 1: 2026-12-23T16:30:15+08:00\n</system-reminder>"},
            {"role": "user", "content": "你好，本会话是我测试api会出总出现中断问题的会话"}
        ]});
        let k1 = trae_session_key(&reminder_first, "u1", "deepseek-v4.1-flash");
        assert!(!k1.is_empty());
        let plain = json!({"messages": [{"role": "user", "content": "你好，本会话是我测试api会出总出现中断问题的会话"}]});
        let k2 = trae_session_key(&plain, "u1", "deepseek-v4.1-flash");
        assert_eq!(k1, k2);
        let only_reminder = json!({"messages": [
            {"role": "user", "content": "<system-reminder>Time sampled while preparing turn 1</system-reminder>"}
        ]});
        assert!(trae_session_key(&only_reminder, "u1", "deepseek-v4.1-flash").is_empty());
    }

    /// 无锚点请求（标题维护/纯注入块）：同账号+模型+当天复用确定性兜底 conversation_id，
    /// 不同账号隔离
    #[test]
    fn cloud_agent_anchorless_requests_share_deterministic_conversation_id() {
        let body = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{"role": "user", "content": "<system-reminder>Time sampled while preparing turn 1</system-reminder>"}]
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        let a = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            &bytes, "deepseek-v4.1-flash", "u-anchorless", "d", "m", &[], false, &[], 0, false,
        )).unwrap();
        let b = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            &bytes, "deepseek-v4.1-flash", "u-anchorless", "d", "m", &[], false, &[], 0, false,
        )).unwrap();
        assert_eq!(a["conversation_id"], b["conversation_id"]);
        let c = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            &bytes, "deepseek-v4.1-flash", "u-other", "d", "m", &[], false, &[], 0, false,
        )).unwrap();
        assert_ne!(a["conversation_id"], c["conversation_id"], "账号隔离");
    }

    /// 末条 user 消息是纯 system-reminder 时，user_input 文本分片回退到最近一条人工消息
    #[test]
    fn cloud_agent_user_input_text_uses_human_message_not_trailing_reminder() {
        let body = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                {"role": "user", "content": "你好，本会话是我测试api会出总出现中断问题的会话，咱们就正常进行对话就行"},
                {"role": "assistant", "content": "好的"},
                {"role": "user", "content": "<system-reminder>\nTime sampled while preparing turn 2, step 1\n</system-reminder>"}
            ]
        });
        let out = serde_json::from_slice::<Value>(&prepare_llm_chat_body(
            serde_json::to_vec(&body).unwrap().as_slice(),
            "deepseek-v4.1-flash", "u-title", "d", "m", &[], false, &[], 0, false,
        )).unwrap();
        let text = out["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(text.starts_with("你好，本会话是我测试api"), "实际: {text}");
        assert!(!text.contains("<system-reminder>"));
    }
}
