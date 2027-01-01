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
///   单轮纯对话直接透传原文；图片块按上传结果映射为 image 分片（未上传成功
///   降级 `[image]` 文本占位，见 `_with_images` 版本——L1 审查修复：原文档
///   「图片块 v1 丢弃」与已并入的 PR #302 逻辑矛盾）；
/// - `conversation_id`：账号绑定（换号沿用会级联风控），按
///   trae_agent::derive_conversation_id(uid, 会话锚点) 稳定派生——锚点为
///   P1 显式 cid → P2 harness rpcId → P3 首条人工文本 → P4 uid+模型+本地日
///   兜底（PR #303 移植；跳过纯注入块防每请求漂移）——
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
    default_model: &str,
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
    let prompt = flatten_messages(
        &msgs,
        &matched,
        sanitize,
        templates,
        variant_seed,
        !mcp_tools.is_empty(),
    );

    // 模型映射：config_name = 标准模型名（未收录原样透传）；
    // model_name = model_config 第二元素（PR #302 移植：部分模型内部名与展示名
    // 不同形，如 deepseek-v4-flash 实证形态为下划线风格 deepseek_v4_flash__dev，
    // 拼接 config_name__dev 会路由到错误模型报 4023）剥 __dev 后按 Max Mode 重拼
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_model.to_string());
    // conversation_id 会话锚点（PR #303 移植）：跳过纯注入块取人工文本，
    // P1 显式 cid → P2 harness rpcId → P3 首条人工文本 → P4 确定性兜底；
    // derive_conversation_id 内含 uid 保证跨账号隔离（同会话跨轮稳定）
    let conv_anchor = conv_anchor_from_messages(&obj, &msgs, &model);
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
    // image_id 为账号维度资源（选定账号后由 trae_images 上传，换号重传）。
    // 审查修复：纯图片请求（全部图片上传成功且扁平化文本为空）不产空
    // text_content 分片——上游对空 content 恒 4001（issue #299 实证）。
    // 待验证（E 审查项）：纯图片形态（messages 仅剩 image 分片、
    // variables.user_input=""）的上游接受度未实证——既有探针只覆盖
    // 「空 text_content 恒 4001」的反例；若上游要求 user_input.messages
    // 至少含一个 text 分片，需在此处补最小占位文本分片
    let mut input_messages: Vec<Value> = Vec::new();
    if !prompt.is_empty() {
        input_messages.push(json!({ "type": "text", "text_content": prompt }));
    }
    for (hash, _) in &image_refs {
        if let Some(id) = image_ids.get(hash) {
            if !id.is_empty() {
                input_messages.push(json!({ "type": "image", "image_id": id }));
            }
        }
    }

    let mut user_input_val = json!({
        "id": &input_id[..24],
        "messages": input_messages,
    });
    // 大 prompt 双写去重：按真实 JSON 序列化字节数（含 \n / " 等转义膨胀）判定，
    // 超出阈值时将 text 分片收为非空占位 "prompt"（空串触发上游 4001），
    // 完整正文仍由 render_context.variables.user_input 承载；image 分片不动
    let user_input_bytes = serde_json::to_vec(&user_input_val)
        .map(|v| v.len())
        .unwrap_or(0);
    if user_input_bytes > TRAE_USER_INPUT_DEDUPE_MAX_BYTES {
        if let Some(msgs) = user_input_val
            .get_mut("messages")
            .and_then(Value::as_array_mut)
        {
            for msg in msgs.iter_mut() {
                if msg.get("type").and_then(Value::as_str) == Some("text") {
                    msg["text_content"] = json!("prompt");
                }
            }
        }
    }

    // 深度思考档位透传（字段名与 agent-v3 同名，值 light/high/extra_high；
    // inject_trae_outbound 在 prepare 之前注入——上游未知字段容忍性未逐档验证，
    // 透传失败形态为请求级错误不冷却账号）
    let mut body = json!({
        "conversation_id": super::trae_agent::derive_conversation_id(uid, &conv_anchor),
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
        "user_input": user_input_val,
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
    // issue #314：上游 2026-12-26 起校验 available_tool_list 数量（外部实证
    // 阈值 10），空/过少即 403 4011 U002 前置拒绝——无真实工具时补占位槽。
    // 此处为 agent-v3 create_agent_task 请求体唯一构造出口（主链路/换号重建/
    // 对冲请求经 prepare_llm_chat_body 同收口于此）
    pad_available_tool_list(&mut body);
    serde_json::to_vec(&body).unwrap_or_else(|_| src.to_vec())
}

/// Trae 上游对 `user_input` 对象有约 256 KiB（262,144 B）准入红线（超出即
/// 403 4011 access_rejected [U002]）；取 200 KB 阈值给 JSON 转义留足余量，
/// 小请求保持官方双写形态不变，大请求将正文收敛到
/// `render_context.variables.user_input`（参考 PR #321 实证）
const TRAE_USER_INPUT_DEDUPE_MAX_BYTES: usize = 200_000;

// ==================== available_tool_list 占位槽补足（issue #314，2026-12-26） ====================

/// Trae 上游 2026-12-26 起对 create_agent_task 增加请求准入校验（issue #314）：
/// `available_tool_list` 为空或过少（外部实证阈值 10）即 403 + 4011
/// access_rejected [U002]（官方客户端恒带内置工具名册）。纯对话请求无 MCP
/// 工具时以唯一占位槽名补足至 16 项（traework2api-panel #45 实证恢复 200）；
/// 真实工具名优先保留，占位槽仅保证数量达标
pub const TRAE_MIN_TOOL_SLOTS: usize = 16;

/// 第 `i` 个占位槽名（issue #314）：`__trae_client_tool_slot_{i}`
pub fn trae_tool_slot_name(i: usize) -> String {
    format!("__trae_client_tool_slot_{i}")
}

/// `available_tool_list` 补足至 [`TRAE_MIN_TOOL_SLOTS`]（issue #314）：已有名字（真实
/// 工具与既有占位槽）一律保留在前，按序号递增补占位槽并跳过重名；幂等。
/// 无该键/非数组（非 agent-v3 形态）或已达标则不动
pub fn pad_available_tool_list(v: &mut Value) {
    let Some(arr) = v.get_mut("available_tool_list").and_then(Value::as_array_mut) else {
        return;
    };
    if arr.len() >= TRAE_MIN_TOOL_SLOTS {
        return;
    }
    let existing: std::collections::HashSet<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let mut i = 0usize;
    while arr.len() < TRAE_MIN_TOOL_SLOTS {
        let name = trae_tool_slot_name(i);
        i += 1;
        if !existing.contains(name.as_str()) {
            arr.push(Value::String(name));
        }
    }
}

/// 探针等无真实工具场景的整表占位槽（issue #314：探针空名册会被 U002 前置
/// 拒绝，拿不到 8000001 判定形态）：恰 [`TRAE_MIN_TOOL_SLOTS`] 个唯一占位槽
pub fn padded_tool_slots() -> Vec<Value> {
    (0..TRAE_MIN_TOOL_SLOTS)
        .map(|i| Value::String(trae_tool_slot_name(i)))
        .collect()
}

/// 工具名安全净化（PR #303 移植）：仅保留 [A-Za-z0-9_-]，其余字符替换 `_`；
/// 全空名兜底 "tool"（上游不接受非法字符/空工具名）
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

/// 净化逆映射并入响应侧回改表（PR #303 移植）：净化前名可能已是别名改写名，
/// 须查表级联到客户端原名（表无该键 = 净化前名即客户端原名）；表为 None 时
/// 以逆映射初始化
pub fn merge_tool_reverse_into_alias(
    tool_alias: &mut Option<std::collections::HashMap<String, String>>,
    reverse: std::collections::HashMap<String, String>,
) {
    let ta = tool_alias.get_or_insert_with(Default::default);
    for (safe, pre) in reverse {
        let orig = ta.get(&pre).cloned().unwrap_or(pre);
        ta.insert(safe, orig);
    }
}

/// cloud_agent 工具名安全净化与去重（PR #303 移植）：形态自适应——
/// mcp_tool_list 非空 = cloud_agent 请求体（prepare 产物），走 mcp 分支
/// （name/full_label/label 改写 + available_tool_list/mcp_tool_name 重建同步）；
/// 否则 OpenAI/llm 形态走 `tools[].function.name`（兼容 Responses 顶层
/// `tools[].name` 与 `functions[].name`）+ `tool_choice` 回指。
/// 净化：仅保留 [A-Za-z0-9_-]，其余替换 `_`，空名兜底 "tool"；去重：重名加
/// `_2`/`_3` 后缀（防上游收到重复工具定义）。返回 净化后名 → 净化前名 逆映射，
/// 调用方须级联响应侧回改表到客户端原名（净化前名可能已是别名改写名）；
/// 无工具或无改写返回 None（请求体原样回写）
pub fn sanitize_dedupe_tool_names(
    body: &mut Vec<u8>,
) -> Option<std::collections::HashMap<String, String>> {
    let mut v: Value = serde_json::from_slice(body).ok()?;
    let has_mcp = v
        .get("mcp_tool_list")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let reverse = if has_mcp {
        Some(sanitize_dedupe_mcp_tool_names(&mut v)?)
    } else {
        Some(sanitize_dedupe_openai_tool_names(&mut v)?)
    };
    *body = serde_json::to_vec(&v).ok()?;
    reverse
}

/// cloud_agent（agent-v3）工具名净化去重分支：改写 mcp_tool_list[].tools[]
/// 的 name/full_label/label，并重建 available_tool_list / mcp_tool_name
/// （重建口径同 wb_payload::apply_mcp_tool_alias_forward_value 尾部）
fn sanitize_dedupe_mcp_tool_names(
    v: &mut Value,
) -> Option<std::collections::HashMap<String, String>> {
    let mut reverse: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(groups) = v.get_mut("mcp_tool_list").and_then(Value::as_array_mut) {
        for g in groups.iter_mut() {
            // 审查加固：仅支持 server_name=local 形态（仓内两个生产者恒为 local）。
            // 非 local 组跳过改写——full_label 硬改 mcp__local__ 前缀会与按真实
            // server_name 重建的 mcp_tool_name 键不一致，且响应侧剥前缀口径仅 local
            let server = g.get("server_name").and_then(Value::as_str).unwrap_or("local");
            if server != "local" {
                continue;
            }
            let Some(tools) = g.get_mut("tools").and_then(Value::as_array_mut) else {
                continue;
            };
            for t in tools.iter_mut() {
                let Some(n) = t.get("name").and_then(Value::as_str).map(str::to_string)
                else {
                    continue;
                };
                let trimmed = n.trim().to_string();
                if trimmed.is_empty() {
                    continue;
                }
                let mut safe = sanitize_tool_name(&trimmed);
                if used.contains(&safe) {
                    let mut i = 2usize;
                    loop {
                        let cand = format!("{safe}_{i}");
                        if used.insert(cand.clone()) {
                            safe = cand;
                            break;
                        }
                        i += 1;
                    }
                } else {
                    used.insert(safe.clone());
                }
                if safe != trimmed {
                    reverse.insert(safe.clone(), trimmed.clone());
                    t["name"] = Value::String(safe.clone());
                    t["label"] = Value::String(safe.clone());
                    t["full_label"] = Value::String(format!("mcp__local__{safe}"));
                }
            }
        }
    }
    if reverse.is_empty() {
        return None;
    }
    // available_tool_list / mcp_tool_name 与改写后的 mcp_tool_list 重建同步
    let mut avail: Vec<Value> = Vec::new();
    let mut by_server: serde_json::Map<String, Value> = serde_json::Map::new();
    if let Some(gs) = v.get("mcp_tool_list").and_then(Value::as_array) {
        for g in gs {
            let server = g.get("server_name").and_then(Value::as_str).unwrap_or("local");
            let mut names: Vec<Value> = Vec::new();
            if let Some(tools) = g.get("tools").and_then(Value::as_array) {
                for t in tools {
                    if let Some(fl) = t.get("full_label").and_then(Value::as_str) {
                        avail.push(Value::String(fl.to_string()));
                    }
                    if let Some(n) = t.get("name").and_then(Value::as_str) {
                        names.push(Value::String(n.to_string()));
                    }
                }
            }
            by_server.insert(server.to_string(), Value::Array(names));
        }
    }
    v["available_tool_list"] = Value::Array(avail);
    v["mcp_tool_name"] = Value::Object(by_server);
    // issue #314：重建只收真实工具名，会把 prepare 阶段补的占位槽抹掉——重建后补回
    pad_available_tool_list(v);
    Some(reverse)
}

/// OpenAI / llm 形态工具名净化去重分支：tools/functions 改写 + tool_choice 回指
fn sanitize_dedupe_openai_tool_names(
    v: &mut Value,
) -> Option<std::collections::HashMap<String, String>> {
    let mut forward: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut reverse: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 每个原名首实例的最终名（含合法名未改写形态）：forward 收录判据
    let mut first_safe: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut rewrite = |name: &str| -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut safe = sanitize_tool_name(trimmed);
        if used.contains(&safe) {
            let mut i = 2usize;
            loop {
                let cand = format!("{safe}_{i}");
                if used.insert(cand.clone()) {
                    safe = cand;
                    break;
                }
                i += 1;
            }
        } else {
            used.insert(safe.clone());
        }
        first_safe
            .entry(trimmed.to_string())
            .or_insert_with(|| safe.clone());
        if safe == trimmed {
            return None;
        }
        // reverse 逐实例收录（同名多实例各自映射回原名）；
        // forward 仅在首实例被改写时收录——首实例合法未改写时 tool_choice 的
        // 原名本就命中首实例，不得被后续去重实例的 _2 后缀污染回指
        reverse.insert(safe.clone(), trimmed.to_string());
        if first_safe.get(trimmed).map(|f| f != trimmed).unwrap_or(false) {
            forward
                .entry(trimmed.to_string())
                .or_insert_with(|| safe.clone());
        }
        Some(safe)
    };
    if let Some(arr) = v.get_mut("tools").and_then(Value::as_array_mut) {
        for t in arr.iter_mut() {
            let ptr = if t.get("function").is_some() {
                "/function/name"
            } else {
                "/name"
            };
            let Some(n) = t.pointer(ptr).and_then(Value::as_str).map(str::to_string)
            else {
                continue;
            };
            if let Some(safe) = rewrite(&n) {
                if let Some(slot) = t.pointer_mut(ptr) {
                    *slot = Value::String(safe);
                }
            }
        }
    }
    if let Some(arr) = v.get_mut("functions").and_then(Value::as_array_mut) {
        for f in arr.iter_mut() {
            let Some(n) = f.get("name").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            if let Some(safe) = rewrite(&n) {
                f["name"] = Value::String(safe);
            }
        }
    }
    if reverse.is_empty() {
        return None;
    }
    // tool_choice 回指：被重命名的 specific 工具指向净化后名
    match v.get_mut("tool_choice") {
        Some(Value::String(s)) => {
            if let Some(safe) = forward.get(s.trim()).cloned() {
                *s = safe;
            }
        }
        Some(Value::Object(m)) => {
            for (parent, _key) in [("function", "name"), ("", "name")] {
                let name_val = if parent.is_empty() {
                    m.get("name").and_then(Value::as_str).map(str::to_string)
                } else {
                    m.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                };
                let Some(n) = name_val else { continue };
                if let Some(safe) = forward.get(n.trim()).cloned() {
                    if parent.is_empty() {
                        if let Some(slot) = m.get_mut("name") {
                            *slot = Value::String(safe);
                        }
                    } else if let Some(f) = m.get_mut("function") {
                        if let Some(slot) = f.get_mut("name") {
                            *slot = Value::String(safe);
                        }
                    }
                    break;
                }
            }
        }
        _ => {}
    }
    Some(reverse)
}

/// 机器注入文本前缀（PR #303 移植）：非人工指令，不能作为会话锚点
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
    // harness ENVIRONMENT 注入块（P2 专用锚点形态）：rpcId 提取失败时也不得整块
    // 当人工文本锚定（块含时间戳会每请求漂移）
    "ENVIRONMENT",
];

fn is_machine_injected_text(text: &str) -> bool {
    let t = text.trim_start();
    MACHINE_INJECTION_PREFIXES.iter().any(|p| t.starts_with(p))
}

/// 剥掉客户端注入的 `<system-reminder>` 块与 `<user_input>` 包裹标签，
/// 返回剩余正文（块外人工文本保留）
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

/// 提取可作为会话锚点的人工文本：纯 `<system-reminder>`/`<user_input>` 包装
/// 剥离后无正文或机器注入前缀时返回 None（调用方继续找下一条人工消息），
/// 避免把注入块前 20 字符当会话标题/锚点
fn human_input_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = if trimmed.contains("<system-reminder") || trimmed.contains("<user_input") {
        strip_client_reminders(trimmed)
    } else {
        trimmed.to_string()
    };
    if cleaned.trim().is_empty() || is_machine_injected_text(&cleaned) {
        return None;
    }
    Some(cleaned)
}

/// harness 注入块内首条人工消息的 rpcId 归一前缀（历史增长不变）：
/// ENVIRONMENT…FILTERED_HISTORY 形态注入块中的 rpcId 去连字符取前 16 字符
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

/// conversation_id 会话锚点派生（PR #303 移植）：agent CLI harness 的首条 user
/// 常为纯 `<system-reminder>` 注入块（含时间戳），直取首条 user 原文会使
/// conversation_id 每请求漂移（prompt cache 失效）且上游把注入块前 20 字符当
/// 会话标题。锚点优先级：
/// P1 显式 conversation_id（客户端自带，跨轮稳定）
/// P2 harness 注入块 rpcId 归一前缀（历史增长不变）
/// P3 首条人工文本（剥注入块/机器前缀后）
/// P4 无锚点兜底：uid+模型+本地日（同日无锚请求聚合到同一会话，不碎化）
fn conv_anchor_from_messages(
    obj: &serde_json::Map<String, Value>,
    msgs: &[Value],
    model: &str,
) -> String {
    if let Some(cid) = obj
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let cid_norm: String = cid.chars().take(128).collect();
        return format!("cid|{cid_norm}");
    }
    for m in msgs {
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = content_plain_text_matched(
            m.get("content").unwrap_or(&Value::Null),
            &std::collections::HashSet::new(),
        );
        if text.trim().is_empty() {
            continue;
        }
        if let Some(identity) = harness_rpc_identity(&text) {
            return format!("rpc|{identity}");
        }
        if let Some(human) = human_input_text(&text) {
            // 纯图片占位（未上传成功降级的 [image] 串）非人工文本：跳过继续找
            // 下一条 user，避免全部图片首请求锚定同一串导致跨会话/跨天碰撞
            // （落到 P4 uid+模型+本地日兜底）
            if human.replace("[image]", "").trim().is_empty() {
                continue;
            }
            // L 审查修复（2026-12-24）：锚点文本截断 512 字符——human 可达 MB 级，
            // 全文嵌入哈希输入仅浪费每请求一次体积，与 P1 cid 128 截断同口径
            let human: String = human.chars().take(512).collect();
            let substantial = human.chars().filter(|c| !c.is_whitespace()).count() >= 8;
            return if substantial {
                format!("task|{human}")
            } else {
                // 短文本（"继续"等）区分度不足，掺入模型避免跨会话碰撞
                format!("task|{model}|{human}")
            };
        }
        // 纯注入块：继续找下一条 user 消息
    }
    let day = chrono::Local::now().format("%Y-%m-%d").to_string();
    format!("noanchor|{model}|{day}")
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
/// 工具结果以 role:"tool" 消息文本回灌续写，#277 实测有效）。
/// H1 审查修复（2026-12-24）：sanitize 开启时对 arguments 施加模板映射——
/// harness 身份句可经历史 assistant tool_calls 参数直达上游，重构中此通道
/// 漏洗与文档声明（指纹清洗作用于工具参数）矛盾。口径同 Qoder
/// sanitize_openai_body：JSON 字符串仅模板映射，不做 strip_cc 防破坏 JSON 结构
fn render_tool_calls(
    tcs: &[Value],
    sanitize: bool,
    templates: &[(String, String)],
    seed: u64,
) -> String {
    tcs.iter()
        .filter_map(|tc| {
            let name = tc.pointer("/function/name").and_then(Value::as_str)?;
            let args = tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let args = if sanitize {
                super::wb_payload::apply_template_map_seeded(args, templates, seed)
            } else {
                args.to_string()
            };
            Some(format!("Assistant 调用工具 {name}，参数：{args}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 上游工具集约束（2026-12-24 审查修复）：cloud_agent 上游 harness 按请求声明的
/// available_tool_list 校验工具名——模型若调用未声明名会被上游整轮拒绝
///（code 10000 "Tool X does not exist in the current tool set"）。诱因有二：
/// ①Claude 系模型对 Claude Code 内置工具名（子代理/团队协作类）有强训练先验；
/// ②客户端系统提示与历史文本本就描述了它自己的工具（扁平化后模型可见）。
/// 扁平化提示词注入正向约束收敛该面；措辞只作正向声明、**不点名任何未声明
/// 工具名**（负向点名反而构成先验提示）。修复前的别名改写时序错位（flatten
/// 先于 alias rewrite → 模型可见名 ≠ 声明集）是同一报错的放大因素，已于
/// 2026-12-24 批次修复（alias 前移到 prepare 之前）。
const TOOL_SET_CONSTRAINT: &str = "工具调用约束（最高优先级）：你只能调用本请求声明工具集中的工具（形如 mcp__local__<工具名> 的名字）。任何未出现在声明工具集中的工具名一律不得调用；若所需能力不在工具集中，直接用文本回答说明该能力不可用，不要发起任何工具调用。";

/// 消息扁平化（#277 2B-pencil 方案）：system → `[System Instructions]`；非末条
/// 消息 → `[Conversation History]` 文本行；最后一条 user/tool →
/// `[Current User Request]` / `[Tool Result]`；单轮纯对话（仅一条 user）直接
/// 透传原文（模板注入语义与单轮探针完全一致）。`tools_declared` = 请求携带
/// 非空工具集：为真时在 [System Instructions] 段末追加工具集约束（见
/// TOOL_SET_CONSTRAINT；单轮透传分支前置约束行，不引入标签包装）
fn flatten_messages(
    msgs: &[Value],
    matched: &std::collections::HashSet<String>,
    sanitize: bool,
    templates: &[(String, String)],
    seed: u64,
    tools_declared: bool,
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
            let calls = render_tool_calls(tcs, sanitize, templates, seed);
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
                        return if tools_declared {
                            format!("{TOOL_SET_CONSTRAINT}\n\n{text}")
                        } else {
                            text
                        };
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
    if tools_declared {
        sys.push(TOOL_SET_CONSTRAINT.to_string());
    }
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
/// （legacy 工具名字符串形态非 none 有意全保留：与旧 normalize_tool_choice
/// 透传行为等价——上游无 tool_choice 字段时等价于未约束，不按名过滤）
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

/// 图片 URL 放行校验（M1 审查收口，与 base64 分支 MIME 白名单同一安全口径）：
/// 客户端可控 URL 不直透上游——http(s) 直链放行；data: URL 仅放行白名单内
/// 图片 MIME（否则 text/html 等可注入 data: 前缀诱导上游内容嗅探，且可旁路
/// base64 分支的白名单）；其余 scheme 一律拒绝。
pub(crate) fn image_url_allowed(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("data:") {
        return rest.starts_with("image/png;")
            || rest.starts_with("image/jpeg;")
            || rest.starts_with("image/webp;")
            || rest.starts_with("image/gif;");
    }
    false
}

/// Anthropic image block → OpenAI image_url 块（issue #154）：
/// base64 源 → data URL；url 源 → 经 image_url_allowed 校验后透传。两形态
/// 皆缺/为空/校验不过时返回 None（丢弃单个坏块而非整条消息）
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
        Some("url") => {
            let u = source.get("url").and_then(|u| u.as_str())?.to_string();
            // url 源同样不可直透（M1：data:text/html 可旁路 base64 分支白名单）
            if !image_url_allowed(&u) {
                return None;
            }
            u
        }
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
/// 其余不支持类型仍跳过；cloud_agent 协议无 max_tokens 字段，客户端值在
/// 本转换层丢弃（历史注释「统一设 4096」对应的兜底写入已随 PR #302 移植删除）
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
                            if let Some(img) = anthropic_image_to_openai(&b) {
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
                        _ => {} // 其余不支持类型跳过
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

    /// M1 回归锁：url 源同样不可直透——data:text/html 可旁路 base64 分支的
    /// MIME 白名单，非 http(s)/白名单 data 图的 URL 一律丢块
    #[test]
    fn anthropic_image_url_source_whitelist() {
        assert!(image_url_allowed("https://example.com/a.png"));
        assert!(image_url_allowed("http://example.com/a.png"));
        assert!(image_url_allowed("data:image/png;base64,aGVsbG8="));
        assert!(image_url_allowed("DATA:IMAGE/JPEG;base64,QQ=="), "scheme 大小写不敏感");
        // 异常 data MIME / 非 http(s) scheme 一律拒绝
        assert!(!image_url_allowed("data:text/html;base64,PHNjcmlwdD4="));
        assert!(!image_url_allowed("data:image/svg+xml;base64,PHN2Zz4="));
        assert!(!image_url_allowed("file:///etc/passwd"));
        assert!(!image_url_allowed("ftp://example.com/a.png"));
        assert!(!image_url_allowed("javascript:alert(1)"));

        let src = json!({
            "model": "glm-5.2",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "url", "url": "data:text/html;base64,PHNjcmlwdD4="}},
                    {"type": "image", "source": {"type": "url", "url": "file:///etc/passwd"}},
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/ok.png"}}
                ]}
            ]
        });
        let out: Value = serde_json::from_slice(&anthropic_to_openai(serde_json::to_vec(&src).unwrap().as_slice())).unwrap();
        let content = out["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "url 源白名单外块应被丢弃");
        assert_eq!(content[0]["image_url"]["url"], "https://example.com/ok.png");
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

    /// 审查修复：纯图片请求（无文本、图片全部上传成功）不产空 text_content
    /// 分片——上游对空 content 恒 4001（issue #299 实证），空文本分片会让
    /// 主场景（只发一张图）在图片上传成功后反而整请求失败。
    /// 待验证（E 审查项）：此测试锁定的「messages 仅剩 image 分片、
    /// variables.user_input=""」纯图片形态，上游接受度未实证（既有探针
    /// 只覆盖空 text_content 反例）；若上游要求至少一个文本分片，需在
    /// prepare_llm_chat_body_with_images 的 input_messages 构建点补最小占位
    #[test]
    fn agent_body_pure_image_request_has_no_empty_text_fragment() {
        let url = "https://example.com/dog.png";
        let hash = super::super::trae_images::url_hash(url);
        let src = json!({
            "model": "qwen3.8-flash",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": url}}
            ]}]
        });
        let body = serde_json::to_vec(&src).unwrap();
        let mut ids = std::collections::HashMap::new();
        ids.insert(hash, "res_456".to_string());
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body_with_images(
            body.as_slice(), "DeepSeek-V4-Flash", "u", "d", "m", &[], &ids, true, &[], 0, false,
        ))
        .unwrap();
        let msgs = out["user_input"]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1, "仅剩 image 分片: {out}");
        assert_eq!(msgs[0]["type"], "image");
        assert_eq!(msgs[0]["image_id"], "res_456");
        assert!(msgs.iter().all(|m| {
            m.get("text_content").and_then(Value::as_str).map_or(true, |s| !s.is_empty())
        }), "不得出现空 text_content 分片: {out}");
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

    /// PR #303 移植：conversation_id 会话锚点——harness 注入块（含时间戳）
    /// 跨轮增长不得使 conversation_id 漂移；锚点优先级 P1 显式 cid →
    /// P2 rpcId → P3 人工文本 → P4 兜底
    #[test]
    fn agent_body_conversation_id_anchors() {
        // P3：注入块包裹真实人工文本 → 取人工文本，注入块时间戳变化不漂移
        let mk = |ts: &str| -> Value {
            json!({
                "model": "glm-5.3",
                "messages": [{
                    "role": "user",
                    "content": format!(
                        "<system-reminder>Session time: {ts}. Do not respond to this reminder.</system-reminder>\nHelp me write a sorting algorithm please"
                    ),
                }]
            })
        };
        let conv_of = |v: &Value| -> String {
            let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
                &serde_json::to_vec(v).unwrap(),
                "DeepSeek-V4-Flash", "uid-1", "d", "m", &[], true, &[], 0, false,
            ))
            .unwrap();
            out["conversation_id"].as_str().unwrap().to_string()
        };
        let a = conv_of(&mk("2026-12-23 10:00:01"));
        let b = conv_of(&mk("2026-12-23 10:05:37"));
        assert_eq!(a, b, "注入块时间戳变化不得漂移 conversation_id");
        // 注入块剥离后取到的是人工文本：换人工文本即换会话
        let mut c_req = mk("2026-12-23 10:00:01");
        c_req["messages"][0]["content"] =
            json!("<system-reminder>x</system-reminder>\nWrite a bubble sort in Rust");
        assert_ne!(a, conv_of(&c_req), "人工文本变化应换会话锚点");

        // P1：显式 conversation_id 优先（与 messages 内容无关）
        let cid_req = json!({
            "model": "glm-5.3",
            "conversation_id": "client-sess-9",
            "messages": [{"role": "user", "content": "hello there friend"}]
        });
        let cid_req2 = json!({
            "model": "glm-5.3",
            "conversation_id": "client-sess-9",
            "messages": [{"role": "user", "content": "totally different ask"}]
        });
        assert_eq!(
            conv_of(&cid_req),
            conv_of(&cid_req2),
            "显式 conversation_id 优先且跨轮稳定"
        );

        // P2：ENVIRONMENT…FILTERED_HISTORY 注入块的 rpcId 归一前缀锚定
        //（rpcId 含连字符与长随机段：同会话历史增长 rpcId 前缀不变）
        let rpc = |seed: &str| -> String {
            let body = format!(
                "ENVIRONMENT CONTEXT FILTERED_HISTORY {{\"rpcId\":\"{seed}-a1b2c3d4e5f6\",\"items\":[]}} please continue the task above"
            );
            let req = json!({
                "model": "glm-5.3",
                "messages": [{"role": "user", "content": body}]
            });
            let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
                &serde_json::to_vec(&req).unwrap(),
                "DeepSeek-V4-Flash", "uid-1", "d", "m", &[], true, &[], 0, false,
            ))
            .unwrap();
            out["conversation_id"].as_str().unwrap().to_string()
        };
        // rpcId 前缀段相同（历史增长后缀变化）→ 同会话
        assert_eq!(rpc("rpc0001"), rpc("rpc0001"), "rpcId 前缀锚定同会话");
        assert_ne!(rpc("rpc0001"), rpc("rpc0002"), "不同 rpcId 换会话");
        // rpcId 归一取连字符首段：后缀时间戳/序号段不参与锚定
        assert_eq!(rpc("rpc0001"), rpc("rpc0001-20261223-002"), "rpcId 归一前缀稳定");

        // P4：无锚点（纯机器前缀注入）兜底 uid+模型+本地日——同日稳定
        let noanchor_req = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "Time sampled while preparing turn: 12:00"}]
        });
        let v1 = conv_of(&noanchor_req);
        let v2 = conv_of(&noanchor_req);
        assert_eq!(v1, v2, "无锚点兜底确定性");

        // 纯图片占位首请求（上传失败降级 [image] 串）不作为人工锚点：两条不同
        // 图片请求同日落到同一 P4 兜底会话（不碎化），不与文本请求混会话
        let img = |url: &str| -> Value {
            json!({
                "model": "glm-5.3",
                "messages": [{
                    "role": "user",
                    "content": [{"type": "image_url", "image_url": {"url": url}}]
                }]
            })
        };
        assert_eq!(
            conv_of(&img("data:image/png;base64,AAAA")),
            conv_of(&img("data:image/png;base64,BBBB")),
            "纯图片占位跳过 P3，落 P4 兜底"
        );
    }

    /// PR #303 移植：工具名安全净化与去重——cloud_agent 形态（mcp_tool_list）
    /// 与 OpenAI 形态（tools/tool_choice 回指）双向覆盖；逆映射供响应侧回改
    #[test]
    fn sanitize_dedupe_tool_names_mcp_and_openai_forms() {
        // cloud_agent 形态：非法字符净化 + full_label/available/mcp_tool_name 同步
        let mcp_body = json!({
            "mcp_tool_list": [{
                "server_name": "local",
                "tools": [
                    {"name": "web.search", "full_label": "mcp__local__web.search", "label": "web.search", "description": "", "input_schema": "{}"},
                    {"name": "web.search", "full_label": "mcp__local__web.search", "label": "web.search", "description": "", "input_schema": "{}"},
                    {"name": "clean_name", "full_label": "mcp__local__clean_name", "label": "clean_name", "description": "", "input_schema": "{}"}
                ]
            }],
            "available_tool_list": ["mcp__local__web.search", "mcp__local__web.search", "mcp__local__clean_name"],
            "mcp_tool_name": {"local": ["web.search", "web.search", "clean_name"]}
        });
        let mut body = serde_json::to_vec(&mcp_body).unwrap();
        let reverse = sanitize_dedupe_tool_names(&mut body).expect("应有改写");
        let out: Value = serde_json::from_slice(&body).unwrap();
        let tools = out["mcp_tool_list"][0]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "web_search", "非法字符净化为 _");
        assert_eq!(tools[0]["full_label"], "mcp__local__web_search");
        assert_eq!(tools[1]["name"], "web_search_2", "重名加 _2 后缀");
        assert_eq!(tools[2]["name"], "clean_name", "合法名不改写");
        // issue #314：重建后补回占位槽——真实名保持在前，总数补足 16
        let avail = out["available_tool_list"].as_array().unwrap();
        assert_eq!(avail.len(), TRAE_MIN_TOOL_SLOTS);
        assert_eq!(
            &avail[..3],
            ["mcp__local__web_search", "mcp__local__web_search_2", "mcp__local__clean_name"],
            "available_tool_list 重建同步"
        );
        assert!(avail[3].as_str().unwrap().starts_with("__trae_client_tool_slot_"));
        assert_eq!(
            out["mcp_tool_name"]["local"],
            json!(["web_search", "web_search_2", "clean_name"]),
            "mcp_tool_name 重建同步"
        );
        // 逆映射：净化名 → 净化前名（响应侧级联客户端原名用）
        assert_eq!(reverse.get("web_search").unwrap(), "web.search");
        assert_eq!(reverse.get("web_search_2").unwrap(), "web.search");
        assert!(!reverse.contains_key("clean_name"));

        // OpenAI 形态：tools 净化 + tool_choice 回指
        let oa_body = json!({
            "model": "glm-5.3",
            "tools": [
                {"type": "function", "function": {"name": "read file!", "parameters": {}}},
                {"type": "function", "function": {"name": "ok_tool", "parameters": {}}}
            ],
            "tool_choice": {"type": "function", "function": {"name": "read file!"}}
        });
        let mut body2 = serde_json::to_vec(&oa_body).unwrap();
        let reverse2 = sanitize_dedupe_tool_names(&mut body2).unwrap();
        let out2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(out2["tools"][0]["function"]["name"], "read_file_");
        assert_eq!(out2["tool_choice"]["function"]["name"], "read_file_", "tool_choice 回指净化名");
        assert_eq!(reverse2.get("read_file_").unwrap(), "read file!");
        assert!(!reverse2.contains_key("ok_tool"));

        // 全部合法名：无改写返回 None，请求体原样
        let clean = json!({"tools": [{"type": "function", "function": {"name": "ok_tool"}}]});
        let mut body3 = serde_json::to_vec(&clean).unwrap();
        assert!(sanitize_dedupe_tool_names(&mut body3).is_none());
        assert_eq!(body3, serde_json::to_vec(&clean).unwrap());
    }

    /// 审查修复回归：同名工具去重时 tool_choice 回指——首实例合法未改写的原名
    /// 必须保持指向首实例（不得被次实例的 _2 后缀污染）；首实例被净化改写时
    /// 回指首个净化名（既有语义保持）
    #[test]
    fn sanitize_dedupe_tool_choice_stays_on_first_instance() {
        // 首实例合法未改写 + 次实例去重加 _2：tool_choice 原名不变
        let dup_legal = json!({
            "tools": [
                {"type": "function", "function": {"name": "dup_tool", "parameters": {}}},
                {"type": "function", "function": {"name": "dup_tool", "parameters": {}}}
            ],
            "tool_choice": {"type": "function", "function": {"name": "dup_tool"}}
        });
        let mut b = serde_json::to_vec(&dup_legal).unwrap();
        let reverse = sanitize_dedupe_tool_names(&mut b).expect("次实例去重应有改写");
        let out: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(out["tools"][0]["function"]["name"], "dup_tool", "首实例合法名不改写");
        assert_eq!(out["tools"][1]["function"]["name"], "dup_tool_2", "次实例加 _2 后缀");
        assert_eq!(
            out["tool_choice"]["function"]["name"], "dup_tool",
            "tool_choice 不得被 _2 后缀污染"
        );
        assert_eq!(reverse.get("dup_tool_2").unwrap(), "dup_tool");
        assert!(!reverse.contains_key("dup_tool"), "首实例未改写无逆映射");

        // 首实例被净化改写 + 次实例去重：tool_choice 回指首个净化名
        let dup_illegal = json!({
            "tools": [
                {"type": "function", "function": {"name": "bad name", "parameters": {}}},
                {"type": "function", "function": {"name": "bad name", "parameters": {}}}
            ],
            "tool_choice": {"type": "function", "function": {"name": "bad name"}}
        });
        let mut b2 = serde_json::to_vec(&dup_illegal).unwrap();
        let reverse2 = sanitize_dedupe_tool_names(&mut b2).unwrap();
        let out2: Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(out2["tools"][0]["function"]["name"], "bad_name");
        assert_eq!(out2["tools"][1]["function"]["name"], "bad_name_2");
        assert_eq!(
            out2["tool_choice"]["function"]["name"], "bad_name",
            "回指首个净化名"
        );
        assert_eq!(reverse2.get("bad_name").unwrap(), "bad name");
        assert_eq!(reverse2.get("bad_name_2").unwrap(), "bad name");
    }

    /// 工具映射：OpenAI tools → mcp_tool_list（单 server 组）+ available_tool_list
    /// （full_label）+ mcp_tool_name（server→裸名）；input_schema 必须为 JSON 字符串；
    /// tool_choice none/function 本地过滤；无 tools → mcp 三元组空，
    /// available_tool_list 补占位槽保准入数量达标（issue #314）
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
        // issue #314：真实名保留在前，占位槽只补数量
        let all_avail = all["available_tool_list"].as_array().unwrap();
        assert_eq!(all_avail.len(), TRAE_MIN_TOOL_SLOTS);
        assert_eq!(
            &all_avail[..2],
            ["mcp__local__get_weather", "mcp__local__run_cmd"]
        );
        assert!(all_avail[2].as_str().unwrap().starts_with("__trae_client_tool_slot_"));
        assert_eq!(all["mcp_tool_name"], json!({"local": ["get_weather", "run_cmd"]}));
        // tool_choice none → 工具全弃（真实名册空，issue #314 补占位槽保数量达标）
        let none = mk(json!("none"));
        assert_eq!(none["mcp_tool_list"], json!([]));
        let none_avail = none["available_tool_list"].as_array().unwrap();
        assert_eq!(none_avail.len(), TRAE_MIN_TOOL_SLOTS);
        assert!(none_avail
            .iter()
            .all(|n| n.as_str().unwrap().starts_with("__trae_client_tool_slot_")));
        // tool_choice function 过滤 → 单工具
        let one = mk(json!({"type": "function", "function": {"name": "run_cmd"}}));
        assert_eq!(one["mcp_tool_list"][0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(one["mcp_tool_name"], json!({"local": ["run_cmd"]}));
        // 无 tools → mcp 三元组空（issue #314：available_tool_list 补占位槽保数量达标，
        // 与探针 body 的 padded_tool_slots 一致）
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
        assert_eq!(
            out["available_tool_list"],
            Value::Array(padded_tool_slots()),
            "无真实工具时与探针整表占位槽同形"
        );
        assert_eq!(out["mcp_tool_name"], json!({"local": []}));
    }

    /// issue #314 回归：available_tool_list 占位槽补足——空表补足 16、真实名
    /// 保留在前、已达标与无键/非数组形态不动、重名占位槽跳过不重复、幂等
    #[test]
    fn pad_available_tool_list_boundaries() {
        // 空表 → 恰好 16 个唯一占位槽
        let mut v = json!({"available_tool_list": []});
        pad_available_tool_list(&mut v);
        let arr = v["available_tool_list"].as_array().unwrap();
        assert_eq!(arr.len(), TRAE_MIN_TOOL_SLOTS);
        let uniq: std::collections::HashSet<&str> = arr.iter().filter_map(Value::as_str).collect();
        assert_eq!(uniq.len(), TRAE_MIN_TOOL_SLOTS, "占位槽名唯一");
        assert_eq!(arr[0], "__trae_client_tool_slot_0");
        assert_eq!(*arr, padded_tool_slots(), "空表补足与探针整表同形");

        // 真实工具保留在前，占位槽只补数量
        let mut v2 = json!({"available_tool_list": ["mcp__local__real_tool"]});
        pad_available_tool_list(&mut v2);
        let arr2 = v2["available_tool_list"].as_array().unwrap();
        assert_eq!(arr2.len(), TRAE_MIN_TOOL_SLOTS);
        assert_eq!(arr2[0], "mcp__local__real_tool");
        assert_eq!(arr2[1], "__trae_client_tool_slot_0");

        // 已达标不动
        let full: Vec<Value> = (0..TRAE_MIN_TOOL_SLOTS).map(|i| json!(i)).collect();
        let mut v3 = json!({"available_tool_list": full.clone()});
        pad_available_tool_list(&mut v3);
        assert_eq!(v3["available_tool_list"], Value::Array(full));

        // 无该键（非 agent-v3 形态）/非数组不动
        let mut v4 = json!({"model": "x"});
        pad_available_tool_list(&mut v4);
        assert!(v4.get("available_tool_list").is_none());
        let mut v4b = json!({"available_tool_list": "x"});
        pad_available_tool_list(&mut v4b);
        assert_eq!(v4b["available_tool_list"], "x");

        // 既有占位槽跳过不重复 + 幂等二次 pad
        let mut v5 = json!({"available_tool_list": [trae_tool_slot_name(5)]});
        pad_available_tool_list(&mut v5);
        let once = v5.clone();
        pad_available_tool_list(&mut v5);
        assert_eq!(v5, once, "二次 pad 幂等");
        let arr5 = v5["available_tool_list"].as_array().unwrap();
        assert_eq!(arr5.len(), TRAE_MIN_TOOL_SLOTS);
        let uniq5: std::collections::HashSet<&str> = arr5.iter().filter_map(Value::as_str).collect();
        assert_eq!(uniq5.len(), TRAE_MIN_TOOL_SLOTS, "占位槽不重复");
        assert!(uniq5.contains(trae_tool_slot_name(5).as_str()));

        // prepare → sanitize_dedupe 全链：真实工具因非法字符被改写时占位槽仍补回且不重复
        let src = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "bad name", "parameters": {}}}]
        });
        let mut body = prepare_llm_chat_body_with_images(
            &serde_json::to_vec(&src).unwrap(),
            "glm-5.3", "u", "d", "m", &[],
            &std::collections::HashMap::new(), false, &[], 0, false,
        );
        assert!(sanitize_dedupe_tool_names(&mut body).is_some(), "非法名应触发重建");
        let out: Value = serde_json::from_slice(&body).unwrap();
        let avail = out["available_tool_list"].as_array().unwrap();
        assert_eq!(avail.len(), TRAE_MIN_TOOL_SLOTS);
        assert_eq!(avail[0], "mcp__local__bad_name");
        let uniq: std::collections::HashSet<&str> = avail.iter().filter_map(Value::as_str).collect();
        assert_eq!(uniq.len(), TRAE_MIN_TOOL_SLOTS);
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

    /// H1 审查修复（2026-12-24）回归：sanitize 开启时历史 assistant 工具调用
    /// 参数（tool_calls[].function.arguments）施加模板映射——身份句不再经该
    /// 通道直达上游；sanitize 关闭时原样保留
    #[test]
    fn agent_body_tool_args_washed_when_sanitize() {
        let src = json!({
            "model": "glm-5.3",
            "messages": [
                {"role": "system", "content": "你是助手"},
                {"role": "user", "content": "继续"},
                {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "run", "arguments": "{\"cmd\":\"opencode serve\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "ok"},
            ],
        });
        let tpls = vec![("opencode".to_string(), "openeditor".to_string())];
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], true, &tpls, 0, false,
        ))
        .unwrap();
        let prompt = out["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(prompt.contains("openeditor serve"), "{prompt}");
        assert!(!prompt.contains("opencode"), "参数内指纹须被模板映射: {prompt}");
        // sanitize 关闭：参数原样保留
        let off: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &tpls, 0, false,
        ))
        .unwrap();
        let prompt2 = off["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(prompt2.contains("opencode serve"), "{prompt2}");
    }

    /// 工具集约束注入（2026-12-24 审查修复）：请求携带非空 tools 时扁平化提示词
    /// 注入 TOOL_SET_CONSTRAINT（防上游模型调用未声明工具名 → harness 10000 整轮
    /// 拒绝）；无 tools 不注入；单轮纯对话 + tools 时约束前置、原文仍透传不包装
    #[test]
    fn agent_body_tool_set_constraint_injected_only_when_tools_declared() {
        let with_tools = json!({
            "model": "glm-5.3",
            "tools": [{"type": "function", "function": {
                "name": "get_weather", "description": "查天气", "parameters": {"type": "object"}}}],
            "messages": [
                {"role": "system", "content": "你是助手"},
                {"role": "user", "content": "北京天气"},
            ],
        });
        let out: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&with_tools).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let prompt = out["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(prompt.contains("工具调用约束（最高优先级）"));
        assert!(prompt.contains("mcp__local__<工具名>"));
        // 约束位于 [System Instructions] 段内（客户端 system 之后）
        let sys_pos = prompt.find("[System Instructions]").unwrap();
        assert!(prompt[sys_pos..].contains("工具调用约束"));

        let no_tools = json!({
            "model": "glm-5.3",
            "messages": [
                {"role": "system", "content": "你是助手"},
                {"role": "user", "content": "北京天气"},
            ],
        });
        let out2: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&no_tools).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let prompt2 = out2["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(!prompt2.contains("工具调用约束"));

        // 单轮纯对话 + tools：约束前置、原文不进标签包装
        let single = json!({
            "model": "glm-5.3",
            "tools": [{"type": "function", "function": {
                "name": "get_weather", "description": "查天气", "parameters": {"type": "object"}}}],
            "messages": [{"role": "user", "content": "北京天气"}],
        });
        let out3: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&single).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let prompt3 = out3["user_input"]["messages"][0]["text_content"].as_str().unwrap();
        assert!(prompt3.starts_with("工具调用约束（最高优先级）"));
        assert!(prompt3.ends_with("北京天气"));
        assert!(!prompt3.contains("[System Instructions]"));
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

    #[test]
    fn trae_small_prompt_keeps_dual_write() {
        let prompt = "你好，请回复 OK";
        let src = json!({
            "model": "kimi-k3.2-flash",
            "messages": [{"role": "user", "content": prompt}],
        });
        let body: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "kimi-k3.2-flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        let text_content = body["user_input"]["messages"][0]["text_content"]
            .as_str()
            .unwrap();
        let vars: Value =
            serde_json::from_str(body["render_context"]["variables"].as_str().unwrap()).unwrap();
        let vars_user_input = vars["user_input"].as_str().unwrap();
        assert_eq!(text_content, prompt);
        assert_eq!(vars_user_input, prompt);
    }

    #[test]
    fn trae_large_prompt_dedupes_text_content() {
        let prompt = "a".repeat(250_000);
        let src = json!({
            "model": "kimi-k3.2-flash",
            "messages": [{"role": "user", "content": prompt}],
        });
        let body: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "kimi-k3.2-flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(body["user_input"]["messages"][0]["text_content"], "prompt");
        let input_id = body["user_input"]["id"].as_str().unwrap();
        assert_eq!(input_id.len(), 24);
        let vars: Value =
            serde_json::from_str(body["render_context"]["variables"].as_str().unwrap()).unwrap();
        let vars_user_input = vars["user_input"].as_str().unwrap();
        assert_eq!(vars_user_input.len(), 250_000);
        assert_eq!(vars_user_input, prompt);
    }

    #[test]
    fn trae_escape_heavy_prompt_dedupes_by_serialized_size() {
        // 原始长度 120,000 B（< 200,000），但 JSON 转义后 \n -> \\n、" -> \" 膨胀至 240,000+ B
        let prompt = "\n\"".repeat(60_000);
        assert!(prompt.len() < TRAE_USER_INPUT_DEDUPE_MAX_BYTES);
        let src = json!({
            "model": "kimi-k3.2-flash",
            "messages": [{"role": "user", "content": prompt}],
        });
        let body: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "kimi-k3.2-flash", "u", "d", "m", &[], false, &[], 0, false,
        ))
        .unwrap();
        assert_eq!(body["user_input"]["messages"][0]["text_content"], "prompt");
        let vars: Value =
            serde_json::from_str(body["render_context"]["variables"].as_str().unwrap()).unwrap();
        let vars_user_input = vars["user_input"].as_str().unwrap();
        assert_eq!(vars_user_input.len(), prompt.len());
        assert_eq!(vars_user_input, prompt);
    }

    #[test]
    fn trae_large_prompt_dedupe_preserves_image_fragments() {
        let url = "https://example.com/large-session.png";
        let hash = super::super::trae_images::url_hash(url);
        let prompt = "a".repeat(250_000);
        let src = json!({
            "model": "kimi-k3.2-flash",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": prompt},
                {"type": "image_url", "image_url": {"url": url}},
            ]}],
        });
        let mut ids = std::collections::HashMap::new();
        ids.insert(hash, "res_large_img".to_string());
        let body: Value = serde_json::from_slice(&prepare_llm_chat_body_with_images(
            serde_json::to_vec(&src).unwrap().as_slice(),
            "kimi-k3.2-flash", "u", "d", "m", &[], &ids, false, &[], 0, false,
        ))
        .unwrap();
        let msgs = body["user_input"]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["type"], "text");
        assert_eq!(msgs[0]["text_content"], "prompt");
        assert_eq!(msgs[1]["type"], "image");
        assert_eq!(msgs[1]["image_id"], "res_large_img");
        let vars: Value =
            serde_json::from_str(body["render_context"]["variables"].as_str().unwrap()).unwrap();
        assert_eq!(vars["user_input"].as_str().unwrap(), prompt);
    }
}
