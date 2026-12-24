//! WorkBuddy 模型目录（T2.1/F-37 静态兜底层）
//!
//! §5.6 原则：
//! - 静态兜底目录落 `wb_model_catalog.json`（缺失时以本文件内置表写入）；
//! - 能力声明永远读上游字段（inputModalities/supportedEfforts），勿硬编码——
//!   本表仅作上游目录接口（`GET {chatBase}/console/enterprises/personal/models`，
//!   批次 4 F-37 动态替换）不可用时的兜底；
//! - `effort_override` 为实测修正层（hy3 系列仅 high 真正生效，v1.2），
//!   优先级：修正层 > 客户端请求 > 上游默认。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// 单个模型的能力声明
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WbModel {
    /// 模型 id（客户端请求的 model 字段，小写）
    pub id: String,
    /// 展示名
    #[serde(default)]
    pub display: String,
    /// 上下文长度（token）
    #[serde(default)]
    pub context_length: u64,
    /// 单次最大输出
    #[serde(default)]
    pub max_tokens: u64,
    /// 是否支持图片模态（读上游 inputModalities，勿拍脑袋）
    #[serde(default)]
    pub supports_image: bool,
    /// 支持的 reasoning_effort 档位（升序）
    #[serde(default)]
    pub supported_efforts: Vec<String>,
    /// 实测修正层：按模型族强制映射（如 "high"）
    #[serde(default)]
    pub effort_override: Option<String>,
    /// 积分倍率（展示用，成本模型按无缓存估算 §5.5 #10）
    #[serde(default, deserialize_with = "deserialize_rate")]
    pub rate: f64,
}

/// 审查修复（M5）：rate 哨兵通路——JSON 无 NaN 字面量，serde_json 把
/// f64::NAN 序列化为 null；null 反序列化回 f64 默认会报错，导致
/// buddy_ai_load / load 的 from_str::<WbCatalogFile> 整体失败回落内置表，
/// NaN 哨兵（元数据缺失）无法在 kv 存取回路中存活。此处把 null 还原为
/// NaN 哨兵（数字与缺失字段行为不变：缺失仍走 serde default = 0.0）。
fn deserialize_rate<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<f64> = Option::deserialize(deserializer)?;
    Ok(v.unwrap_or(f64::NAN))
}

impl WbModel {
    /// reasoning_effort 降级：请求档位不受支持时按「≤ 请求值的最大支持档位，
    /// 否则最低档位」降级（§5.5 #3）
    pub fn resolve_effort(&self, requested: Option<&str>) -> Option<String> {
        // 修正层最优先（v1.2 §5.6）
        if let Some(o) = &self.effort_override {
            if !o.is_empty() {
                return Some(o.clone());
            }
        }
        if self.supported_efforts.is_empty() {
            return requested.map(str::to_string);
        }
        let req = match requested {
            Some(r) if !r.trim().is_empty() => r.trim().to_lowercase(),
            _ => return None, // 未请求 → 不下发，走上游默认
        };
        if self.supported_efforts.iter().any(|e| e == &req) {
            return Some(req);
        }
        let order = ["minimal", "low", "medium", "high", "xhigh", "max"];
        let rank = |e: &str| order.iter().position(|o| *o == e).unwrap_or(usize::MAX);
        let req_rank = rank(&req);
        // ≤ 请求档位的最大支持档位；都没有则最低档
        self.supported_efforts
            .iter()
            .filter(|e| rank(e) <= req_rank)
            .max_by_key(|e| rank(e))
            .or_else(|| {
                self.supported_efforts
                    .iter()
                    .min_by_key(|e| rank(e))
            })
            .cloned()
    }
}

/// Buddy 国际版（buddy-ai）内置静态目录（§4.4；2026-10-15 起作为动态目录的兜底）。
///
/// 来源：R-5 探测 + workbuddy2api-hub 附录 A——Intl 17 个模型清单（`GET /v3/config`
/// `agents[cli].models`，UA 带 CLI 段才下发全量）。倍率为**占位值 1.0**（官网实际
/// 倍率由 [`buddy_ai_fetch_and_replace`] 直连 /v3/config 动态抓取覆盖，抓取失败时
/// 本表兜底）；能力字段（上下文/模态/effort）上游未探测确认前保守留空，仅用于
/// 目录展示与「国际档可用模型」语义，不参与 credits 成本估算（buddy-ai 池路由走
/// 独立记账桶，阶段 3b 打卡轮再对齐）。
pub fn builtin_buddy_ai() -> Vec<WbModel> {
    // (id, 展示名)
    const INTL_MODELS: [(&str, &str); 17] = [
        ("hy4-preview-f", "Hunyuan 4 Preview (Fast)"),
        ("hy3", "Hunyuan 3"),
        ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
        ("gpt-6-astra", "GPT-6 Astra"),
        ("gpt-5.6-sol", "GPT-5.6 Sol"),
        ("gpt-5.6-terra", "GPT-5.6 Terra"),
        ("gpt-5.6-luna", "GPT-5.6 Luna"),
        ("gpt-5.5", "GPT-5.5"),
        ("gpt-5.4", "GPT-5.4"),
        ("grok-4.7", "Grok 4.7"),
        ("gemini-3.5-flash", "Gemini 3.5 Flash"),
        ("glm-5.3-flash", "GLM 5.3 Flash"),
        ("glm-5.3", "GLM 5.3"),
        ("glm-5.2", "GLM 5.2"),
        ("kimi-k3", "Kimi K3"),
        ("kimi-k2.6", "Kimi K2.6"),
        ("kimi-k2.8-preview", "Kimi K2.8 Preview"),
    ];
    INTL_MODELS
        .iter()
        .map(|(id, display)| WbModel {
            id: id.to_string(),
            display: display.to_string(),
            context_length: 0,
            max_tokens: 0,
            supports_image: false,
            supported_efforts: Vec::new(),
            effort_override: None,
            rate: 1.0, // 占位：官网实际值待人工核对回填（§4.4 静态配置原则）
        })
        .collect()
}

// ==================== Buddy 国际版目录动态抓取（2026-10-15）====================
// （内置静态表 builtin_buddy_ai 保留为兜底：动态目录缺失时 buddy_ai_load 回落到此）

/// buddy-ai 目录 kv 键（与 CN `wb_model_catalog` 分键——两池目录独立，
/// §3.1 硬约束 2 配置分键；CN 动态替换不得覆盖 Intl 目录，反之亦然）
pub const BUDDY_AI_CATALOG_KEY: &str = "buddy_ai_model_catalog";

/// 加载 buddy-ai 目录：kv 动态抓取结果优先，缺失/为空回落内置静态表。
/// dispatch /v1/chat 与 routes /v1/responses 的 Intl 源判定均走本函数
/// （config_cache 5s TTL 热路径缓存，写路径 invalidate 即时生效，与 CN load 同款）。
pub fn buddy_ai_load(data_dir: &Path) -> Vec<WbModel> {
    super::config_cache::get_or_load(data_dir, BUDDY_AI_CATALOG_KEY, || {
        crate::store::db(data_dir)
            .kv_get_raw(BUDDY_AI_CATALOG_KEY)
            .and_then(|t| serde_json::from_str::<WbCatalogFile>(&t).ok())
            .filter(|f| !f.models.is_empty())
            .map(|f| f.models)
            .unwrap_or_else(builtin_buddy_ai)
    })
}

/// `GET /v3/config` 响应 → Intl 模型列表（宽容解析 + 元数据富集）。
/// **2026-10-16 实抓两段式结构**（CLI 首抓，原文落 `logs/intl_v3_config_raw.json`）：
/// ① `data.agents[cli].models` 为**字符串 id 数组**（模型清单+权威顺序）；
/// ② `data.models` 为**对象数组**（元数据），`credits` 字符串 `"x1.39"` 即
/// 消耗倍率（与官方客户端 UI 完全一致，免费档 `"x0.00"`；另有路由槽位
/// default-model/fast-model 等混入其中，按 [`is_noise_model_id`] 剔除）。
/// 解析：id 清单按序遍历 → data.models 富集（倍率/档位/上下文/图片）→
/// 元数据缺失的条目由 [`merge_static_fallback`] 按内置静态表回填。
/// 同时保留对象形态兼容（若上游把清单直接升级为对象数组）。
pub fn parse_v3_config(body: &Value) -> Vec<WbModel> {
    // data 信封（实抓形态）优先，兼容无信封直出
    let root = body.get("data").filter(|d| d.is_object()).unwrap_or(body);

    // 元数据富集源：data.models 对象数组（复用 CN 侧同构解析器
    // model_from_item——credits "x0.05 credits"/"x1.39" 字符串倍率、
    // reasoning.supportedEfforts 嵌套档位、supportsImages±disabledMultimodal 全覆盖）
    let mut meta: std::collections::HashMap<String, WbModel> = std::collections::HashMap::new();
    if let Some(arr) = root.get("models").and_then(Value::as_array) {
        for item in arr {
            if looks_like_model(item) {
                if let Some(m) = model_from_item(item) {
                    meta.entry(m.id.clone()).or_insert(m);
                }
            }
        }
    }

    let models_val = root
        .get("agents")
        .and_then(|a| {
            if let Some(cli) = a.get("cli") {
                return Some(cli.clone());
            }
            if let Some(arr) = a.as_array() {
                let cli_el = arr.iter().find(|e| {
                    e.get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_lowercase().contains("cli"))
                        .unwrap_or(false)
                        || e.get("id").and_then(|v| v.as_str()) == Some("cli")
                });
                return cli_el
                    .cloned()
                    .or_else(|| arr.iter().find(|e| e.get("models").is_some()).cloned());
            }
            None
        })
        .and_then(|cli| cli.get("models").cloned())
        .or_else(|| root.get("models").cloned()) // 兜底：顶层 models 数组
        .and_then(|m| m.as_array().cloned())
        .unwrap_or_default();
    let mut out: Vec<WbModel> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in models_val {
        // 字符串形态（实抓）：元素即模型 id，元数据从 data.models 富集
        let str_id = e.as_str().map(|s| s.trim().to_lowercase());
        let m = if let Some(id) = str_id {
            match meta.get(&id) {
                Some(meta_m) => {
                    let mut m = meta_m.clone();
                    m.id = id; // 大小写与清单归一
                    m
                }
                // 元数据缺失（data.models 未覆盖的清单条目）：rate 用 NaN 哨兵，
                // 由 merge_static_fallback 决定内置表继承或保留哨兵（M5 防假定价）
                None => WbModel {
                    id,
                    display: String::new(),
                    context_length: 0,
                    max_tokens: 0,
                    supports_image: false,
                    supported_efforts: Vec::new(),
                    effort_override: None,
                    rate: f64::NAN,
                },
            }
        } else if let Some(m) = model_from_item(&e) {
            // 对象形态（兼容上游升级）：优先复用元数据解析器——supportsImages/
            // disabledMultimodal/credits 倍率全覆盖（原手写链 supports_image 硬编码
            // false，图片能力声明全丢且 merge_static_fallback 不回填）
            if m.id.is_empty()
                || !seen.insert(m.id.clone())
                || is_noise_model_id(&m.id)
            {
                continue;
            }
            out.push(m);
            continue;
        } else {
            // 对象形态兜底：字段链宽容取值（解析器未命中 id 时）
            let id = ["id", "model", "name"]
                .iter()
                .find_map(|k| e.get(*k).and_then(|v| v.as_str()))
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_default();
            let num = |keys: &[&str]| -> f64 {
                keys.iter()
                    .find_map(|k| e.get(*k).and_then(|v| v.as_f64()))
                    .unwrap_or(0.0)
            };
            let sval = |keys: &[&str]| -> String {
                keys.iter()
                    .find_map(|k| e.get(*k).and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string()
            };
            let efforts: Vec<String> = ["supportedEfforts", "efforts", "reasoningEfforts", "reasoning_efforts"]
                .iter()
                .find_map(|k| e.get(*k).and_then(|v| v.as_array()).cloned())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let rate = num(&["rate", "ratio", "costRatio", "cost_ratio", "multiplier", "price", "creditRate"]);
            let rate = if rate != 0.0 {
                rate
            } else {
                // credits 字符串倍率（"x1.39" / "x0.34 credits"）兜底
                e.get("credits")
                    .and_then(|c| match c {
                        Value::Number(n) => n.as_f64(),
                        Value::String(s) => s
                            .trim()
                            .trim_start_matches(['x', 'X'])
                            .trim()
                            .split_whitespace()
                            .next()
                            .and_then(|n| n.parse().ok()),
                        _ => None,
                    })
                    .unwrap_or(0.0)
            };
            WbModel {
                id,
                display: sval(&["name", "title", "display", "displayName"]),
                context_length: num(&["contextLength", "context_length", "contextWindow", "maxContextTokens", "maxContextLength"]) as u64,
                max_tokens: num(&["maxOutputTokens", "maxTokens", "max_tokens", "maxOutput"]) as u64,
                supports_image: false,
                supported_efforts: efforts,
                effort_override: None,
                rate,
            }
        };
        if m.id.is_empty()
            || !seen.insert(m.id.clone())
            || is_noise_model_id(&m.id)
        {
            continue; // 无 id 剔除 / 重复 id 保留首个 / 路由别名黑名单
        }
        out.push(m);
    }
    merge_static_fallback(out)
}

/// 动态目录静态回填（2026-10-16 实抓配套）：仅对动态解析**缺失**的字段
/// 按 id 从内置静态表继承（display/上下文/档位/effort 修正层/rate）；
/// 动态实抓值（含免费档 credits "x0.00"）永远优先，不被内置快照覆盖。
/// rate 的 NaN 哨兵 = 元数据缺失，内置命中继承内置倍率、未命中保留哨兵
/// （审查修复 M5 防假定价：unified_catalog rate_of 靠 is_finite() 把 NaN 挡为
/// None 展示「—」；目录不参与 buddy-ai credits 成本估算，仅展示与可用性语义）。
fn merge_static_fallback(models: Vec<WbModel>) -> Vec<WbModel> {
    let builtin = builtin_buddy_ai();
    models
        .into_iter()
        .map(|mut m| {
            let b = builtin.iter().find(|b| b.id == m.id);
            if m.display.is_empty() {
                m.display = b.map(|b| b.display.clone()).unwrap_or_else(|| m.id.clone());
            }
            if m.context_length == 0 {
                m.context_length = b.map(|b| b.context_length).unwrap_or(0);
            }
            if m.max_tokens == 0 {
                m.max_tokens = b.map(|b| b.max_tokens).unwrap_or(0);
            }
            if m.supported_efforts.is_empty() {
                m.supported_efforts = b.map(|b| b.supported_efforts.clone()).unwrap_or_default();
            }
            if m.effort_override.is_none() {
                m.effort_override = b.and_then(|b| b.effort_override.clone());
            }
            if m.rate.is_nan() {
                // 审查修复（M2/M5 防假定价）：NaN 哨兵=元数据缺失，仅在内置表
                // 命中时继承内置倍率；未命中保留哨兵不强转 1.0——占位值会被
                // unified_catalog rate_of 的 is_finite() 放行成假定价（既有缺陷
                // 即在此处强转后 is_finite() 放行）；NaN 序列化为 null，
                // 前端目录表按「—」显示
                if let Some(b) = b {
                    m.rate = b.rate;
                }
            }
            m
        })
        .collect()
}

/// 从 `GET {BILLING_BASE_GLOBAL}/v3/config` 拉取 Intl 全量目录并落盘
/// （kv [`BUDDY_AI_CATALOG_KEY`]，T5.1/F-37 同款「失败保持本地不动」口径）。
/// 鉴权与 UA 对齐 R-5/R-3：Bearer（buddy-ai 池账号 token）+ X-User-Id +
/// REGION_GLOBAL.ua（自带 CLI 段，51 全量的前提）。
pub fn buddy_ai_fetch_and_replace(data_dir: &Path, uid: &str, token: &str) -> Result<usize, String> {
    use crate::tasks::wb_common::{BILLING_BASE_GLOBAL, REGION_GLOBAL};
    let url = format!("{BILLING_BASE_GLOBAL}/v3/config");
    let req = super::wb_upstream::wb_agent()
        .get(&url)
        .timeout(std::time::Duration::from_secs(20))
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-User-Id", uid)
        .set("User-Agent", REGION_GLOBAL.ua)
        .set("Accept", "application/json")
        .set("Origin", BILLING_BASE_GLOBAL)
        .set("Referer", &format!("{BILLING_BASE_GLOBAL}/"));
    let body: Value = match req.call() {
        Ok(r) => {
            r.into_json().map_err(|e| format!("Intl 目录响应解析失败: {e}"))?
        }
        Err(ureq::Error::Status(code, r)) => {
            let text = r.into_string().unwrap_or_default();
            crate::fs_utils::log_upstream_response_detail("wb_catalog_intl", code, &text);
            // 五轮审查修复（A-M2）：Err 字符串携带的摘要先净化——上游响应体可能
            // 回显凭证/身份串，经调用方日志/UI 外泄绕过净化管道
            let excerpt: String =
                crate::fs_utils::sanitize_upstream_body_for_log(&text).chars().take(200).collect();
            return Err(format!("Intl 目录接口 HTTP {code}: body 摘要: {excerpt}"));
        }
        Err(e) => return Err(format!("Intl 目录请求失败: {e}")),
    };
    let models = parse_v3_config(&body); // 内部已含静态回填
    if models.is_empty() {
        let text = serde_json::to_string(&body).unwrap_or_else(|_| format!("{body:?}"));
        // 需求（2026-12-24）：200 但结构不符预期 = 响应未正确处理，详情落 app.log
        crate::fs_utils::log_upstream_response_detail("wb_catalog_intl", 200, &text);
        // 五轮审查修复（A-M2）：Err 摘要先净化再截断（同上）
        let excerpt: String =
            crate::fs_utils::sanitize_upstream_body_for_log(&text).chars().take(200).collect();
        return Err(format!(
            "Intl 目录解析产出 0 个模型（agents[cli].models 结构不符预期，body 摘要: {excerpt}），本地目录保持不变"
        ));
    }
    // 质量守门（与 CN fetch_and_replace 同款）：全零目录 = 字段链漂移信号，拒绝落盘。
    // 豁免（审查修复）：全部 id 命中内置静态表 → 结构可信（元数据链漂移但清单真实），
    // 放行落盘——否则「全免费档 x0.00 + data.models 元数据缺失」的合法目录会被误杀，
    // 每次同步都失败且本地目录永远停在旧快照
    let builtin = builtin_buddy_ai();
    let builtin_ids: std::collections::HashSet<&str> =
        builtin.iter().map(|b| b.id.as_str()).collect();
    if models
        .iter()
        .all(|m| m.rate == 0.0 && m.supported_efforts.is_empty() && m.context_length == 0)
        && !models.iter().all(|m| builtin_ids.contains(m.id.as_str()))
    {
        return Err(format!(
            "Intl 目录 {} 个条目能力字段全空（倍率/档位/上下文均未解析到，字段链疑似漂移），本地目录保持不变",
            models.len()
        ));
    }
    let count = models.len();
    crate::store::db(data_dir)
        .kv_set(
            BUDDY_AI_CATALOG_KEY,
            &WbCatalogFile {
                models,
                fetched_at: Some(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                ),
                ..Default::default()
            },
        )
        .map_err(|e| format!("写 Intl 目录失败: {e}"))?;
    super::config_cache::invalidate(data_dir, "buddy_ai_model_catalog");
    Ok(count)
}

/// 内置静态兜底目录（15 模型，§5.6；倍率为 2026-09 WorkBuddy 客户端截图快照，
/// 多界面并列时取最低：hy4-preview / hy3 限时免费 0.00x，deepseek-v4-flash 0.03x，
/// glm-5.3 / glm-5.2 0.78x，deepseek-v4-pro 0.51x，kimi-k3 / kimi-k3-1 1.62x，
/// minimax-m3 0.25x，qwen3.8-max 1.50x）
pub fn builtin() -> Vec<WbModel> {
    let m = |id: &str,
             display: &str,
             ctx: u64,
             mt: u64,
             img: bool,
             efforts: &[&str],
             ov: Option<&str>,
             rate: f64| {
        WbModel {
            id: id.to_string(),
            display: display.to_string(),
            context_length: ctx,
            max_tokens: mt,
            supports_image: img,
            supported_efforts: efforts.iter().map(|s| s.to_string()).collect(),
            effort_override: ov.map(str::to_string),
            rate,
        }
    };
    vec![
        m("hy4-preview", "Hy4 Preview", 1_000_000, 128_000, true, &["low", "medium", "high"], None, 0.00),
        m("hy4", "Hy4", 1_000_000, 128_000, true, &["low", "medium", "high"], None, 0.20),
        m("hy3-x", "Hy3-X", 200_000, 64_000, false, &["high"], Some("high"), 0.05),
        m("hy3", "Hy3", 200_000, 64_000, false, &["high"], Some("high"), 0.00),
        m("glm-5.3", "GLM-5.3", 200_000, 96_000, true, &["low", "medium", "high"], None, 0.78),
        m("glm-5.3-flash", "GLM-5.3 Flash", 128_000, 64_000, false, &["low", "medium", "high"], None, 0.06),
        m("glm-5.2", "GLM-5.2", 128_000, 64_000, false, &["low", "medium", "high"], None, 0.78),
        m("glm-5", "GLM-5", 128_000, 64_000, false, &["low", "medium", "high"], None, 0.20),
        m("kimi-k3-1", "Kimi K3.1", 256_000, 64_000, true, &["medium", "high"], None, 1.62),
        m("kimi-k3", "Kimi K3", 256_000, 64_000, false, &["medium", "high"], None, 1.62),
        m("deepseek-v4-flash", "DeepSeek V4 Flash", 168_000, 32_000, false, &["low", "medium"], None, 0.03),
        m("deepseek-v4-pro", "DeepSeek V4 Pro", 168_000, 64_000, false, &["medium", "high"], None, 0.51),
        m("minimax-m3", "MiniMax M3", 200_000, 64_000, false, &["low", "medium", "high"], None, 0.25),
        m("qwen3.8-max", "Qwen3.8 Max", 262_000, 64_000, true, &["low", "medium", "high"], None, 1.50),
        m("qwen-3.7-plus", "Qwen 3.7 Plus", 131_000, 32_000, false, &["low", "medium", "high"], None, 0.25),
    ]
}

/// 目录文件路径（data/wb_model_catalog.json，§3.8）。
/// 数据文件统一 data/ 子目录（与 api_models/api_keys/api_usage 同层）；
/// Buddy 侧不保历史（§9.4 #7）：旧根目录位置不迁移，缺失即内置兜底重建
/// 内置表版本：倍率等快照更新时 +1。由旧版本内置表自动落盘的目录（fetched_at 为空且
/// builtin_rev 低于当前值）会按新内置表重建，使倍率修正对存量安装生效；
/// 上游同步写入的目录（fetched_at 非空）不受影响。人工维护的目录请把 builtin_rev
/// 手工改为当前值以退出重建。
pub const BUILTIN_REV: u32 = 4;

/// 目录文件结构（支持上游动态替换后的全量覆盖）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WbCatalogFile {
    #[serde(default)]
    pub models: Vec<WbModel>,
    #[serde(default)]
    pub fetched_at: Option<i64>,
    #[serde(default)]
    pub builtin_rev: u32,
}

/// 加载目录：kv `wb_model_catalog` 优先（动态替换结果 / 人工维护），
/// 缺失或为空时落盘内置表并返回内置表。
/// SQLite 化（P2）：原 data/wb_model_catalog.json → kv 键（热路径单行读取替代解析缓存）。
pub fn load(data_dir: &Path) -> Vec<WbModel> {
    // 热路径缓存（批次 A）：resolve_target / 目录聚合每请求读取（含缺失时内置表落盘副作用，
    // 该副作用在缓存未命中时执行一次即被缓存结果覆盖）
    super::config_cache::get_or_load(data_dir, "wb_model_catalog", || {
        if let Some(file) = crate::store::db(data_dir).kv_get_raw("wb_model_catalog")
            .and_then(|t| serde_json::from_str::<WbCatalogFile>(&t).ok())
        {
            if !file.models.is_empty() {
                // 上游同步结果优先保留；否则旧版本内置表落盘的目录按新内置表重建
                if file.fetched_at.is_some() || file.builtin_rev >= BUILTIN_REV {
                    return file.models;
                }
            }
        }
        let builtin = builtin();
        let _ = crate::store::db(data_dir).kv_set(
            "wb_model_catalog",
            &WbCatalogFile {
                models: builtin.clone(),
                fetched_at: None,
                builtin_rev: BUILTIN_REV,
            },
        );
        builtin
    })
}

/// 大小写不敏感查找
pub fn find<'a>(catalog: &'a [WbModel], model: &str) -> Option<&'a WbModel> {
    let lower = model.trim().to_lowercase();
    catalog.iter().find(|m| m.id == lower)
}

// ==================== T5.1/F-37 动态目录替换 ====================

/// 条目是否具备「模型能力特征」——至少含一个能力/定价字段。
/// 2026-09 实测：agents 容器里无 models 子数组的 agent 条目（仅 name/description/
/// instructions/tools/commands，如 general-purpose/compact/plan）会被定向收集兜进来，
/// 此处按特征剔除，防 agent/命令名污染目录（agent 不是模型人格，models 挂字符串数组）。
fn looks_like_model(item: &Value) -> bool {
    const KEYS: &[&str] = &[
        "maxOutputTokens",
        "maxInputTokens",
        "maxTokens",
        "max_tokens",
        "credits",
        "rate",
        "ratio",
        "price",
        "creditRate",
        "contextLength",
        "context_length",
        "inputTokenLimit",
        "inputModalities",
        "input_modalities",
        "modalities",
        "supportsImages",
        "reasoning",
        "supportedEfforts",
        "supported_efforts",
    ];
    KEYS.iter().any(|k| item.get(*k).is_some())
}

/// 噪音模型 id 黑名单：路由别名 / 内部条目，不是可调度的真实模型。
/// 2026-09-19 用户确认 + 抓包实证（30 条目录 vs 客户端 14 条可用模型）：
/// - "default"：通用路由别名（vendor v，兜底倍率 x2.20）；
/// - "auto"：AutoMode 元模型（客户端由 productFeatures.AutoMode 开关单独渲染，非菜单项）；
/// - "hunyuan-chat"：无定价内部条目（仅 supportsToolCall + 尺寸字段）。
/// - "default-model"/"fast-model"/"balanced-model"/"primary-model"/"deep-model"：
///   Intl /v3/config 路由槽位别名（2026-10-16 实抓，data.agents[cli].models 前 4 项 +
///   data.models 里的混合倍率条目，非真实模型，客户端 UI 亦不展示）。
/// "hunyuan-image-v3.0"（画图条目，零能力字段）已由 looks_like_model 剔除，无需入名单。
fn is_noise_model_id(id: &str) -> bool {
    matches!(
        id,
        "auto"
            | "default"
            | "hunyuan-chat"
            | "default-model"
            | "fast-model"
            | "balanced-model"
            | "primary-model"
            | "deep-model"
    )
}

/// 官方客户端过滤逻辑逆向（2026-09-19 抓包实证）：客户端模型菜单 =
/// `cli` agent（tags 含 cli+default）的 models 白名单 ∩ data.models 元数据，
/// 菜单顺序也与该白名单一致；auto 由 AutoMode 开关单独渲染不入菜单。
/// 同名双档（hy3/hy3-x 同名 Hy3、hy4-preview/hy4-preview-x 同名 Hy4 preview）
/// 客户端按展示名去重只显示首个，但二者是真实不同价档位，网关侧保留双档。
/// 返回 None = 响应无 cli 主 agent（旧形态/端点变更），不做白名单过滤。
fn cli_agent_whitelist(body: &Value) -> Option<Vec<String>> {
    let agents = body
        .get("data")
        .and_then(|d| d.get("agents"))
        .or_else(|| body.get("agents"))?
        .as_array()?;
    for a in agents {
        let tags: Vec<&str> = a
            .get("tags")
            .and_then(|t| t.as_array())
            .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect())
            .unwrap_or_default();
        if !tags.contains(&"cli") || !tags.contains(&"default") {
            continue;
        }
        let ids: Vec<String> = a
            .get("models")?
            .as_array()?
            .iter()
            .filter_map(|m| m.as_str().map(str::to_string))
            .collect();
        if !ids.is_empty() {
            return Some(ids);
        }
    }
    None
}

/// 从单条候选对象解析模型（字段链宽容探测，能力字段读上游勿硬编码）。
/// 2026-09 实测字段链（copilot.tencent.com console/personal/models data.models[]）：
/// - 倍率 `credits`："x0.05" / "x0.00 credits" 字符串；
/// - 档位嵌套 `reasoning.supportedEfforts`（数组）或 `reasoning.effort`（固定单档）；
/// - 上下文 `maxInputTokens`（兜底 `maxAllowedSize` / `contextWindow.defaultLength`）；
/// - 图片 `supportsImages` 布尔（`disabledMultimodal: true` 时禁用多模态）；
/// - 最大输出 `maxOutputTokens`（此前唯一命中的键）。
fn model_from_item(item: &Value) -> Option<WbModel> {
    if !item.is_object() {
        return None;
    }
    let dig_str = |v: &Value, keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| {
            v.get(*k).and_then(|x| x.as_str()).map(str::to_string).or_else(|| {
                v.get(*k).and_then(|x| x.as_i64()).map(|n| n.to_string())
            })
        })
    };
    let dig_u64 = |v: &Value, keys: &[&str]| -> Option<u64> {
        keys.iter().find_map(|k| {
            v.get(*k)
                .and_then(|x| x.as_u64())
                .or_else(|| v.get(*k).and_then(|x| x.as_str()).and_then(|s| s.parse().ok()))
        })
    };
    let dig_f64 = |v: &Value, keys: &[&str]| -> Option<f64> {
        keys.iter().find_map(|k| {
            v.get(*k)
                .and_then(|x| x.as_f64())
                .or_else(|| v.get(*k).and_then(|x| x.as_str()).and_then(|s| s.parse().ok()))
        })
    };
    let dig_strs = |v: &Value, keys: &[&str]| -> Vec<String> {
        keys.iter()
            .find_map(|k| {
                v.get(*k)
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .filter(|a| !a.is_empty())
            })
            .unwrap_or_default()
    };
    let Some(id) = dig_str(item, &["id", "model", "modelId", "name"])
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return None;
    };
    // 倍率：credits 字符串形如 "x0.05" / "x0.00 credits"（前缀倍数标记 + 可能的单位尾巴）；
    // 数字形态或旧键（rate/ratio/price/creditRate）兜底
    let rate = dig_f64(item, &["rate", "ratio", "price", "creditRate"]).unwrap_or_else(|| {
        item.get("credits")
            .and_then(|x| match x {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s
                    .trim()
                    .trim_start_matches(['x', 'X'])
                    .trim()
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse().ok()),
                _ => None,
            })
            .unwrap_or(0.0)
    });
    // 档位：顶层旧键 → reasoning.supportedEfforts 数组 → reasoning.effort 固定单档（统一小写）
    let reasoning = item.get("reasoning");
    let mut supported_efforts = dig_strs(item, &["supportedEfforts", "supported_efforts", "efforts"]);
    if supported_efforts.is_empty() {
        if let Some(r) = reasoning {
            supported_efforts = dig_strs(r, &["supportedEfforts", "supported_efforts", "efforts"]);
            if supported_efforts.is_empty() {
                if let Some(e) = r.get("effort").and_then(|x| x.as_str()) {
                    if !e.trim().is_empty() {
                        supported_efforts.push(e.trim().to_string());
                    }
                }
            }
        }
    }
    let supported_efforts: Vec<String> =
        supported_efforts.into_iter().map(|e| e.to_lowercase()).collect();
    // 图片：supportsImages 布尔（disabledMultimodal 显式禁用多模态时置否）；
    // 旧模态数组形态（inputModalities/modalities）兜底
    let disabled_multimodal = item.get("disabledMultimodal").and_then(Value::as_bool).unwrap_or(false);
    let modalities = dig_strs(item, &["inputModalities", "input_modalities", "modalities"]);
    let supports_image = match item.get("supportsImages").and_then(Value::as_bool) {
        Some(b) => b && !disabled_multimodal,
        None => modalities
            .iter()
            .any(|m| m.eq_ignore_ascii_case("image") || m.eq_ignore_ascii_case("image_url")),
    };
    Some(WbModel {
        display: dig_str(item, &["displayName", "display", "name"]).unwrap_or_else(|| id.clone()),
        context_length: dig_u64(
            item,
            &["contextLength", "context_length", "inputTokenLimit", "maxInputTokens", "maxAllowedSize"],
        )
        .unwrap_or_else(|| {
            item.get("contextWindow")
                .and_then(|c| {
                    // contextWindow 双形态：对象 {defaultLength}（上游嵌套）或扁平数字
                    c.as_u64().or_else(|| c.get("defaultLength").and_then(Value::as_u64))
                })
                .unwrap_or(0)
        }),
        max_tokens: dig_u64(item, &["maxTokens", "max_tokens", "maxOutputTokens"]).unwrap_or(0),
        supports_image,
        supported_efforts,
        effort_override: None, // 修正层仅人工/实测维护，不从上游读
        rate,
        id,
    })
}

/// 定向容器收集：从响应中找出「模型条目」候选对象列表。
/// 兼容形态（按上游演进逐版累积）：
/// 1. 根数组 / `{data: []}` / `{models: []}` / `{list: []}`（条目直接是模型）；
/// 2. **`{code:0, data:{agents:[…]}}`**（2026-09 实测新形态）——`data` 为对象，
///    模型/agent 列表挂在对象的数组字段下（agents/models/list/items/entries）；
/// 3. agent 条目内嵌 `models`/`list`/`items` 子数组（每 agent 挂自己的模型表）→ 展开子条目，
///    无内嵌子数组的 agent 条目本身作为候选（agent 即模型人格的形态）。
fn collect_candidates(v: &Value, out: &mut Vec<Value>, depth: usize) {
    if depth > 6 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for el in arr {
                let mut nested = false;
                for key in ["models", "list", "items"] {
                    if let Some(sub) = el.get(key).and_then(Value::as_array) {
                        collect_candidates(&Value::Array(sub.clone()), out, depth + 1);
                        nested = true;
                    }
                }
                if !nested {
                    out.push(el.clone());
                }
            }
        }
        Value::Object(obj) => {
            for key in ["data", "models", "list", "items", "agents", "entries", "result"] {
                if let Some(sub) = obj.get(key) {
                    if sub.is_array() || sub.is_object() {
                        collect_candidates(sub, out, depth + 1);
                    }
                }
            }
        }
        _ => {}
    }
}

/// 深度扫描兜底（定向解析产出 0 条时）：全树递归收集「像模型条目」的对象
/// ——必须有**非空字符串**的显式 id 键（id/model/modelId/model_id）才算候选，
/// 防止把分页数字等噪音当模型。上游结构再漂移时的最后防线。
fn deep_scan_models(v: &Value, out: &mut Vec<Value>, depth: usize) {
    if depth > 8 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for x in arr {
                deep_scan_models(x, out, depth + 1);
            }
        }
        Value::Object(_) => {
            let id_like = ["id", "model", "modelId", "model_id"].iter().any(|k| {
                matches!(v.get(*k), Some(Value::String(s)) if !s.trim().is_empty())
            });
            if id_like {
                out.push(v.clone());
            }
            if let Some(obj) = v.as_object() {
                for (_k, val) in obj {
                    deep_scan_models(val, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// 上游目录响应 → 模型列表（宽容解析：定向容器探测 → 深扫兜底 → 按 id 去重）。
/// 候选须通过 `looks_like_model` 能力特征过滤（剔 agent/命令噪音条目）；
/// 解析产出 0 条视为失败（不产脏目录），由调用方决定回退行为。
pub fn parse_upstream_catalog(body: &Value) -> Vec<WbModel> {
    let mut candidates: Vec<Value> = Vec::new();
    collect_candidates(body, &mut candidates, 0);
    // 官方客户端口径（抓包逆向）：cli agent 白名单 ∩ data.models，再剔路由别名黑名单；
    // 白名单缺失（旧形态）时仅黑名单过滤
    let whitelist = cli_agent_whitelist(body);
    let admitted = |m: &WbModel| -> bool {
        !is_noise_model_id(&m.id)
            && whitelist
                .as_ref()
                .map_or(true, |w| w.iter().any(|x| x.eq_ignore_ascii_case(&m.id)))
    };
    let mut out: Vec<WbModel> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for item in &candidates {
        if !looks_like_model(item) {
            continue;
        }
        if let Some(m) = model_from_item(item) {
            if admitted(&m) && seen.insert(m.id.clone()) {
                out.push(m);
            }
        }
    }
    if out.is_empty() {
        let mut scanned: Vec<Value> = Vec::new();
        deep_scan_models(body, &mut scanned, 0);
        for item in &scanned {
            if !looks_like_model(item) {
                continue;
            }
            if let Some(m) = model_from_item(item) {
                if admitted(&m) && seen.insert(m.id.clone()) {
                    out.push(m);
                }
            }
        }
    }
    out
}

/// 从上游模型目录接口拉取并全量替换本地目录（T5.1/F-37 启动动态替换）。
/// 失败返回 Err（本地目录保持不动——静态兜底永远不因网络抖动被清掉）。
pub fn fetch_and_replace(
    data_dir: &Path,
    uid: &str,
    token: &str,
    domain: &str,
    enterprise_id: &str,
    global_region: bool,
) -> Result<usize, String> {
    use super::wb_upstream::{build_chat_headers, wb_agent, WbCreds};
    let creds = WbCreds {
        id: String::new(),
        uid: uid.to_string(),
        name: String::new(),
        token: token.to_string(),
        domain: domain.to_string(),
        enterprise_id: enterprise_id.to_string(),
        global_region,
    };
    let url = format!("{}/console/enterprises/personal/models", creds.chat_base());
    let mut req = wb_agent().get(&url).timeout(std::time::Duration::from_secs(20));
    for (k, v) in build_chat_headers(&creds) {
        // 目录为 GET JSON：accept 覆盖 build_chat_headers 的 text/event-stream 默认
        let v = if k.eq_ignore_ascii_case("accept") { "application/json".into() } else { v };
        req = req.set(k, &v);
    }
    let body: Value = match req.call() {
        Ok(r) => r.into_json().map_err(|e| format!("目录响应解析失败: {e}"))?,
        Err(ureq::Error::Status(code, r)) => {
            // 诊断增强：附响应体摘要，区分 401/403 鉴权拒绝与端点变更。
            // 同时带上实际出站的 uid/区域（脱敏只记前缀与长度）——401 的两类
            // 常见根因（token 过期 / X-User-Id 用了本地池键）只看状态码无法区分，
            // 带上出站身份可直接判定，不必再靠抓包复现。
            let text = r.into_string().unwrap_or_default();
            crate::fs_utils::log_upstream_response_detail("wb_catalog_cn", code, &text);
            // 五轮审查修复（A-M2）：Err 字符串携带的摘要先净化——401 响应体原文
            // 可能含凭证回显，经调用方日志/UI 外泄绕过净化管道
            let excerpt: String =
                crate::fs_utils::sanitize_upstream_body_for_log(&text).chars().take(200).collect();
            let uid_hint = if uid.is_empty() {
                "<空>".to_string()
            } else if uid.starts_with("wb-") {
                // 本地池键形态：绝不可能是上游 X-User-Id
                format!("{uid}(疑似本地池键，非上游 uid！)")
            } else {
                format!("{}…(len={})", uid.chars().take(8).collect::<String>(), uid.chars().count())
            };
            return Err(format!(
                "目录接口 HTTP {code}: body 摘要: {excerpt} [出站: uid={uid_hint} region={} domain={}]",
                if global_region { "global" } else { "cn" },
                if domain.is_empty() { "<空>" } else { domain }
            ));
        }
        Err(e) => return Err(format!("目录请求失败: {e}")),
    };
    let models = parse_upstream_catalog(&body);
    if models.is_empty() {
        // 诊断增强：附响应体摘要（截 200 字符），定位 200 状态下「结构不符」的
        // 真实形态（200 错误信封 / 多层嵌套 / 端点变更），避免只有 0 模型无从下手
        let text = serde_json::to_string(&body).unwrap_or_else(|_| format!("{body:?}"));
        // 需求（2026-12-24）：200 但结构不符预期 = 响应未正确处理，详情落 app.log
        crate::fs_utils::log_upstream_response_detail("wb_catalog_cn", 200, &text);
        // 五轮审查修复（A-M2）：Err 摘要先净化再截断（同上）
        let excerpt: String =
            crate::fs_utils::sanitize_upstream_body_for_log(&text).chars().take(200).collect();
        return Err(format!(
            "上游目录解析产出 0 个模型（响应结构与预期不符，body 摘要: {excerpt}），本地目录保持不变"
        ));
    }
    // 质量守门：全部条目的能力字段全零（倍率/档位/上下文皆空）= 字段链漂移信号
    // （2026-09 实测教训：agents 新形态下仅 maxOutputTokens 命中，产出 39 条全零目录）。
    // 有 id 无能力 = 噪音目录，拒绝落盘保持旧目录。
    if models
        .iter()
        .all(|m| m.rate == 0.0 && m.supported_efforts.is_empty() && m.context_length == 0)
    {
        return Err(format!(
            "上游目录 {} 个条目能力字段全空（倍率/档位/上下文均未解析到，字段链疑似漂移），本地目录保持不变",
            models.len()
        ));
    }
    let count = models.len();
    crate::store::db(data_dir)
        .kv_set(
            "wb_model_catalog",
            &WbCatalogFile {
                models,
                fetched_at: Some(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                ),
                ..Default::default()
            },
        )
        .map_err(|e| format!("写目录失败: {e}"))?;
    // 写路径显式失效（批次 A）：目录替换即时生效
    super::config_cache::invalidate(data_dir, "wb_model_catalog");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_has_15_models_and_unique_ids() {
        let c = builtin();
        assert_eq!(c.len(), 15);
        let mut ids: Vec<&str> = c.iter().map(|m| m.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 15);
    }

    #[test]
    fn hy3_effort_override_forces_high() {
        let c = builtin();
        let hy3 = find(&c, "hy3-x").unwrap();
        // 客户端请求 medium/xhigh 均被修正层强制为 high
        assert_eq!(hy3.resolve_effort(Some("medium")).as_deref(), Some("high"));
        assert_eq!(hy3.resolve_effort(Some("xhigh")).as_deref(), Some("high"));
        assert_eq!(hy3.resolve_effort(None).as_deref(), Some("high"));
    }

    #[test]
    fn effort_downgrade_picks_closest_supported() {
        let c = builtin();
        // deepseek-v4-flash 仅支持 low/medium：请求 high → 降级 medium
        let ds = find(&c, "deepseek-v4-flash").unwrap();
        assert_eq!(ds.resolve_effort(Some("high")).as_deref(), Some("medium"));
        assert_eq!(ds.resolve_effort(Some("low")).as_deref(), Some("low"));
        // 请求不支持的最小档以下 → 最低档
        assert_eq!(ds.resolve_effort(Some("minimal")).as_deref(), Some("low"));
        // 未请求 → 不下发
        assert_eq!(ds.resolve_effort(None), None);
    }

    #[test]
    fn find_is_case_insensitive_and_unknown_returns_none() {
        let c = builtin();
        assert!(find(&c, "GLM-5.3").is_some());
        assert!(find(&c, "glm-5.3").is_some());
        assert!(find(&c, "not-a-model").is_none());
    }

    // ==================== T5.1/F-37 动态解析 ====================

    // ==================== Intl /v3/config 解析（2026-10-15）====================

    /// 合成锚点：对象形态 agents.cli.models + 多候选字段宽容取值。
    /// 真实响应的字段名以实抓为准（R-5 锚点：UA 带 CLI 段下发 agents[cli].models）；
    /// 本测试锁定解析契约：id 小写归一 / display 回落 / rate 多候选 / efforts 数组。
    #[test]
    fn parse_v3_config_object_shape_tolerant_fields() {
        let body: Value = serde_json::json!({
            "agents": { "cli": { "models": [
                {
                    "id": "DeepSeek-V4.1-Flash",
                    "name": "DeepSeek V4.1 Flash",
                    "contextLength": 131072,
                    "maxOutputTokens": 8192,
                    "rate": 0.03,
                    "supportedEfforts": ["low", "medium"]
                },
                {
                    "model": "gpt-6-astra",
                    "title": "GPT-6 Astra",
                    "contextWindow": 262144,
                    "creditRate": 1.5,
                    "efforts": ["high"]
                },
                { "name": "no-id-entry" },
                { "id": "DeepSeek-V4.1-Flash", "rate": 9.9 }
            ]}}
        });
        let m = parse_v3_config(&body);
        // 4 条目 → 按 id 去重 1 条 = 3（no-id-entry 以 name 兜底为 id，保留）
        assert_eq!(m.len(), 3);
        let ds = m.iter().find(|x| x.id == "deepseek-v4.1-flash").unwrap();
        assert_eq!(ds.display, "DeepSeek V4.1 Flash");
        assert_eq!(ds.context_length, 131072);
        assert_eq!(ds.max_tokens, 8192);
        assert_eq!(ds.rate, 0.03);
        assert_eq!(ds.supported_efforts, vec!["low".to_string(), "medium".to_string()]);
        let gpt = m.iter().find(|x| x.id == "gpt-6-astra").unwrap();
        // id 字段缺失回落 model 键；倍率回落 creditRate 候选
        assert_eq!(gpt.rate, 1.5);
        assert_eq!(gpt.context_length, 262144);
        assert_eq!(gpt.supported_efforts, vec!["high".to_string()]);
    }

    /// 数组形态 agents[{id:"cli",models}] + 顶层 models 兜底均可达；
    /// 结构不符（空对象）产 0 条（由 buddy_ai_fetch_and_replace 拒绝落盘）
    #[test]
    fn parse_v3_config_array_shape_and_degenerate() {
        let arr: Value = serde_json::json!({
            "agents": [ { "id": "cli", "models": [ { "id": "kimi-k3", "rate": 1.62 } ] } ]
        });
        let m = parse_v3_config(&arr);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].id, "kimi-k3");
        assert_eq!(m[0].rate, 1.62);

        let top: Value = serde_json::json!({ "models": [ { "id": "glm-5.3", "ratio": 0.78 } ] });
        let m2 = parse_v3_config(&top);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].rate, 0.78);

        assert!(parse_v3_config(&serde_json::json!({})).is_empty());
        assert!(parse_v3_config(&serde_json::json!({"agents": {"cli": {"models": []}}})).is_empty());
    }

    /// **实抓锚点（2026-10-16 CLI 首抓）**：data 信封 + agents 数组（description
    /// "cli agent"，无 id 键）+ models 字符串数组清单 + data.models 元数据对象数组
    /// （credits 字符串倍率，与客户端 UI 完全一致）。锁定：倍率实抓优先、
    /// 免费档 x0.00 不被静态回填覆盖、路由槽位别名剔除、缺失字段静态回填。
    #[test]
    fn parse_v3_config_eats_real_2026_10_16_capture() {
        let body: Value = serde_json::json!({
            "code": 0,
            "data": {
                "$schema": "product-schema.json",
                "agents": [
                    {
                        "commands": ["init", "compact"],
                        "description": "cli agent",
                        "instructions": "cli-agent-prompt",
                        "modelTags": ["craft"],
                        "models": ["default-model", "deepseek-v4.1-flash", "glm-5.3", "kimi-k3"]
                    }
                ],
                "models": [
                    {"credits": "x0.34 credits", "id": "default-model", "name": "Default"},
                    {"credits": "x0.00", "id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash",
                     "maxInputTokens": 131072, "supportsImages": true},
                    {"credits": "x0.79", "id": "glm-5.3", "name": "GLM-5.3",
                     "reasoning": {"canDisableThinking": false, "defaultEffort": "medium",
                                   "summary": "auto", "supportedEfforts": ["low", "medium", "high"]}},
                    {"credits": "x1.62", "id": "kimi-k3", "name": "Kimi K3",
                     "maxInputTokens": 200000, "maxOutputTokens": 48000}
                ]
            }
        });
        let m = parse_v3_config(&body);
        // 路由槽位 default-model 按黑名单剔除 = 3 条
        assert_eq!(m.len(), 3);
        assert!(m.iter().all(|x| x.id != "default-model"), "路由别名不入目录");
        // 倍率实抓：credits 字符串直读，与客户端 UI 一致
        let glm = m.iter().find(|x| x.id == "glm-5.3").unwrap();
        assert!((glm.rate - 0.79).abs() < 1e-9);
        assert_eq!(glm.display, "GLM-5.3", "动态 name 优先于内置 display");
        assert_eq!(glm.supported_efforts, vec!["low", "medium", "high"], "reasoning 嵌套档位");
        // 免费档 x0.00：实抓 0.0 保留，不被内置倍率/1.0 占位覆盖
        let ds = m.iter().find(|x| x.id == "deepseek-v4.1-flash").unwrap();
        assert!((ds.rate - 0.0).abs() < 1e-9);
        assert_eq!(ds.context_length, 131072, "maxInputTokens 上下文");
        assert!(ds.supports_image);
        // data.models 覆盖完整时内置表不回填（kimi-k3 命中元数据）
        let k3 = m.iter().find(|x| x.id == "kimi-k3").unwrap();
        assert!((k3.rate - 1.62).abs() < 1e-9);
        assert_eq!(k3.max_tokens, 48000);
    }

    /// 元数据缺失兜底（data.models 未覆盖 / 旧形态纯 id 清单）：
    /// 内置表命中 → 继承 display/rate/上下文；未命中 → 保留 NaN 哨兵
    ///（审查 M2/M5 防假定价：不再 1.0 占位——占位值会被 unified_catalog
    /// rate_of 的 is_finite() 放行成假定价；NaN 序列化为 null，前端按「—」显示）
    #[test]
    fn parse_v3_config_static_fallback_for_missing_metadata() {
        let body: Value = serde_json::json!({
            "code": 0,
            "data": {
                "agents": [
                    {"description": "cli agent",
                     "models": ["deepseek-v4.1-flash", "glm-5.3", "brand-new-model"]}
                ]
            }
        });
        let m = parse_v3_config(&body);
        assert_eq!(m.len(), 3);
        let ds = m.iter().find(|x| x.id == "deepseek-v4.1-flash").unwrap();
        assert_eq!(ds.display, "DeepSeek V4.1 Flash", "内置表继承 display");
        let k3 = m.iter().find(|x| x.id == "brand-new-model").unwrap();
        assert_eq!(k3.display, "brand-new-model");
        assert!(k3.rate.is_nan(), "未命中内置表 → 保留 NaN 哨兵（M2/M5 防假定价）");
    }

    #[test]
    fn parse_upstream_catalog_three_container_shapes() {
        let entry = serde_json::json!({
            "id": "GLM-5.5",
            "displayName": "GLM 5.5",
            "contextLength": 200000,
            "maxTokens": 96000,
            "inputModalities": ["text", "image"],
            "supportedEfforts": ["low", "medium", "high"],
            "rate": 0.99,
        });
        let root = serde_json::json!([entry.clone()]);
        let data = serde_json::json!({"data": [entry.clone()]});
        let models = serde_json::json!({"models": [entry.clone()]});
        for body in [root, data, models] {
            let out = parse_upstream_catalog(&body);
            assert_eq!(out.len(), 1, "container shape");
            let m = &out[0];
            assert_eq!(m.id, "glm-5.5");
            assert_eq!(m.display, "GLM 5.5");
            assert_eq!(m.context_length, 200000);
            assert_eq!(m.max_tokens, 96000);
            assert!(m.supports_image, "inputModalities 含 image");
            assert_eq!(m.supported_efforts, vec!["low", "medium", "high"]);
            assert!((m.rate - 0.99).abs() < 1e-9);
            assert!(m.effort_override.is_none(), "修正层不从上游读");
        }
    }

    #[test]
    fn parse_upstream_catalog_tolerates_missing_fields_and_garbage() {
        // 有能力字段但缺其他字段 → 零值默认，不报错
        let out = parse_upstream_catalog(&serde_json::json!({"data": [
            {"id": "M1", "credits": "x0.10"}, {"model": "M2", "maxOutputTokens": 4096},
        ]}));
        assert_eq!(out.len(), 2);
        assert!(out[0].id == "m1" && out[1].id == "m2");
        assert!(!out[0].supports_image);
        assert!(out[0].supported_efforts.is_empty());
        assert!((out[0].rate - 0.10).abs() < 1e-9);
        assert_eq!(out[1].max_tokens, 4096);
        // 裸 id 条目（无任何能力字段）→ 当噪音过滤
        let out = parse_upstream_catalog(&serde_json::json!({"data": ["junk", {"displayName": "无id"}, 42, {"id": "bare"}]}));
        assert!(out.is_empty());
        // 完全无关结构 → 空列表（调用方保持本地目录不变）
        assert!(parse_upstream_catalog(&serde_json::json!({"foo": 1})).is_empty());
        assert!(parse_upstream_catalog(&serde_json::json!("text")).is_empty());
    }

    #[test]
    fn parse_upstream_catalog_numeric_and_string_fields() {
        let body = serde_json::json!({"data": [
            {"id": "hy5", "contextLength": "1000000", "rate": "0.35", "modalities": ["image_url"]},
        ]});
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].context_length, 1_000_000, "字符串数值宽容解析");
        assert!((out[0].rate - 0.35).abs() < 1e-9);
        assert!(out[0].supports_image, "modalities 别名键");
    }

    #[test]
    fn parse_upstream_catalog_data_object_with_agents() {
        // 防御形态：data 为对象，agents[] 挂在对象字段下（每 agent 内嵌完整模型对象——
        // 带能力字段才认；2026-09 抓包实测上游真实形态为字符串 id 数组，见
        // parse_upstream_catalog_2026_09_copilot_real_shape）
        let entry = serde_json::json!({
            "id": "glm-5.3",
            "displayName": "GLM 5.3",
            "contextLength": 200000,
            "inputModalities": ["text", "image"],
        });
        let body = serde_json::json!({
            "code": 0,
            "data": {
                "agents": [
                    {"commands": ["init", "compact", "statusline", "insights"], "models": [entry.clone()]},
                    {"commands": ["init"], "models": [{"id": "hy4-preview", "displayName": "Hy4 Preview", "maxOutputTokens": 8192}]},
                ]
            }
        });
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 2, "agents 内嵌 models 展开");
        assert_eq!(out[0].id, "glm-5.3");
        assert!(out[0].supports_image);
        assert_eq!(out[1].id, "hy4-preview");
    }

    #[test]
    fn parse_upstream_catalog_agents_without_capability_are_noise() {
        // 2026-09 实测修正：agent 条目（无 models 子数组）不是模型人格——
        // 仅 id/name/commands 的 agent（general-purpose/compact 等）一律剔除
        let body = serde_json::json!({
            "code": 0,
            "data": {
                "agents": [
                    {"id": "kimi-k3", "name": "Kimi K3", "commands": ["init", "compact"]},
                    {"name": "general-purpose", "description": "general-purpose agent", "instructions": "x", "tools": []},
                ]
            }
        });
        assert!(parse_upstream_catalog(&body).is_empty(), "agent 条目不再进目录");
    }

    #[test]
    fn parse_upstream_catalog_2026_09_copilot_real_shape() {
        // 2026-09-19 copilot.tencent.com/console/enterprises/personal/models 抓包固化：
        // data.agents[].models 是字符串 id 数组（cli 主 agent = 客户端模型菜单白名单）；
        // 真实模型元数据在 data.models[]，倍率 credits="x0.05 credits"、档位嵌套
        // reasoning.supportedEfforts / reasoning.effort 单档、上下文 maxInputTokens、
        // 图片 supportsImages±disabledMultimodal；
        // 过滤：cli 白名单之外剔除（default/glm-4.6 等），黑名单剔除 auto/hunyuan-chat
        let body = serde_json::json!({
            "code": 0, "msg": "OK",
            "data": {
                "endpoint": "https://copilot.tencent.com",
                "mergeStrategy": "merge",
                "agents": [
                    {"commands": ["init", "compact"], "description": "cli agent",
                     "models": ["auto", "hy3", "hy3-x", "glm-5.3", "glm-5.0"], "name": "cli", "tags": ["cli", "default"]},
                    {"description": "general-purpose agent", "instructions": "x",
                     "name": "general-purpose", "tags": ["cli", "general-purpose"], "tools": []},
                    {"description": "compact agent", "instructions": "x", "name": "compact", "tools": []},
                ],
                "models": [
                    {"credits": "x2.20 credits", "id": "auto", "name": "Auto",
                     "maxInputTokens": 256000, "maxOutputTokens": 32000,
                     "onlyReasoning": true, "reasoning": {"effort": "high"}, "supportsImages": true},
                    {"credits": "x0.00 credits", "id": "hy3", "name": "Hy3",
                     "maxInputTokens": 192000, "maxOutputTokens": 64000,
                     "onlyReasoning": true, "reasoning": {"effort": "high", "summary": "auto"},
                     "supportsImages": true, "supportsReasoning": true,
                     "tags": ["craft", "badge:限时免费:#FF0000"], "vendor": "j"},
                    {"credits": "x0.05", "id": "hy3-x", "name": "Hy3",
                     "maxInputTokens": 192000, "maxOutputTokens": 64000,
                     "reasoning": {"canDisableThinking": false, "defaultEffort": "high",
                                   "summary": "auto", "supportedEfforts": ["low", "high"]},
                     "supportsImages": true, "vendor": "j"},
                    {"credits": "x0.79", "disabledMultimodal": true, "id": "glm-5.0",
                     "maxInputTokens": 200000, "maxOutputTokens": 48000, "name": "GLM-5.0",
                     "reasoning": {"effort": "medium"}, "supportsImages": true, "vendor": "e"},
                    {"credits": "x0.23 credits", "id": "default", "name": "Default",
                     "maxInputTokens": 200000, "maxOutputTokens": 24000, "supportsToolCall": true},
                    {"id": "hunyuan-chat", "maxInputTokens": 200000, "maxOutputTokens": 8192,
                     "name": "Hunyuan-Turbos", "supportsImages": false},
                ],
            }
        });
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 3, "cli 白名单内真模型：hy3/hy3-x/glm-5.0；auto/default/hunyuan-chat 剔除");
        assert!(out.iter().all(|m| m.id != "auto"), "auto 属黑名单（白名单命中也剔除）");
        assert!(out.iter().all(|m| m.id != "default"), "default 不在 cli 白名单");
        assert!(out.iter().all(|m| m.id != "hunyuan-chat"), "hunyuan-chat 黑名单 + 不在白名单");
        let hy3 = out.iter().find(|m| m.id == "hy3").unwrap();
        assert!((hy3.rate - 0.0).abs() < 1e-9, "credits 带单位尾巴解析为数值");
        assert_eq!(hy3.supported_efforts, vec!["high"], "reasoning.effort 固定单档");
        assert_eq!(hy3.context_length, 192_000);
        assert!(hy3.supports_image);
        let hy3x = out.iter().find(|m| m.id == "hy3-x").unwrap();
        assert!((hy3x.rate - 0.05).abs() < 1e-9);
        assert_eq!(hy3x.supported_efforts, vec!["low", "high"], "reasoning.supportedEfforts 嵌套数组");
        let glm50 = out.iter().find(|m| m.id == "glm-5.0").unwrap();
        assert!((glm50.rate - 0.79).abs() < 1e-9);
        assert!(!glm50.supports_image, "disabledMultimodal=true 压制 supportsImages");
        assert_eq!(glm50.supported_efforts, vec!["medium"]);
    }

    #[test]
    fn parse_upstream_catalog_without_cli_agent_keeps_denylist_only() {
        // 无 cli 主 agent（旧形态/端点变更）→ 不做白名单过滤，仅黑名单兜底
        let body = serde_json::json!({
            "code": 0,
            "data": {
                "models": [
                    {"credits": "x0.10", "id": "m-1", "name": "M1", "maxInputTokens": 100000},
                    {"credits": "x2.20", "id": "default", "name": "Default", "maxInputTokens": 200000},
                    {"id": "hunyuan-chat", "maxInputTokens": 200000, "maxOutputTokens": 8192},
                ],
            }
        });
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "m-1");
    }

    #[test]
    fn parse_upstream_catalog_deep_scan_fallback_and_dedupe() {
        // 定向容器全不命中 → 全树深扫兜底（要求非空字符串显式 id + 能力特征）
        let body = serde_json::json!({"x": {"y": [{"meta": 1}, {"model": "unknown-model", "credits": "x1.0"}]}});
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "unknown-model");
        // 同 id 去重（保留首个）
        let body = serde_json::json!({"data": [{"id": "M1", "credits": "x0.1"}, {"id": "M1", "credits": "x0.2"}, {"id": "m1", "credits": "x0.3"}]});
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 1, "大小写不敏感去重");
        // 数字 id / 空 id / 纯噪音不进深扫结果
        let body = serde_json::json!({"a": {"id": 3}, "b": {"id": ""}, "c": {"id": "ok-model", "maxOutputTokens": 1024}});
        let out = parse_upstream_catalog(&body);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "ok-model");
    }
}
