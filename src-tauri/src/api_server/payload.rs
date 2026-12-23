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

/// OpenAI 请求体 → cloud_agent（create_agent_task）明文请求体改写（issue #277）。
///
/// 旧 llm_utils_chat 端点已被上游端点级限制（4011/429，与账号健康度无关），
/// Trae 池切换到官方 Trae CN 3.4.x 的 cloud_agent 通道：本函数产出**明文
/// agent-v3 JSON**，加密（AES-256-GCM）在 make_upstream_request 传输层完成
/// （trae_agent::encrypt_body）。签名不变——routes 5 个调用点零改动。
///
/// 字段映射（#277 2B-pencil 方案 + 本仓探针逐字段验证）：
/// - 模型：`config_name` = 模型名；`model_name` = `config_name__dev`（Max Mode
///   用 `__max`）；function 按模型目录查表 + 白名单（solo_agent/solo_work_lite/
///   solo_agent_lite，其余兜底 solo_agent——chat_v3 不暴露 MCP 工具）；
/// - 工具：OpenAI `tools[]` → `mcp_tool_list`（单 server 组 local）+
///   `available_tool_list`（full_label 列表）+ `mcp_tool_name`（server→裸名）；
///   `tool_choice` 仅本地过滤，不直传上游；
/// - 消息：cloud_agent 不按 conversation_id 保留历史——system/历史/工具调用与
///   结果扁平化为 `[System Instructions]` / `[Conversation History]` 文本，
///   最后一条 user/tool 作为 `[Current User Request]` / `[Tool Result]`；
///   单轮纯对话直接透传原文；图片块 v1 丢弃（user_input 仅 type:text）；
/// - `conversation_id`：账号绑定（换号沿用会级联风控），按
///   trae_agent::derive_conversation_id(uid, 首条 user 文本) 稳定派生——
///   同账号同会话稳定（prompt cache 复用）、换号自动换 id（prepare 按账号重建）；
/// - `agent_version` 必须精确 "v3"（v4/v5 → 8000001，负向探针实证）。
///
/// `sanitize`/`templates`/`variant_seed`/`aggressive` 语义与旧版一致（指纹清洗
/// 作用于扁平化文本、工具参数与工具描述）。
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
    // 无图便捷入口（对冲请求体等不含图场景）：图片映射恒为空
    prepare_llm_chat_body_with_images(
        src,
        default_model,
        uid,
        device_id,
        machine_id,
        models,
        &std::collections::HashMap::new(),
        sanitize,
        templates,
        variant_seed,
        aggressive,
    )
}

/// 图片接入版（PR #302 移植）：`image_ids` = trae_images::prepare_images_for_account
/// 产出的 url_hash → image_id（仅成功上传项）。已上传图片以
/// user_input.messages 的 `{type:"image",image_id}` 分片承载，正文不再重复；
/// 未上传成功的图片保留 `[image]` 文本占位降级。
pub fn prepare_llm_chat_body_with_images(
    src: &[u8],
    _default_model: &str,
    uid: &str,
    device_id: &str,
    _machine_id: &str,
    models: &[super::models_sync::ModelOption],
    image_ids: &std::collections::HashMap<String, String>,
    sanitize: bool,
    templates: &[(String, String)],
    variant_seed: u64,
    aggressive: bool,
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
    let obj: Value = match serde_json::from_slice(src) {
        Ok(v) => v,
        Err(_) => return src.to_vec(),
    };
    let obj = match obj.as_object() {
        Some(m) => m,
        None => return src.to_vec(),
    };

    // 工具映射：tool_choice 本地过滤 + OpenAI function 格式 → mcp_tool_list 三元组
    // （工具描述指纹清洗：客户端 harness 常在工具描述注入身份痕迹，与旧链路同口径）
    let tools: Vec<Value> = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(|t| filter_tools_by_choice(t, obj.get("tool_choice")))
        .unwrap_or_default();
    let mut mcp_tools: Vec<Value> = Vec::new();
    for t in &tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let desc = t
            .pointer("/function/description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let desc = if sanitize {
            super::wb_payload::apply_template_map_seeded(desc, templates, variant_seed)
        } else {
            desc.to_string()
        };
        let schema = match t.pointer("/function/parameters") {
            Some(p) if p.is_object() => serde_json::to_string(p).unwrap_or_default(),
            Some(Value::String(s)) => s.clone(),
            _ => "{}".to_string(),
        };
        mcp_tools.push(json!({
            "name": name,
            "full_label": format!("mcp__local__{name}"),
            "label": name,
            "description": desc,
            "input_schema": schema,
        }));
    }
    let available_tool_list: Vec<&str> = mcp_tools
        .iter()
        .filter_map(|t| t.get("full_label").and_then(Value::as_str))
        .collect();
    let mcp_tool_name = json!({
        "local": mcp_tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>(),
    });
    let mcp_tool_list = if mcp_tools.is_empty() {
        json!([])
    } else {
        json!([{
            "server_name": "local",
            "server_label": "local",
            "description": "",
            "tools": mcp_tools,
        }])
    };

    // 消息扁平化（cloud_agent 不保留历史；指纹清洗在扁平化内部逐文本生效）
    let msgs: Vec<Value> = obj
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // 图片引用提取（PR #302 口径）：请求内按出现顺序去重；仅成功上传（image_ids
    // 有非空 image_id）的图片从正文剥离、以独立 image 分片承载
    let image_refs = super::trae_images::image_refs_from_messages(&msgs);
    let matched: std::collections::HashSet<String> = image_refs
        .iter()
        .filter(|(h, _)| image_ids.get(h).map_or(false, |id| !id.is_empty()))
        .map(|(h, _)| h.clone())
        .collect();
    let prompt = flatten_messages(&msgs, &matched, sanitize, templates, variant_seed);
    // conversation_id 稳定派生键：首条 user 文本（同会话跨轮稳定）
    let first_user_text = msgs
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(|m| content_plain_text_matched(m.get("content").unwrap_or(&Value::Null), &matched))
        .unwrap_or_default();

    // 模型映射：config_name = 标准模型名（未收录原样透传）；
    // model_name = model_config 第二元素（PR #302 移植：部分模型内部名与展示名
    // 不同形，如 deepseek-v4-flash 实证形态为下划线风格 deepseek_v4_flash__dev，
    // 拼接 config_name__dev 会路由到错误模型报 4023）剥 __dev 后按 Max Mode 重拼
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| _default_model.to_string());
    let (config_name, base_name): (String, String) = match model_config(&model) {
        Some((c, m)) => (c.to_string(), m.to_string()),
        None => {
            let c = model.trim().to_string();
            (c.clone(), format!("{c}__dev"))
        }
    };
    let max_mode = obj
        .get("is_max_mode")
        .map(|v| v.as_bool().unwrap_or(false) || v.as_i64() == Some(1))
        .unwrap_or(false);
    let model_name = if max_mode {
        base_name
            .strip_suffix("__dev")
            .map(|s| format!("{s}__max"))
            .unwrap_or_else(|| base_name.clone())
    } else {
        base_name
    };

    // function：模型目录查表（官方新上架免改代码）+ cloud_agent 白名单
    //（chat_v3 不暴露 MCP 工具，工具调用场景必须兜回 solo_agent）
    let raw_function =
        super::models_sync::function_for_model_in(models, &model.to_lowercase());
    let function = if matches!(
        raw_function.as_str(),
        "solo_agent" | "solo_work_lite" | "solo_agent_lite"
    ) {
        raw_function
    } else {
        "solo_agent".to_string()
    };

    // user_input.id：24 位 hex（#277 探针形态）
    let input_id = uuid::Uuid::new_v4().simple().to_string();
    // variables.user_input 与 user_input.messages 同源（扁平化结果复用，防两处漂移）
    let prompt_for_vars = prompt.clone();
    // image 分片（PR #302 移植）：按请求内出现顺序追加在文本分片之后；
    // image_id 为账号维度资源（选定账号后由 trae_images 上传，换号重传）
    let mut input_messages: Vec<Value> = vec![json!({ "type": "text", "text_content": prompt })];
    for (hash, _) in &image_refs {
        if let Some(id) = image_ids.get(hash) {
            if !id.is_empty() {
                input_messages.push(json!({ "type": "image", "image_id": id }));
            }
        }
    }

    // 深度思考档位透传（字段名与 agent-v3 同名，值 light/high/extra_high；
    // inject_trae_outbound 在 prepare 之前注入——上游未知字段容忍性未逐档验证，
    // 透传失败形态为请求级错误不冷却账号）
    let mut body = json!({
        "conversation_id": super::trae_agent::derive_conversation_id(uid, &first_user_text),
        "session_id": uuid::Uuid::new_v4().to_string(),
        "user_id": uid,
        "agent_type": function,
        "agent_id": function,
        "agent_name": function,
        "config_name": config_name,
        "model_name": model_name,
        "function": function,
        "config_source": 1,
        "agent_version": super::trae_agent::AGENT_PROTOCOL_VERSION,
        "mode_type": 0,
        "access_type": 1,
        "device_id": device_id,
        "ide_version": super::trae_agent::AGENT_V3_VERSION,
        "user_input": {
            "id": &input_id[..24],
            "messages": input_messages,
        },
        "render_context": {
            // variables 为字符串化 JSON（非对象）：服务端模板从 variables.user_input
            // 取提示词——与 user_input.messages 同源（扁平化结果复用，防两处漂移）
            "variables": json!({
                "user_input": prompt_for_vars,
                "date": chrono::Local::now().format("%Y-%m-%d").to_string(),
                "workspace_path": "",
            })
            .to_string(),
        },
        "available_tool_list": available_tool_list,
        "mcp_tool_list": mcp_tool_list,
        "mcp_tool_name": mcp_tool_name,
    });
    if let Some(effort) = obj.get(super::routes::TRAE_EFFORT_FIELD) {
        body["reasoning_effort_level"] = effort.clone();
    }
    serde_json::to_vec(&body).unwrap_or_else(|_| src.to_vec())
}

/// OpenAI content（字符串 / 块数组）→ 纯文本（PR #302 口径）：text 块取文本；
/// 图片块按上传结果分流——已上传（hash 在 matched）由 user_input.messages 的
/// image 分片承载、正文跳过；未上传成功保留 `[image]` 文本占位降级
fn content_plain_text_matched(content: &Value, matched: &std::collections::HashSet<String>) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let mut parts: Vec<String> = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    _ => {
                        // image_url / input_image / image 块（image_block_url 按
                        // type 判定，非图片块返回 None 不产出占位）
                        if let Some(url) = super::trae_images::image_block_url(b) {
                            let h = super::trae_images::url_hash(&url);
                            if !matched.contains(&h) {
                                parts.push("[image]".to_string());
                            }
                        } else if let Some(t) = b.get("text").and_then(Value::as_str) {
                            // 审查修复（行为回归）：旧实现收录任何带 text 字段的块——
                            // 缺 type 但带 text 的畸形块不得静默丢弃
                            parts.push(t.to_string());
                        }
                    }
                }
            }
            parts.join("")
        }
        _ => String::new(),
    }
}

/// OpenAI tool_calls 数组 → 扁平化文本行（工具名+参数文本化；
/// 工具结果以 role:"tool" 消息文本回灌续写，#277 实测有效）
fn render_tool_calls(tcs: &[Value]) -> String {
    tcs.iter()
        .filter_map(|tc| {
            let name = tc.pointer("/function/name").and_then(Value::as_str)?;
            let args = tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            Some(format!("Assistant 调用工具 {name}，参数：{args}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 消息扁平化（#277 2B-pencil 方案）：system → `[System Instructions]`；非末条
/// 消息 → `[Conversation History]` 文本行；最后一条 user/tool →
/// `[Current User Request]` / `[Tool Result]`；单轮纯对话（仅一条 user）直接
/// 透传原文（模板注入语义与单轮探针完全一致）
fn flatten_messages(
    msgs: &[Value],
    matched: &std::collections::HashSet<String>,
    sanitize: bool,
    templates: &[(String, String)],
    seed: u64,
) -> String {
    let wash = |s: &str| -> String {
        if sanitize {
            sanitize_text(s, templates, seed)
        } else {
            s.to_string()
        }
    };
    let last = msgs.len().checked_sub(1);
    let mut sys: Vec<String> = Vec::new();
    let mut hist: Vec<String> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for (i, m) in msgs.iter().enumerate() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let mut text = wash(&content_plain_text_matched(
            m.get("content").unwrap_or(&Value::Null),
            matched,
        ));
        // assistant 历史轮工具调用：文本化为工具名+参数行
        if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
            let calls = render_tool_calls(tcs);
            if !calls.is_empty() {
                text = if text.trim().is_empty() {
                    calls
                } else {
                    format!("{}\n{calls}", text.trim_end())
                };
            }
        }
        let is_last = Some(i) == last;
        match role {
            "system" => {
                if !text.trim().is_empty() {
                    sys.push(text);
                }
            }
            "user" => {
                if is_last {
                    // 单轮纯对话：无 system/历史时透传原文（不经标签包装）
                    if sys.is_empty() && hist.is_empty() && msgs.len() == 1 {
                        return text;
                    }
                    current = Some(("[Current User Request]".into(), text));
                } else if !text.trim().is_empty() {
                    hist.push(format!("User: {}", text.trim()));
                }
            }
            "tool" => {
                // 工具结果：末条 = 回灌续写的当前请求（#277 实测有效）；
                // 历史轮 = 文本行
                let tool_call_id = m
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let rendered = format!("工具结果（call {tool_call_id}）：{}", text.trim());
                if is_last {
                    current = Some((
                        "[Tool Result]".into(),
                        format!("{rendered}\n请根据以上工具结果继续。"),
                    ));
                } else if !text.trim().is_empty() {
                    hist.push(rendered);
                }
            }
            // assistant / 未知角色
            _ => {
                if !text.trim().is_empty() {
                    let rendered = format!("Assistant: {}", text.trim());
                    if is_last {
                        current = Some(("[Conversation History]".into(), rendered));
                    } else {
                        hist.push(rendered);
                    }
                }
            }
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if !sys.is_empty() {
        parts.push(format!("[System Instructions]\n{}", sys.join("\n\n")));
    }
    if !hist.is_empty() {
        parts.push(format!("[Conversation History]\n{}", hist.join("\n\n")));
    }
    if let Some((label, text)) = current {
        parts.push(format!("{label}\n{text}"));
    }
    parts.join("\n\n")
}

/// tool_choice 本地过滤（cloud_agent 无 tool_choice 字段，不直传上游）：
/// "none" → 丢弃全部工具；{type:function,name} → 仅保留该工具；其余全保留
fn filter_tools_by_choice(tools: &[Value], choice: Option<&Value>) -> Vec<Value> {
    match choice {
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("none") => Vec::new(),
        Some(Value::Object(m)) => {
            let typ = m
                .get("type")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_default();
            match typ.as_str() {
                "none" => Vec::new(),
                "function" => {
                    let want = m
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| m.get("name").and_then(Value::as_str))
                        .map(str::trim);
                    match want {
                        Some(w) if !w.is_empty() => tools
                            .iter()
                            .filter(|t| {
                                t.pointer("/function/name")
                                    .and_then(Value::as_str)
                                    .map(|n| n.trim().eq_ignore_ascii_case(w))
                                    .unwrap_or(false)
                            })
                            .cloned()
                            .collect(),
                        _ => tools.to_vec(),
                    }
                }
                _ => tools.to_vec(),
            }
        }
        _ => tools.to_vec(),
    }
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
                    // issue #299：上游对 content:null 恒 4001，空正文统一空串表达
                    let mut m = json!({
                        "role": "assistant",
                        "content": if text_parts.is_empty() { json!("") } else { json!(text_parts.join("")) },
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
        // issue #299：带 tool_calls 的空 assistant 产空串而非 null
        //（上游对 content:null 恒 4001）
        assert_eq!(msgs[1]["content"], json!(""));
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
    fn agent_body_function_from_table_and_passthrough() {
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
        // 必填字段组（#277）：协议版本精确 v3、agent 三字段同值、config_source=1
        assert_eq!(out["agent_version"], "v3");
        assert_eq!(out["agent_type"], out["agent_id"]);
        assert_eq!(out["agent_id"], out["agent_name"]);
        assert_eq!(out["config_source"], 1);
        assert_eq!(out["mode_type"], 0);
        assert_eq!(out["access_type"], 1);
        assert_eq!(out["user_input"]["messages"][0]["type"], "text");
        assert_eq!(out["user_input"]["messages"][0]["text_content"], "hi");
        // 单轮纯对话：variables.user_input 直接透传原文（无标签包装）
        let vars: Value = serde_json::from_str(out["render_context"]["variables"].as_str().unwrap()).unwrap();
        assert_eq!(vars["user_input"], "hi");
        assert!(vars["date"].as_str().unwrap().contains('-'));
    }

    /// PR #302 移植：model_name 使用 model_config 第二元素（内部名与展示名不同形
    /// 的模型——deepseek-v4-flash/v4-pro 实证为下划线风格，拼展示名会 4023）
    #[test]
    fn agent_body_model_name_uses_internal_name() {
        let src = json!({
            "model": "deepseek-v4-flash",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out["config_name"], "DeepSeek-V4-Flash");
        assert_eq!(out["model_name"], "deepseek_v4_flash__dev");

        // Max Mode：剥 __dev 重拼 __max
        let src_max = json!({
            "model": "deepseek-v4-flash",
            "is_max_mode": 1,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out_max: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src_max).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out_max["model_name"], "deepseek_v4_flash__max");

        // 内部名与展示名同形的模型不受影响
        let src2 = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out2: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src2).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out2["model_name"], "deepseek-v4.1-flash__dev");
    }

    /// PR #302 移植：图片接入——已上传图片以 user_input.messages 的 image 分片
    /// 承载（正文不再重复）；未上传成功降级正文 [image] 文本占位
    #[test]
    fn agent_body_images_carried_as_fragments() {
        let url = "https://example.com/cat.png";
        let hash = super::super::trae_images::url_hash(url);
        let src = json!({
            "model": "qwen3.8-flash",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "这张图里是什么？"},
                {"type": "image_url", "image_url": {"url": url}}
            ]}]
        });
        let body = serde_json::to_vec(&src).unwrap();

        // 上传成功：image 分片 + 正文无占位
        let mut ids = std::collections::HashMap::new();
        ids.insert(hash.clone(), "res_123".to_string());
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body_with_images(
            body.as_slice(), "DeepSeek-V4-Flash", "u", "d", "m", &[], &ids, true, &[], 0, false,
        ))
        .unwrap();
        let msgs = out["user_input"]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["type"], "text");
        assert_eq!(msgs[0]["text_content"], "这张图里是什么？");
        assert_eq!(msgs[1]["type"], "image");
        assert_eq!(msgs[1]["image_id"], "res_123");
        assert!(!msgs[0]["text_content"].as_str().unwrap().contains("[image]"));

        // 上传失败（空映射）：无 image 分片，正文降级 [image] 占位
        let out2: Value = serde_json::from_slice(&prepare_llm_chat_body_with_images(
            body.as_slice(), "DeepSeek-V4-Flash", "u", "d", "m", &[],
            &std::collections::HashMap::new(), true, &[], 0, false,
        ))
        .unwrap();
        let msgs2 = out2["user_input"]["messages"].as_array().unwrap();
        assert_eq!(msgs2.len(), 1);
        assert!(msgs2[0]["text_content"].as_str().unwrap().contains("[image]"));
        // variables.user_input 同源降级
        let vars: Value =
            serde_json::from_str(out2["render_context"]["variables"].as_str().unwrap()).unwrap();
        assert!(vars["user_input"].as_str().unwrap().contains("[image]"));
    }

    /// 审查修复（行为回归）：缺 type 但带 text 的畸形块不静默丢弃（旧实现
    /// content_plain_text 收录任何带 text 字段的块）
    #[test]
    fn agent_body_untyped_text_block_preserved() {
        let src = json!({
            "model": "qwen3.8-flash",
            "messages": [{"role": "user", "content": [
                {"text": "无 type 的文本块"},
                {"type": "text", "text": "标准块"}
            ]}]
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(
            out["user_input"]["messages"][0]["text_content"],
            "无 type 的文本块标准块"
        );
    }

    /// 空表（存量数据未重新同步）→ 硬编码回退 + cloud_agent 白名单：
    /// solo_agent 专属模型与默认 function 各按实证行为分发；
    /// chat_v3（不暴露 MCP 工具）等表内非白名单视图兜回 solo_agent
    #[test]
    fn agent_body_function_falls_back_when_table_empty() {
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

        // 表内视图 chat_v3 → 白名单兜回 solo_agent（工具调用场景必备）
        let models = vec![mo("weird-model", "chat_v3")];
        let src3 = json!({
            "model": "weird-model",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out3: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src3).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &models, true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out3["function"], "solo_agent");
    }

    /// Max Mode：model_name 后缀 __dev → __max（#277：Max 用 __max）
    #[test]
    fn agent_body_max_mode_suffix() {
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
        let dev = mk(Value::Null);
        assert_eq!(dev["model_name"], "glm-5.3__dev");
        // 布尔 true 与旧数值 1 两种形态均识别
        let max = mk(json!(true));
        assert_eq!(max["model_name"], "glm-5.3__max");
        let legacy = mk(json!(1));
        assert_eq!(legacy["model_name"], "glm-5.3__max");
    }

    /// conversation_id 稳定派生：同账号同首条 user 文本跨调用稳定（prompt cache
    /// 复用前提）；换号必换（账号绑定，#277 调研结论）
    #[test]
    fn agent_body_conversation_id_stable_per_uid() {
        let src = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "hello there"}]
        });
        let body = serde_json::to_vec(&src).unwrap();
        let conv = |uid: &str| -> String {
            let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
                &body, "DeepSeek-V4-Flash", uid, "d", "m", &[], true, &[], 0, false,
            ))
            .unwrap();
            out["conversation_id"].as_str().unwrap().to_string()
        };
        assert_eq!(conv("uid-1"), conv("uid-1"));
        assert_ne!(conv("uid-1"), conv("uid-2"));
        // 首条 user 文本变化 → 换会话
        let src2 = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "different"}]
        });
        let out2: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src2).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "uid-1", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_ne!(conv("uid-1"), out2["conversation_id"].as_str().unwrap());
    }

    /// 工具映射：OpenAI tools → mcp_tool_list（单 server 组）+ available_tool_list
    /// （full_label）+ mcp_tool_name（server→裸名）；input_schema 必须为 JSON 字符串；
    /// tool_choice none/function 本地过滤；无 tools → 空三元组
    #[test]
    fn agent_body_tool_groups_mapping() {
        let mk = |choice: Value| -> Value {
            let mut src = json!({
                "model": "glm-5.3",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [
                    {"type": "function", "function": {"name": "get_weather", "description": "查天气", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}},
                    {"type": "function", "function": {"name": "run_cmd", "description": "执行命令", "parameters": {}}},
                ],
            });
            if !choice.is_null() {
                src["tool_choice"] = choice;
            }
            serde_json::from_slice(&prepare_llm_chat_body(
                serde_json::to_vec(&src).unwrap().as_slice(),
                "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
            ))
            .unwrap()
        };
        // 全保留（缺省）
        let all = mk(Value::Null);
        let mcp = all["mcp_tool_list"].as_array().unwrap();
        assert_eq!(mcp.len(), 1);
        let group_tools = mcp[0]["tools"].as_array().unwrap();
        assert_eq!(mcp[0]["server_name"], "local");
        assert_eq!(group_tools.len(), 2);
        assert_eq!(group_tools[0]["name"], "get_weather");
        assert_eq!(group_tools[0]["full_label"], "mcp__local__get_weather");
        assert_eq!(group_tools[0]["label"], "get_weather");
        // input_schema 必须为 JSON 字符串（#277：对象形态上游 400 ideagent.McpInfo）
        let schema: Value = serde_json::from_str(group_tools[0]["input_schema"].as_str().unwrap()).unwrap();
        assert_eq!(schema["properties"]["city"]["type"], "string");
        assert_eq!(
            all["available_tool_list"],
            json!(["mcp__local__get_weather", "mcp__local__run_cmd"])
        );
        assert_eq!(all["mcp_tool_name"], json!({"local": ["get_weather", "run_cmd"]}));
        // tool_choice none → 工具全弃
        let none = mk(json!("none"));
        assert_eq!(none["mcp_tool_list"], json!([]));
        assert_eq!(none["available_tool_list"], json!([]));
        // tool_choice function 过滤 → 单工具
        let one = mk(json!({"type": "function", "function": {"name": "run_cmd"}}));
        assert_eq!(one["mcp_tool_list"][0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(one["mcp_tool_name"], json!({"local": ["run_cmd"]}));
        // 无 tools → 空三元组（与探针 body 一致）
        let bare = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&bare).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(out["mcp_tool_list"], json!([]));
        assert_eq!(out["available_tool_list"], json!([]));
        assert_eq!(out["mcp_tool_name"], json!({"local": []}));
    }

    /// 消息扁平化：system → [System Instructions]；历史（含工具调用/结果）→
    /// [Conversation History] 文本行；末条 tool → [Tool Result] 回灌续写；
    /// 末条 user → [Current User Request]
    #[test]
    fn agent_body_flatten_multi_turn() {
        let src = json!({
            "model": "glm-5.3",
            "messages": [
                {"role": "system", "content": "你是助手"},
                {"role": "user", "content": "北京天气"},
                {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"北京\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "晴 25 度"},
            ],
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let prompt = out["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(prompt.contains("[System Instructions]\n你是助手"));
        assert!(prompt.contains("[Conversation History]"));
        assert!(prompt.contains("User: 北京天气"));
        assert!(prompt.contains("Assistant 调用工具 get_weather"));
        assert!(prompt.contains("工具结果（call c1）：晴 25 度"));
        assert!(prompt.contains("[Tool Result]"));
        assert!(prompt.contains("请根据以上工具结果继续。"));
        // 末条 user 场景
        let src2 = json!({
            "model": "glm-5.3",
            "messages": [
                {"role": "system", "content": "你是助手"},
                {"role": "user", "content": "继续"},
            ],
        });
        let out2: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src2).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let prompt2 = out2["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(prompt2.contains("[Current User Request]\n继续"));
        assert!(prompt2.contains("[System Instructions]"));
    }

    /// 指纹清洗（issue #57）：扁平化文本 strip_cc + 模板映射、工具描述仅模板映射；
    /// sanitize=false 时原样透传
    #[test]
    fn agent_body_sanitize_washes_fingerprints() {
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
                    {"role": "assistant", "content": "Default branch (you will usually use this with PRs)"},
                ],
                "tools": [{"type": "function", "function": {"name": "f", "description": "Main branch (you will usually use this with PRs)", "parameters": {}}}],
            })
        };
        let wash: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&mk_src()).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &templates, 0, false,
        ))
        .unwrap();
        let prompt = wash["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        // 模板映射：system 身份句改写（扁平化进 [System Instructions] 段）
        assert!(prompt.contains("You are a coding assistant, a generic CLI tool."));
        assert!(!prompt.contains("You are Claude Code"));
        // 工具描述仅模板映射
        assert_eq!(
            wash["mcp_tool_list"][0]["tools"][0]["description"],
            "Default branch (you will usually use this with PRs)"
        );

        let raw: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&mk_src()).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &templates, 0, false,
        ))
        .unwrap();
        let raw_prompt = raw["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(raw_prompt.contains("You are Claude Code"));
    }

    /// issue #122 缺口1：Trae 池激进清洗开关——aggressive=true 且 sanitize 开启时
    /// 追加激进短前缀规则（默认表整句规则覆盖不到的未知变体被兜住）；
    /// sanitize 关闭时不生效（无清洗即无升级）
    #[test]
    fn agent_body_aggressive_gated_by_sanitize() {
        let src = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "You are an interactive CLI tool for coding."}]
        });
        let body = serde_json::to_vec(&src).unwrap();
        let on: Value = serde_json::from_slice(&prepare_llm_chat_body(
            &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &[], 0, true,
        ))
        .unwrap();
        // 激进规则改写未知变体前缀
        assert!(on["user_input"]["messages"][0]["text_content"]
            .as_str()
            .unwrap()
            .contains("You are a terminal-based assistant tool for coding."));
        let off: Value = serde_json::from_slice(&prepare_llm_chat_body(
            &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, true,
        ))
        .unwrap();
        assert!(off["user_input"]["messages"][0]["text_content"]
            .as_str()
            .unwrap()
            .contains("You are an interactive CLI tool for coding."));
    }

    /// issue #122 缺口1：Trae 池多候选改写按种子稳定选一（同种子可复现）、
    /// 跨种子候选必变（黄金比例乘数使相邻种子跨候选）
    #[test]
    fn agent_body_seeded_multi_candidate() {
        let templates = vec![(
            "You are X".to_string(),
            "Candidate A|Candidate B|Candidate C".to_string(),
        )];
        let src = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "You are X here."}]
        });
        let body = serde_json::to_vec(&src).unwrap();
        let pick = |seed: u64| -> String {
            let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
                &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &templates, seed, false,
            ))
            .unwrap();
            out["user_input"]["messages"][0]["text_content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let s0 = pick(0);
        assert_eq!(s0, pick(0)); // 同种子可复现
        assert_ne!(s0, pick(1)); // 跨种子候选变化
        assert!(s0.starts_with("Candidate "));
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
}
