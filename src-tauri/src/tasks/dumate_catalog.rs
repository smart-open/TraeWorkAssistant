//! DuMate 云端模型目录：只发布已有真机 200 证据的七个名字。

#[derive(Debug, Clone, Copy)]
pub struct DuMateModel {
    pub id: &'static str,
    pub context_length: u64,
    pub max_tokens: u64,
    pub supports_image: bool,
    /// 仅用于目录展示；none 不属于统一 effort 空间，故不发布。
    pub efforts: &'static [&'static str],
}

// model-text 的 393216 来自真机探顶；其余上限沿用包内目录展示值，不代表新的真机结论。
pub const MODELS: &[DuMateModel] = &[
    DuMateModel {
        id: "model-text",
        context_length: 1_000_000,
        max_tokens: 393_216,
        supports_image: true,
        efforts: &["low", "high", "max"],
    },
    DuMateModel {
        id: "deepseek-v4-pro",
        context_length: 1_000_000,
        max_tokens: 384_000,
        supports_image: false,
        efforts: &[],
    },
    DuMateModel {
        id: "deepseek-v41-flash",
        context_length: 1_000_000,
        max_tokens: 384_000,
        supports_image: true,
        efforts: &["low", "high", "max"],
    },
    DuMateModel {
        id: "glm-53",
        context_length: 1_000_000,
        max_tokens: 128_000,
        supports_image: false,
        efforts: &[],
    },
    DuMateModel {
        id: "glm-53-flash",
        context_length: 1_000_000,
        max_tokens: 128_000,
        supports_image: true,
        efforts: &[],
    },
    DuMateModel {
        id: "kimi-k31",
        context_length: 1_048_576,
        max_tokens: 1_048_576,
        supports_image: true,
        efforts: &[],
    },
    DuMateModel {
        id: "qwen38-flash",
        context_length: 983_000,
        max_tokens: 128_000,
        supports_image: true,
        efforts: &[],
    },
];

pub fn find(model: &str) -> Option<&'static DuMateModel> {
    MODELS.iter().find(|m| m.id == model.trim())
}

pub fn is_reasoning_model(model: &str) -> bool {
    matches!(
        model.trim().to_ascii_lowercase().as_str(),
        "deepseek-v41-flash"
            | "model-text"
            | "dm-auto-model/text.l0"
            | "dm-auto-model/mm.l0"
            | "dm-auto-model/mm.l2"
    )
}

pub const MIN_OUTPUT_TOKENS: u64 = 65_536;

/// 折叠两个 OpenAI 预算字段，先应用下限再按模型上限钳制。
pub fn normalize_body(body: &[u8], model: &str, stream: bool) -> Result<Vec<u8>, String> {
    let mut value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "请求体不是有效 JSON".to_string())?;
    let obj = value.as_object_mut().ok_or("请求体必须是 JSON 对象")?;
    obj.insert("model".into(), serde_json::json!(model.trim()));
    obj.insert("stream".into(), serde_json::Value::Bool(stream));
    let read_budget = |key: &str| -> Result<Option<u64>, String> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{key} 必须是非负整数")),
        }
    };
    let a = read_budget("max_tokens")?;
    let b = read_budget("max_completion_tokens")?;
    let requested = match (a, b) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => MIN_OUTPUT_TOKENS,
    };
    let cap = find(model)
        .map(|m| m.max_tokens)
        .unwrap_or(MIN_OUTPUT_TOKENS);
    obj.insert(
        "max_tokens".into(),
        serde_json::json!(requested.max(MIN_OUTPUT_TOKENS).min(cap)),
    );
    obj.remove("max_completion_tokens");
    if stream {
        let opts = obj
            .entry("stream_options")
            .or_insert_with(|| serde_json::json!({}));
        let opts = opts
            .as_object_mut()
            .ok_or("stream_options 必须是 JSON 对象")?;
        opts.insert("include_usage".into(), serde_json::Value::Bool(true));
    }
    if is_reasoning_model(model) {
        if let Some(effort) = obj.get("reasoning_effort").and_then(|v| v.as_str()) {
            match effort {
                "none" => {
                    obj.remove("reasoning_effort");
                    set_thinking(obj, false);
                }
                "low" => {
                    obj.insert("reasoning_effort".into(), serde_json::json!("high"));
                    set_thinking(obj, true);
                }
                "high" | "max" => set_thinking(obj, true),
                // minimal/medium 及未知值不擅自折算。
                _ => {}
            }
        }
    }
    serde_json::to_vec(&value).map_err(|e| format!("请求体序列化失败: {e}"))
}

fn set_thinking(obj: &mut serde_json::Map<String, serde_json::Value>, enabled: bool) {
    let thinking = obj
        .entry("thinking")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(t) = thinking.as_object_mut() {
        t.insert(
            "type".into(),
            serde_json::json!(if enabled { "enabled" } else { "disabled" }),
        );
    }
    obj.insert("enable_thinking".into(), serde_json::Value::Bool(enabled));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_evidence_only_and_has_no_rate_field() {
        assert_eq!(MODELS.len(), 7);
        assert!(find("glm-5").is_none());
        assert!(find("dm-auto-model/text.L0").is_none());
        assert_eq!(find("model-text").unwrap().max_tokens, 393_216);
        assert!(MODELS.iter().all(|m| !m.efforts.contains(&"none")));
    }

    #[test]
    fn budget_folds_fields_and_clamps_after_floor() {
        let b = normalize_body(
            br#"{"model":"model-text","max_tokens":100,"max_completion_tokens":200000}"#,
            "model-text",
            false,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["max_tokens"], 200000);
        assert_eq!(v["model"], "model-text");
        assert_eq!(v["stream"], false);
        assert!(v.get("max_completion_tokens").is_none());
        let b = normalize_body(br#"{"max_tokens":9999999}"#, "glm-53", false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["max_tokens"], 128000);
        let b = normalize_body(br#"{}"#, "model-text", false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["max_tokens"], 65536);
    }

    #[test]
    fn reasoning_and_usage_follow_whitelist() {
        let b = normalize_body(
            br#"{"reasoning_effort":"none","stream":true,"stream_options":{"x":1}}"#,
            "model-text",
            true,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert!(v.get("reasoning_effort").is_none());
        assert_eq!(v["thinking"]["type"], "disabled");
        assert_eq!(v["enable_thinking"], false);
        assert_eq!(v["stream_options"]["include_usage"], true);
        assert_eq!(v["stream_options"]["x"], 1);
        let b = normalize_body(
            br#"{"reasoning_effort":"low"}"#,
            "deepseek-v41-flash",
            false,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["reasoning_effort"], "high");
        assert_eq!(v["thinking"]["type"], "enabled");
        let b = normalize_body(br#"{"reasoning_effort":"medium"}"#, "model-text", false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["reasoning_effort"], "medium");
        assert!(v.get("thinking").is_none());
        let b = normalize_body(br#"{"reasoning_effort":"none"}"#, "glm-53", false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["reasoning_effort"], "none");
        assert!(v.get("thinking").is_none());
    }
}
