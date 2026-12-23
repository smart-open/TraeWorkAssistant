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

/// OpenAI 请求体 → llm_utils_chat 请求体改写
/// llm_utils_chat 消耗通用积分(product_id 208)
/// `models` 为同步落库的模型目录（查表定 function，热路径有缓存）
/// `sanitize`：指纹清洗开关（沿用全局 wb_sanitize，issue #57——Trae 池此前
/// 从不清洗，客户端 harness 身份句原样透传上游，进入风控名单即全量 11128）
/// `templates`：热更新的指纹改写规则表（load_templates）
/// `variant_seed`：多候选改写种子（issue #122 方案 C1，wb_payload::variant_seed
/// 生成——会话键+请求时间戳绑定请求、attempt 随换号轮换递增）；`aggressive`：
/// 激进清洗开关（issue #122 方案 C2，空完成换号重试/池级指纹拦截 TTL 内为
/// true，追加短前缀规则兜未知身份句变体；sanitize 关闭时不生效）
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
    let obj_mut = match obj.as_object_mut() {
        Some(m) => m,
        None => return src.to_vec(),
    };

    // messages content string → [{type:text, text:...}]
    if let Some(msgs) = obj_mut.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for mi in msgs.iter_mut() {
            if let Some(m) = mi.as_object_mut() {
                let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("").to_string();

                // assistant tool_calls: function → function_call
                if role == "assistant" {
                    if let Some(tcs) = m.get_mut("tool_calls").and_then(|t| t.as_array_mut()) {
                        // 指纹清洗：function arguments 为 JSON 字符串，仅模板映射
                        //（此时尚未改名 function → function_call，先清洗再改名）
                        if sanitize {
                            for tc in tcs.iter_mut() {
                                if let Some(Value::String(args)) =
                                    tc.pointer_mut("/function/arguments")
                                {
                                    *args = super::wb_payload::apply_template_map_seeded(
                                        args, templates, variant_seed,
                                    );
                                }
                            }
                        }
                        let kept: Vec<Value> = tcs
                            .iter_mut()
                            .filter_map(|tc| {
                                let tcm = tc.as_object_mut()?;
                                if let Some(fn_val) = tcm.remove("function") {
                                    tcm.insert("function_call".into(), fn_val);
                                }
                                let has_name = tcm
                                    .get("function_call")
                                    .and_then(|fc| fc.get("name"))
                                    .and_then(|n| n.as_str())
                                    .map(|s| !s.trim().is_empty())
                                    .unwrap_or(false);
                                if has_name { Some(tc.clone()) } else { None }
                            })
                            .collect();
                        if kept.is_empty() {
                            m.remove("tool_calls");
                        } else {
                            *tcs = kept;
                        }
                    }
                }

                // content string → array
                if let Some(content) = m.get("content") {
                    if let Some(s) = content.as_str() {
                        m.insert(
                            "content".into(),
                            json!([{ "type": "text", "text": s }]),
                        );
                    }
                }
                // 指纹清洗：文本块 strip_cc + 模板映射
                if sanitize {
                    if let Some(content) = m.get_mut("content") {
                        sanitize_content(content, templates, variant_seed);
                    }
                }
            }
        }
    }

    // model → config_name + model_name (大小写不敏感，规范化为 Trae 客户端使用的标准名称)
    let model = obj_mut
        .get("model")
        .and_then(|m| m.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_model.to_string());
    let (config_name, model_name): (std::borrow::Cow<str>, std::borrow::Cow<str>) =
        match model_config(&model) {
            Some((c, m)) => (c.into(), m.into()),
            None => {
                // 未收录模型（官方新上架等）原样透传：实证规律
                // model_name = config_name__dev（solo_agent/solo_work_lite 位均成立，
                // 仅 deepseek-v4.1-flash 例外且已有显式映射）
                let c = model.trim();
                (c.into(), format!("{c}__dev").into())
            }
        };

    // normalize tool_choice and tools (reuse existing logic)
    normalize_tool_choice(obj_mut);
    normalize_tools(obj_mut);

    // 指纹清洗：工具描述仅模板映射（客户端 harness 常在工具描述注入身份痕迹）
    if sanitize {
        if let Some(tools) = obj_mut.get_mut("tools").and_then(|t| t.as_array_mut()) {
            for tool in tools.iter_mut() {
                if let Some(Value::String(desc)) =
                    tool.pointer_mut("/function/description")
                {
                    *desc = super::wb_payload::apply_template_map_seeded(
                        desc, templates, variant_seed,
                    );
                }
            }
        }
    }

    // 添加 llm_utils_chat 必需字段
    obj_mut.insert("config_name".into(), json!(config_name));
    obj_mut.insert("model_name".into(), json!(model_name));
    obj_mut.insert("stream".into(), json!(true));
    // 部分客户端内置模型仅在 solo_agent 下可用（实测），按模型分发 function：
    // 同步落库的来源视图优先（官方新上架免改代码），表内无视图时回退硬编码
    let function = super::models_sync::function_for_model_in(models, &model.to_lowercase());
    obj_mut.insert("function".into(), json!(function));
    // max_tokens：尊重客户端显式值（含 Anthropic max_tokens 透传，P2 修复），
    // 缺省兜底 4096（上游必需字段）
    let max_tokens = obj_mut
        .get("max_tokens")
        .or_else(|| obj_mut.get("max_completion_tokens"))
        .cloned()
        .filter(|v| v.as_u64().map_or(false, |n| n > 0))
        .unwrap_or_else(|| json!(4096));
    obj_mut.insert("max_tokens".into(), max_tokens);
    obj_mut.insert("conversation_id".into(), json!(gen_uuid_like()));
    obj_mut.insert("user_id".into(), json!(uid));
    obj_mut.insert("session_id".into(), json!(gen_uuid_like()));
    obj_mut.insert("device_id".into(), json!(device_id));
    obj_mut.insert("machine_id".into(), json!(machine_id));
    obj_mut.insert("project_id".into(), json!(gen_uuid_like()));
    obj_mut.insert("workspace_id".into(), json!("e04cdd"));
    // prompt_max_tokens：固定 168000（dev 通道实测值，issue #31）。
    // 2026-09-26 真机实证矩阵（issue #38 复测链路）：
    //   is_max_mode:true + prompt_max_tokens:168000 → 200 ✅
    //   is_max_mode:true + 省略该字段              → 4001（上游必填）
    //   is_max_mode:true + prompt_max_tokens:1M    → 4001（上游拒绝 1M 值）
    // 1M 兑现已验证：`-max` 通路（注入 is_max_mode:true + 本字段 168000）实测
    // 180051 prompt_tokens（>168000）HTTP 200——Max Mode 下该字段不钳制实际上下文，
    // 1M 窗口由上游内部决策，网关侧固定 168000 即可
    obj_mut.insert("prompt_max_tokens".into(), json!(168_000));
    obj_mut.insert("mode".into(), json!("FunctionCall"));
    obj_mut.insert("ide_version".into(), json!(super::IDE_VERSION));
    obj_mut.insert("ide_version_code".into(), json!(super::IDE_VERSION_CODE));
    obj_mut.insert("app_id".into(), json!(super::APP_ID));
    obj_mut.insert("package_type".into(), json!("stable_cn"));

    serde_json::to_vec(&obj).unwrap_or_else(|_| src.to_vec())
}

// ==================== cloud_agent（create_agent_task）请求体 ====================
// Trae CN 3.4.x 起官方客户端改走 cloud_agent 通道；旧 llm_utils_chat 对新版
// 账号/请求体普遍返回限流或 4011。以下构造与官方客户端同形的请求体：
//   - 模型映射 config_name（=模型名）/ model_name（config__dev，Max Mode 用 __max）
//   - messages 扁平化进 render_context.variables.user_input（cloud_agent 不按
//     conversation_id 自动保留历史，system/历史/tool 结果由网关侧拼进文本）
//   - OpenAI tools[] → mcp_tool_list / available_tool_list / mcp_tool_name
// 返回体直接交 make_upstream_request 发送到 EP_AGENT_TASK。
pub fn prepare_cloud_agent_body(
    src: &[u8],
    default_model: &str,
    uid: &str,
    device_id: &str,
    models: &[super::models_sync::ModelOption],
    image_ids: &std::collections::HashMap<String, String>,
    sanitize: bool,
    templates: &[(String, String)],
    variant_seed: u64,
    aggressive: bool,
) -> Vec<u8> {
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
    let Some(obj_mut) = obj.as_object_mut() else {
        return src.to_vec();
    };

    let model = obj_mut
        .get("model")
        .and_then(|m| m.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_model.to_string());
    let is_max = obj_mut
        .get("is_max_mode")
        .and_then(|v| v.as_bool().or_else(|| v.as_u64().map(|n| n == 1)))
        .unwrap_or(false);
    let (config_name, base_model_name): (String, String) = match model_config(&model) {
        Some((c, m)) => (c.to_string(), m.to_string()),
        None => {
            let c = model.trim().to_string();
            (c.clone(), format!("{c}__dev"))
        }
    };
    let model_name = if is_max {
        base_model_name
            .strip_suffix("__dev")
            .map(|s| format!("{s}__max"))
            .unwrap_or_else(|| base_model_name.clone())
    } else {
        base_model_name.clone()
    };
    let function = super::models_sync::function_for_model_in(models, &model.to_lowercase());

    // ── 消息扁平化 ──
    let msgs: Vec<Value> = obj_mut
        .get("messages")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    let image_refs = super::trae_images::image_refs_from_messages(&msgs);
    let matched_hashes: std::collections::HashSet<String> = image_refs
        .iter()
        .filter(|(h, _)| image_ids.get(h).map_or(false, |id| !id.is_empty()))
        .map(|(h, _)| h.clone())
        .collect();
    let mut systems: Vec<String> = Vec::new();
    let mut chat_msgs: Vec<&Value> = Vec::new();
    for m in &msgs {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
        if role == "system" || role == "developer" {
            let mut t = cloud_content_text(m.get("content"), &matched_hashes);
            if sanitize {
                t = sanitize_text(&t, templates, variant_seed);
            }
            if !t.is_empty() {
                systems.push(t);
            }
        } else {
            chat_msgs.push(m);
        }
    }
    let user_input: String = if systems.is_empty()
        && chat_msgs.len() == 1
        && chat_msgs[0].get("role").and_then(|r| r.as_str()) == Some("user")
    {
        let mut t = cloud_content_text(chat_msgs[0].get("content"), &matched_hashes);
        if sanitize {
            t = sanitize_text(&t, templates, variant_seed);
        }
        t
    } else {
        let last_user = chat_msgs
            .iter()
            .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"));
        let mut sections: Vec<String> = Vec::new();
        if !systems.is_empty() {
            sections.push(format!("[System Instructions]\n{}", systems.join("\n")));
        }
        let render = |m: &Value| -> String {
            cloud_message_line(m, sanitize, templates, variant_seed, &matched_hashes)
        };
        let hist_end = last_user.unwrap_or(chat_msgs.len());
        let hist: Vec<String> = chat_msgs[..hist_end].iter().map(|m| render(m)).filter(|s| !s.is_empty()).collect();
        if !hist.is_empty() {
            sections.push(format!("[Conversation History]\n{}", hist.join("\n")));
        }
        if let Some(pos) = last_user {
            let cur: Vec<String> = chat_msgs[pos..].iter().map(|m| render(m)).filter(|s| !s.is_empty()).collect();
            if !cur.is_empty() {
                sections.push(format!("[Current User Request]\n{}", cur.join("\n")));
            }
        }
        sections.join("\n\n")
    };

    // ── 工具定义映射 ──
    let mut mcp_tools: Vec<Value> = Vec::new();
    let mut available_tool_list: Vec<String> = Vec::new();
    let mut mcp_names: Vec<String> = Vec::new();
    if let Some(tools) = obj_mut.get("tools").and_then(|t| t.as_array()) {
        for t in tools {
            let f = match t.get("function") {
                Some(f) if f.is_object() => f,
                _ => t,
            };
            let name = f
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let mut desc = f
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if sanitize {
                desc = super::wb_payload::apply_template_map_seeded(&desc, templates, variant_seed);
            }
            let schema = match f.get("parameters") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".into()),
                None => "{}".into(),
            };
            let full_label = format!("mcp__local__{name}");
            available_tool_list.push(full_label.clone());
            mcp_names.push(name.clone());
            mcp_tools.push(json!({
                "name": name,
                "full_label": full_label,
                "label": name,
                "description": desc,
                "input_schema": schema,
            }));
        }
    }
    let mcp_tool_list = if mcp_tools.is_empty() {
        json!([])
    } else {
        json!([{
            "server_name": "local",
            "server_label": "local",
            "description": "local tools",
            "tools": mcp_tools,
        }])
    };
    let mcp_tool_name = if mcp_names.is_empty() {
        json!({})
    } else {
        json!({ "local": mcp_names })
    };

    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let vars = json!({
        "user_input": user_input,
        "date": date,
        "workspace_path": "",
    });
    let vars_str = serde_json::to_string(&vars).unwrap_or_else(|_| "{}".into());
    let input_id = gen_uuid_like();
    let mut input_messages: Vec<Value> = vec![json!({ "type": "text", "text_content": user_input })];
    for (hash, _) in &image_refs {
        if let Some(id) = image_ids.get(hash) {
            if !id.is_empty() {
                input_messages.push(json!({ "type": "image", "image_id": id }));
            }
        }
    }
    let body = json!({
        "conversation_id": gen_uuid_like(),
        "session_id": gen_uuid_like(),
        "user_id": uid,
        "agent_type": function,
        "agent_id": function,
        "agent_name": function,
        "config_name": config_name,
        "model_name": model_name,
        "function": function,
        "config_source": 1,
        "agent_version": super::AGENT_VERSION,
        "mode_type": 0,
        "access_type": 1,
        "device_id": device_id,
        "ide_version": super::IDE_VERSION,
        "user_input": {
            "id": input_id,
            "messages": input_messages,
        },
        "render_context": { "variables": vars_str },
        "available_tool_list": available_tool_list,
        "mcp_tool_list": mcp_tool_list,
        "mcp_tool_name": mcp_tool_name,
    });
    serde_json::to_vec(&body).unwrap_or_else(|_| src.to_vec())
}

/// content（字符串或文本块数组）→ 纯文本；图片降级为文本占位/外链
fn cloud_content_text(content: Option<&Value>, matched: &std::collections::HashSet<String>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<String> = Vec::new();
            for b in blocks {
                match b.get("type").and_then(|t| t.as_str()) {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                            parts.push(t.to_string());
                        }
                    }
                    Some("image_url") | Some("input_image") | Some("image") => {
                        if let Some(url) = super::trae_images::image_block_url(b) {
                            let h = super::trae_images::url_hash(&url);
                            if !matched.contains(&h) {
                                // 未上传成功的图片保留文本占位；已上传的由 user_input 的 image 分片承载
                                parts.push("[image]".to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join("")
        }
        _ => String::new(),
    }
}

/// 单条消息 → 扁平化文本行（assistant 的 tool_calls 与 tool 结果以文本保留）
fn cloud_message_line(
    m: &Value,
    sanitize: bool,
    templates: &[(String, String)],
    seed: u64,
    matched: &std::collections::HashSet<String>,
) -> String {
    let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
    let mut text = cloud_content_text(m.get("content"), matched);
    if sanitize {
        text = sanitize_text(&text, templates, seed);
    }
    match role {
        "assistant" => {
            let mut out = String::new();
            if !text.is_empty() {
                out.push_str(&format!("assistant: {text}"));
            }
            if let Some(tcs) = m.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tcs {
                    let name = tc
                        .pointer("/function/name")
                        .or_else(|| tc.pointer("/function_call/name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut args = tc
                        .pointer("/function/arguments")
                        .or_else(|| tc.pointer("/function_call/arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if sanitize {
                        args = super::wb_payload::apply_template_map_seeded(&args, templates, seed);
                    }
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&format!("assistant tool_call name={name} arguments={args}"));
                }
            }
            if out.is_empty() {
                out.push_str("assistant: (empty)");
            }
            out
        }
        "tool" | "function" => {
            let id = m
                .get("tool_call_id")
                .or_else(|| m.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            format!("tool result ({id}): {text}")
        }
        "user" => format!("user: {text}"),
        other => format!("{other}: {text}"),
    }
}

fn normalize_tool_choice(obj: &mut serde_json::Map<String, Value>) {
    let suppress = |obj: &mut serde_json::Map<String, Value>| {
        obj.remove("tools");
        obj.remove("functions");
    };
    let tc = match obj.remove("tool_choice") {
        Some(v) => v,
        None => return,
    };
    match tc {
        Value::String(s) => {
            if s.trim().eq_ignore_ascii_case("none") {
                suppress(obj);
            } else {
                obj.insert("tool_choice".into(), Value::String(s));
            }
        }
        Value::Object(map) => {
            let typ = map
                .get("type")
                .and_then(|t| t.as_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            match typ.as_str() {
                "none" => suppress(obj),
                "auto" | "required" => {
                    obj.insert("tool_choice".into(), Value::String(typ));
                }
                "function" => {
                    let name = map
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .or_else(|| map.get("name").and_then(|n| n.as_str()))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "auto".to_string());
                    obj.insert("tool_choice".into(), Value::String(name));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn normalize_tools(obj: &mut serde_json::Map<String, Value>) {
    let raw = match obj.get_mut("tools") {
        Some(v) => v,
        None => return,
    };
    let list = match raw.as_array_mut() {
        Some(a) => a,
        None => return,
    };
    if list.is_empty() {
        obj.remove("tools");
        return;
    }
    let mut out = Vec::new();
    for item in list.iter_mut() {
        let t = match item.as_object_mut() {
            Some(o) => o,
            None => continue,
        };
        let fn_obj = match t.get_mut("function").and_then(|f| f.as_object_mut()) {
            Some(o) => o,
            None => continue,
        };
        // parameters object → JSON string
        if let Some(params) = fn_obj.get("parameters") {
            if params.is_object() {
                if let Ok(s) = serde_json::to_string(params) {
                    fn_obj.insert("parameters".into(), Value::String(s));
                }
            }
        }
        out.push(item.clone());
    }
    if out.is_empty() {
        obj.remove("tools");
    } else {
        *raw = Value::Array(out);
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
        // dev 请求：168000
        let dev = mk(Value::Null);
        assert_eq!(dev["prompt_max_tokens"], 168_000);
        // Max Mode（布尔 true / 数值 1）：字段保留到上游，prompt_max_tokens 不变
        let max = mk(json!(true));
        assert_eq!(max["prompt_max_tokens"], 168_000);
        assert_eq!(max["is_max_mode"], true);
        let legacy = mk(json!(1));
        assert_eq!(legacy["prompt_max_tokens"], 168_000);
        assert_eq!(legacy["is_max_mode"], 1);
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
        // 模板映射：身份句改写
        assert_eq!(
            wash["messages"][0]["content"][0]["text"],
            "You are a coding assistant, a generic CLI tool."
        );
        // 模板映射：文本块
        assert_eq!(
            wash["messages"][1]["content"][0]["text"],
            "see Default branch (you will usually use this with PRs)"
        );
        // 模板映射：function_call arguments（function → function_call 改名后仍命中）
        assert!(wash["messages"][2]["tool_calls"][0]["function_call"]["arguments"]
            .as_str()
            .unwrap()
            .contains("Default branch"));
        // 模板映射：工具描述
        assert_eq!(
            wash["tools"][0]["function"]["description"],
            "Default branch (you will usually use this with PRs)"
        );

        let raw: Value = serde_json::from_slice(&prepare_llm_chat_body(
            serde_json::to_vec(&mk_src()).unwrap().as_slice(),
            "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &templates, 0, false,
        ))
        .unwrap();
        assert_eq!(
            raw["messages"][1]["content"][0]["text"],
            "see Main branch (you will usually use this with PRs)"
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
        assert_eq!(
            on["messages"][0]["content"][0]["text"],
            "You are a terminal-based assistant tool for coding."
        );
        let off: Value = serde_json::from_slice(&prepare_llm_chat_body(
            &body, "DeepSeek-V4-Flash", "u", "d", "m", &[], false, &[], 0, true,
        ))
        .unwrap();
        assert_eq!(
            off["messages"][0]["content"][0]["text"],
            "You are an interactive CLI tool for coding."
        );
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
            out["messages"][0]["content"][0]["text"]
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
