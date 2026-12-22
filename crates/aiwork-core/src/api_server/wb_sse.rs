//! WorkBuddy 上游 SSE 解析与协议输出（T2.1/F-28）
//!
//! WB 上游 `/v2/chat/completions` 只回 OpenAI 风格 SSE（`data: {chunk}` …
//! `data: [DONE]`），与 SOLO 上游的事件格式（event:output/thought/token_usage）
//! 不同，故独立实现：
//! - 流式：OpenAI chunk 归一化后按客户端协议转发（OpenAI / text / Anthropic）；
//! - 非流式：本地聚合为单个 OpenAI completion（tool_calls delta 按 index 合并、
//!   帧归一化），再按协议转换（§3.9 ①）。
//!
//! 输入统一为行迭代器（便于首字超时等上层封装），不直接持有 Reader。

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde_json::{json, Value};

use super::sse::normalize_openai_usage;
use super::wb_upstream::{InterruptibleLines, LINE_POLL};
use crate::api_server::routes::stream_msg_or_fallback;

/// 工具名逆向回改映射（issue #150/#158 P1-2）：请求侧 apply_tool_alias_forward
/// 产出的别名→原名逆映射，按请求作用域（与账号/轮换无关）；None = 无工具别名。
/// 与 sse.rs（Trae 池）同型——wb_sse 服务 Qoder/Buddy/custom 多池，池侧按需传 None
pub type ToolAliasReverse = std::collections::HashMap<String, String>;

/// 工具名逆向回改（同 sse.rs::rename_tool_back）：响应侧把上游所见别名换回
/// 客户端原名——客户端按名匹配响应 tool_calls/tool_use，单向改名即废。
/// None / 未命中 = 原样
fn rename_tool_back(map: Option<&ToolAliasReverse>, name: &mut String) {
    if let Some(orig) = map.and_then(|m| m.get(name.as_str())) {
        *name = orig.clone();
    }
}

/// WB 上游单个 SSE 事件（已归一化）
#[derive(Debug)]
pub enum WbEvent {
    /// 标准 OpenAI chunk：choices[0] 的 delta + finish_reason + 顶层 usage
    Chunk {
        delta: Value,
        finish: String,
        usage: Option<Value>,
        /// 客户端请求 id（原样透传）
        id: String,
    },
    Error {
        code: i64,
        msg: String,
    },
    Done,
}

/// 行迭代 → 事件流的解析器（SSE 多行 data 合并；`: ` 注释行跳过）
pub struct WbSseParser<L: Iterator<Item = String>> {
    lines: L,
    /// 跨行 data 缓冲
    data: String,
    done: bool,
}

impl<L: Iterator<Item = String>> WbSseParser<L> {
    pub fn new(lines: L) -> Self {
        Self { lines, data: String::new(), done: false }
    }

    pub fn next_event(&mut self) -> Option<WbEvent> {
        if self.done {
            return None;
        }
        loop {
            let line = self.lines.next()?;
            if let Some(ev) = self.feed_line(&line) {
                return Some(ev);
            }
        }
    }

    /// 单行喂入：返回该行触发的事件（跨行 data 拼接 + 紧凑流兼容 + `:` 注释跳过）。
    /// 供 next_event 与 next_event_polling 共用（逻辑与拆分前逐行等价）
    fn feed_line(&mut self, line: &str) -> Option<WbEvent> {
        let line = line.trim_end();
        if line.is_empty() {
            if self.data.is_empty() {
                return None;
            }
            let payload = std::mem::take(&mut self.data);
            if let Some(ev) = parse_data(&payload) {
                if matches!(ev, WbEvent::Done) {
                    self.done = true;
                }
                return Some(ev);
            }
            return None;
        }
        if line.starts_with(':') {
            return None; // SSE 注释（keep-alive 等）
        }
        if let Some(rest) = line.strip_prefix("data:") {
            self.data.push_str(rest.trim_start());
            // 紧凑流兼容（部分上游不按「空行分隔」发帧）：
            // 缓冲已是完整载荷（[DONE] 或完整 JSON）→ 立即产出，不等空行；
            // 否则继续按 SSE 规范做多行 data 拼接
            let t = self.data.trim();
            let complete = t == "[DONE]"
                || (t.starts_with('{') && serde_json::from_str::<Value>(t).is_ok());
            if complete {
                let payload = std::mem::take(&mut self.data);
                if let Some(ev) = parse_data(&payload) {
                    if matches!(ev, WbEvent::Done) {
                        self.done = true;
                    }
                    return Some(ev);
                }
            }
        }
        // 其余行（event:/id:/retry:/未知）忽略：WB 上游标准 OpenAI 流
        None
    }
}

impl WbSseParser<InterruptibleLines> {
    /// 取出留存的首个底层读错误（issue #158 P2-2）：仅本解析器直接持有
    /// InterruptibleLines 时可用（custom 池流式直连 `from_reader` 行源）；
    /// 竞速桥接路径（`from_iterator`）的读错误在 wb_upstream 共享槽，由
    /// 路由层取出合并，本方法恒 None
    pub fn take_read_error(&mut self) -> Option<std::io::Error> {
        self.lines.take_read_error()
    }

    /// 停滞感知取事件（WB 路由流式专用）：行源为可中断行源，上游停滞窗口内
    /// 周期性醒来检查客户端断连（client_gone，通常为 tx.is_closed()）——
    /// 断连即返回 None 终止转发，释放上游连接与账号并发槽；未断连则继续等待
    pub fn next_event_polling(
        &mut self,
        poll: Duration,
        client_gone: &dyn Fn() -> bool,
    ) -> Option<WbEvent> {
        if self.done {
            return None;
        }
        loop {
            let line = match self.lines.next_timeout(poll) {
                Ok(Some(line)) => line,
                Ok(None) => return None, // 流结束（读错误折叠为 EOF；take_read_error 掐断哨兵已全池接线：Trae sse.rs 流式/聚合、qoder err_slot、custom 直连）
                Err(()) => {
                    if client_gone() {
                        return None; // 客户端已断连：终止，不再读上游
                    }
                    continue; // 仅停滞未断连：继续等待
                }
            };
            if let Some(ev) = self.feed_line(&line) {
                return Some(ev);
            }
        }
    }
}

/// 码道（CodeArts）帧内错误码提取：`error_code` 是字符串业务码
/// （`TM.00001041` / `InferHub.001001005.400` / `ModelArts.81003.401`），
/// 数值形态解析不了，统一折叠为 1（非 0 即「有错」，数值仅用于
/// `is_empty_completion` 之类按 0 判空的旧口径安全）。
/// 返回 (数值码, 原始码字面量)：原始码必须进 message，否则归因与
/// 分类（并发上限 / 参数错 / 模型抖动）全部丢失。
fn codearts_error_of(v: &Value) -> Option<(i64, String)> {
    let raw = v
        .get("error_code")
        .and_then(|c| c.as_str().or_else(|| c.as_i64().map(|_| "")))
        .or_else(|| v.get("errorCode").and_then(Value::as_str))?;
    if raw.is_empty() {
        // error_code 为数值形态：视为有错，码值直接取用
        let n = v.get("error_code").and_then(Value::as_i64).unwrap_or(0);
        if n == 0 {
            return None;
        }
        return Some((n, n.to_string()));
    }
    Some((1, raw.to_string()))
}

/// 解析单条 data 载荷
fn parse_data(data: &str) -> Option<WbEvent> {
    let t = data.trim();
    if t.is_empty() {
        return None;
    }
    if t == "[DONE]" {
        return Some(WbEvent::Done);
    }
    let v: Value = match serde_json::from_str(t) {
        Ok(v) => v,
        Err(_) => return None,
    };
    // 码道错误帧（HTTP 200 + `error_code`/`error_msg`）：上游把并发会话上限
    // （TM.00001041）、参数不合法（InferHub.001001005）、模型抖动
    // （ModelArts.81003）等全塞在帧里下发。不认它就会落进下方 Chunk 分支
    // 产出空 delta → 流结束零内容 → -9901「空完成」，真实原因被彻底吞掉，
    // 账号还被误计 Server 熔断 30 分钟。只对「无 choices」的帧生效，
    // 带正文的 chunk 不受影响。
    if v.get("choices").map_or(true, |c| c.is_null()) {
        if let Some((code, raw)) = codearts_error_of(&v) {
            let detail = v
                .get("error_msg")
                .or_else(|| v.get("errorMsg"))
                .or_else(|| v.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("upstream error");
            return Some(WbEvent::Error {
                code,
                msg: format!("{raw} {detail}").trim().to_string(),
            });
        }
    }
    // 错误帧：{"error": {...}}（与 OpenAI 一致；兼容顶层 code/message）。
    // filter null：{"error": null} 非错误帧（部分网关心跳形态），不得产生伪错误
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        // 码道偶尔把 error_code/error_msg 再包一层 error
        if let Some((code, raw)) = codearts_error_of(err) {
            let detail = err
                .get("error_msg")
                .or_else(|| err.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("upstream error");
            return Some(WbEvent::Error {
                code,
                msg: format!("{raw} {detail}").trim().to_string(),
            });
        }
        let msg = err
            .get("message")
            .or_else(|| err.get("msg"))
            .and_then(|m| m.as_str())
            .unwrap_or("upstream error")
            .to_string();
        // 审查修复（M1）：错误码宽口径提取——code 为字符串形态（如 "4001"）时
        // parse 成功即取值，避免落 0 丢失 classify_wb_error 的模型级豁免判定依据
        let code = err
            .get("code")
            .and_then(|c| c.as_i64().or_else(|| c.as_str().and_then(|s| s.parse::<i64>().ok())))
            .unwrap_or(0);
        return Some(WbEvent::Error { code, msg });
    }
    // 顶层错误形态（issue #123）：渠道风控直发 {"code":11128,"msg":"request
    // illegal",...}（无 error 包裹、无 choices）——此前落入 Chunk 分支产出
    // 空 delta → 空完成黑洞，11128 身份彻底丢失。识别为流内错误交由调用方
    // 处置（口径与 error 包裹帧一致）。map_or true："choices": null 同样
    // 视为无 choices（Some(Value::Null) 会绕过 is_none 漏检）
    if v.get("choices").map_or(true, |c| c.is_null()) {
        let code = v
            .get("code")
            .and_then(|c| c.as_i64().or_else(|| c.as_str().and_then(|s| s.parse::<i64>().ok())))
            .unwrap_or(0);
        if code >= 400 {
            let msg = v
                .get("msg")
                .or_else(|| v.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("upstream error")
                .to_string();
            return Some(WbEvent::Error { code, msg });
        }
    }
    let choice = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first());
    let delta = choice
        .and_then(|c| c.get("delta"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|f| f.as_str())
        .unwrap_or("")
        .to_string();
    let usage = v.get("usage").filter(|u| u.is_object()).cloned();
    let id = v.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
    Some(WbEvent::Chunk { delta, finish, usage, id })
}

type Sender = tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>;

// ==================== Responses SSE 投影（T4.1/F-40） ====================

/// Responses SSE 事件帧：event + data（type 与 event 同名，Codex 按 data.type 解析）
fn resp_send(tx: &Sender, event: &str, data: Value) {
    let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
        "event: {}\ndata: {}\n\n",
        event, data
    ))));
}

/// 构造 Responses response 对象（created/in_progress/completed/failed 共用骨架）
pub(crate) fn responses_object(
    id: &str,
    model: &str,
    status: &str,
    output: Vec<Value>,
    usage: Option<&Value>,
) -> Value {
    let mut obj = json!({
        "id": id,
        "object": "response",
        "created_at": now_ts(),
        "status": status,
        "model": model,
        "output": output,
        "parallel_tool_calls": true,
        "tool_choice": "auto",
        "tools": [],
        "incomplete_details": null,
        "error": null,
    });
    if let Some(u) = usage {
        let (it, ot) = u64_pair(u);
        obj["usage"] = json!({
            "input_tokens": it,
            "input_tokens_details": {"cached_tokens": cached_tokens_of(u)},
            "output_tokens": ot,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": it + ot,
        });
    }
    obj
}

/// 流式转发：WB SSE → 客户端协议帧（扩展返回）
///
/// 返回 (流内错误, 是否已发送过数据, 流内失败已就地下发, usage)：
/// - error_info：尚未向下游发送任何数据时捕获的流内错误（调用方据此换号重试）；
/// - failed_inline：流内失败事件（response.failed / error 帧）已就地透传客户端——
///   调用方不得再按成功收尾（不记成功、不清冷却、不绑定粘性），也不应重试
///   （错误已原样给到客户端，重试会造成重复流）。
/// - 行源须为可中断行源：上游停滞期间每 LINE_POLL 检查一次客户端断连
///   （tx.is_closed()），断连即终止转发（上游连接与账号并发槽随 Drop 释放）
// 宏内末次赋值（text_block_open）在收尾路径后不再读取，属预期行为（对齐 sse.rs）
#[allow(unused_assignments)]
pub fn stream_forward_ex(
    lines: InterruptibleLines,
    tx: &Sender,
    proto: crate::api_server::routes::Protocol,
    chat_id: &str,
    model: &str,
    encoded: &HashSet<String>,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<(i64, String)>, bool, bool, Option<Value>) {
    let mut parser = WbSseParser::new(lines);
    let mut sent_any = false;
    let mut failed_inline = false;
    // 真实内容标记（正文/思考链/工具调用任一非空）：空完成（影子风控）检测依据
    // （issue #57）；占位帧（Responses created / 空 delta chunk）不计入
    let mut has_content = false;
    let mut usage: Option<Value> = None;
    let mut error_info: Option<(i64, String)> = None;

    macro_rules! send {
        ($s:expr) => {
            let _ = tx.blocking_send(Ok(bytes::Bytes::from($s)));
        };
    }

    // Anthropic 输出状态
    let mut message_started = false;
    let mut text_block_open = false;
    // T5.3/F-62：思考链 thinking 块（在文本块之前输出）
    let mut thinking_block_open = false;
    let mut block_index: i64 = -1;

    let anthropic_start = |tx: &Sender, message_started: &mut bool, chat_id: &str, model: &str| {
        if !*message_started {
            *message_started = true;
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                "event: message_start\ndata: {}\n\n",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": chat_id, "type": "message", "role": "assistant",
                        "model": model, "content": [],
                        "stop_reason": null, "stop_sequence": null,
                        "usage": {
                            "input_tokens": 0, "output_tokens": 0,
                            "cache_read_input_tokens": 0,
                            "cache_creation_input_tokens": 0,
                        },
                    },
                })
            ))));
        }
    };

    // Anthropic tool_use 块缓冲（index → (id,name,args)）
    let mut tool_buf: BTreeMap<i64, (String, String, String)> = BTreeMap::new();
    // 上游最后携带的 finish_reason（P1 修复：Anthropic message_delta 按此映射 stop_reason）
    let mut last_finish = String::new();
    // 已执行 finish_stream 标记：Done 分支收尾后，循环后的 EOF 断流兜底
    // 不得再次触发（否则每条成功流 [DONE]/message_stop 重复下发）
    let mut finished = false;
    // issue #96：OpenAI 透传 role 只保留首个下发帧（Buddy 上游逐帧携带 role，
    // 违反 OpenAI 流式惯例 role 仅出现在首个 delta）
    let mut openai_role_sent = false;

    // Responses 输出状态（T4.1/F-40）
    let mut resp_created = false;
    let mut resp_msg_open = false;
    let mut resp_text = String::new();
    let mut resp_output_index: i64 = -1;
    // 思考项状态（T5.3/F-62 补漏，issue #285）：reasoning item 先于 message 打开；
    // 各项打开时锁定 output_index——交错打开（text→reasoning）时后续项的
    // index 不受影响，收尾 done 帧与 completed 数组序都按锁定 index 对齐
    let mut resp_reasoning_open = false;
    let mut resp_reasoning_text = String::new();
    let mut resp_reasoning_index: i64 = -1;
    let mut resp_msg_index: i64 = -1;

    macro_rules! resp_ensure_created {
        () => {
            if !resp_created {
                resp_created = true;
                resp_send(
                    tx,
                    "response.created",
                    json!({
                        "type": "response.created",
                        "response": responses_object(chat_id, model, "in_progress", vec![], None),
                        "sequence_number": 0,
                    }),
                );
            }
        };
    }

    // 正常收尾序列（审查 P1-5）：上游 Done 与「EOF 断流但有内容」共用，
    // 按协议补齐终止帧，避免严格客户端因未闭合的 content_block / message 项挂起
    macro_rules! finish_stream {
        () => {
            match proto {
                crate::api_server::routes::Protocol::Anthropic => {
                    anthropic_start(tx, &mut message_started, chat_id, model);
                    if thinking_block_open {
                        thinking_block_open = false;
                        let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                            "event: content_block_stop\ndata: {}\n\n",
                            json!({"type":"content_block_stop","index":block_index})
                        ))));
                    }
                    if text_block_open {
                        text_block_open = false;
                        let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                            "event: content_block_stop\ndata: {}\n\n",
                            json!({"type":"content_block_stop","index":block_index})
                        ))));
                    }
                    // 工具块统一在文本块之后输出
                    for (i, (_k, (tid, name, args))) in tool_buf.iter().enumerate() {
                        let idx = block_index + 1 + i as i64;
                        let id = if tid.is_empty() { format!("toolu_{}_{}", chat_id, i) } else { tid.clone() };
                        let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                            "event: content_block_start\ndata: {}\n\n",
                            json!({"type":"content_block_start","index":idx,
                                   "content_block":{"type":"tool_use","id":id,"name":name,"input":{}}})
                        ))));
                        if !args.is_empty() {
                            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                                "event: content_block_delta\ndata: {}\n\n",
                                json!({"type":"content_block_delta","index":idx,
                                       "delta":{"type":"input_json_delta","partial_json":args}})
                            ))));
                        }
                        let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                            "event: content_block_stop\ndata: {}\n\n",
                            json!({"type":"content_block_stop","index":idx})
                        ))));
                    }
                    let (it, ot) = usage.as_ref().map(u64_pair).unwrap_or((0, 0));
                    let cached = usage.as_ref().map(cached_tokens_of).unwrap_or(0);
                    let cache_write = usage.as_ref().map(cache_write_tokens_of).unwrap_or(0);
                    // P1 修复：stop_reason 按上游 finish_reason 映射，工具块存在时
                    // 必为 tool_use（原硬编码 end_turn 与已输出的 tool_use 块矛盾）
                    let stop_reason = if !tool_buf.is_empty() {
                        "tool_use"
                    } else {
                        finish_to_stop(&last_finish)
                    };
                    let mut delta_usage = json!({"input_tokens":it,"output_tokens":ot});
                    // 缓存读/写 tokens 透出（对齐 sse.rs Anthropic 出口；>0 才带）
                    if cached > 0 {
                        delta_usage["cache_read_input_tokens"] = json!(cached);
                    }
                    if cache_write > 0 {
                        delta_usage["cache_creation_input_tokens"] = json!(cache_write);
                    }
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                        "event: message_delta\ndata: {}\n\n",
                        json!({
                            "type":"message_delta",
                            "delta":{"stop_reason":stop_reason,"stop_sequence":null},
                            "usage": delta_usage,
                        })
                    ))));
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                        "event: message_stop\ndata: {}\n\n",
                        json!({"type":"message_stop"})
                    ))));
                }
                crate::api_server::routes::Protocol::Responses => {
                    // 未产出任何 chunk 也补 created，保证事件序列完整
                    resp_ensure_created!();
                    // 已打开项按流中 output_index 升序组装（issue #285：reasoning
                    // 先于 message；交错打开时数组序仍与 output_index 一致），
                    // 收尾 done 帧用各自锁定 index，tool 项续接 output.len()
                    let mut opened: Vec<(i64, Value)> = Vec::new();
                    if resp_reasoning_open {
                        opened.push((resp_reasoning_index, json!({
                            "id": format!("{}_rs_0", chat_id),
                            "type": "reasoning",
                            "status": "completed",
                            "summary": [],
                            "content": [{"type": "reasoning_text", "text": &resp_reasoning_text}],
                        })));
                    }
                    if resp_msg_open {
                        opened.push((resp_msg_index, json!({
                            "id": format!("{}_msg_0", chat_id),
                            "type": "message",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": resp_text, "annotations": []}],
                        })));
                    }
                    opened.sort_by_key(|(i, _)| *i);
                    let mut output: Vec<Value> = Vec::new();
                    for (idx, item) in opened {
                        if item.get("type").and_then(|v| v.as_str()) == Some("reasoning") {
                            resp_send(tx, "response.reasoning_text.done", json!({
                                "type": "response.reasoning_text.done",
                                "item_id": format!("{}_rs_0", chat_id),
                                "output_index": idx,
                                "content_index": 0,
                                "text": &resp_reasoning_text,
                            }));
                        }
                        resp_send(tx, "response.output_item.done", json!({
                            "type": "response.output_item.done",
                            "output_index": idx,
                            "item": item,
                        }));
                        output.push(item);
                    }
                    // 工具调用缓冲统一在文本项之后完整输出
                    for (i, (_k, (tid, name, args))) in tool_buf.iter().enumerate() {
                        let idx = output.len() as i64;
                        let item_id = if tid.is_empty() {
                            format!("{}_fc_{}", chat_id, i)
                        } else {
                            tid.clone()
                        };
                        // 编码名 `<ns>__<name>` 还原为 Codex 可路由的 {name, namespace}
                        // 双字段（issue #93，与 wb_responses 非流式路径对齐）；
                        // F4 移植：仅对请求侧登记的编码名拆分——客户端原生扁平
                        // 工具名可能天然含 `__`（MCP 惯例），未登记者原样透传
                        let (nm, ns) = if encoded.contains(name.as_str()) {
                            crate::api_server::wb_responses::split_namespaced(name)
                        } else {
                            (name.clone(), None)
                        };
                        let mut item = json!({
                            "id": item_id,
                            "type": "function_call",
                            "status": "completed",
                            "call_id": if tid.is_empty() { format!("call_{}_{}", chat_id, i) } else { tid.clone() },
                            "name": nm,
                            "arguments": args,
                        });
                        if let Some(ns) = ns {
                            item["namespace"] = json!(ns);
                        }
                        let mut added = item.clone();
                        added["status"] = json!("in_progress");
                        added["arguments"] = json!("");
                        resp_send(tx, "response.output_item.added", json!({
                            "type": "response.output_item.added",
                            "output_index": idx,
                            "item": added,
                        }));
                        if !args.is_empty() {
                            resp_send(tx, "response.function_call_arguments.delta", json!({
                                "type": "response.function_call_arguments.delta",
                                "item_id": item["id"],
                                "output_index": idx,
                                "delta": args,
                            }));
                        }
                        resp_send(tx, "response.output_item.done", json!({
                            "type": "response.output_item.done",
                            "output_index": idx,
                            "item": item,
                        }));
                        output.push(item);
                    }
                    resp_send(tx, "response.completed", json!({
                        "type": "response.completed",
                        "response": responses_object(chat_id, model, "completed", output, usage.as_ref()),
                    }));
                }
                _ => {
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                }
            }
        };
    }

    loop {
        // 客户端断连快速检测（对齐 sse.rs「发送失败即断」）：send! 宏忽略发送
        // 失败，活跃流期间的断连依赖此处逐事件检查，最坏延迟一个事件的处理耗时；
        // 停滞期间的断连由 next_event_polling 的 Err 分支覆盖
        if tx.is_closed() {
            break;
        }
        match parser.next_event_polling(LINE_POLL, &|| tx.is_closed()) {
            None => break,
            Some(WbEvent::Done) => {
                if !has_content {
                    // 空完成（影子风控/上游异常）：不发任何收尾帧，以哨兵错误上抛
                    // 调用方换号重试（issue #57，不再把空响应伪装成正常完成）。
                    // 注：Responses 协议 created 仅在载荷帧时下发（噪声帧门控），
                    // 影子风控场景上游零载荷 chunk → 未发 created，换号重试干净
                    // 结构不变量（对照 sse.rs done 分支的 error_info.is_none() 守卫）：
                    // 此处 error_info 必为 None——error_info 唯一赋值点是 Error 分支，
                    // 且该分支无条件 break，error→done 序列不可达，故此处空完成哨兵
                    // 不会覆盖真实业务错误；未来若 Error 分支改为 continue 需同步补守卫
                    error_info = Some((
                        super::EMPTY_COMPLETION_CODE,
                        super::EMPTY_COMPLETION_MSG.to_string(),
                    ));
                    break;
                }
                // Done 与 EOF 断流共用收尾序列（P1-5 提取为 finish_stream!）
                finish_stream!();
                finished = true;
                sent_any = true;
                break;
            }
            Some(WbEvent::Error { code, msg }) => {
                if sent_any {
                    // 已有数据流出：就地透传错误并收尾（failed_inline 标记给调用方）；
                    // 空 message 兜底（issue #71）：inline 与延迟透传同防线
                    let msg = stream_msg_or_fallback(&msg, code);
                    match proto {
                        crate::api_server::routes::Protocol::Anthropic => {
                            let err = json!({"type":"error","error":{"type":"api_error","message":msg}});
                            send!(format!("event: error\ndata: {}\n\n", err));
                            // 流尾合成收口（与 routes::send_stream_error_full 同口径）：
                            // 仅 error 事件流未终止，等待收口的客户端会挂死；只补
                            // message_stop 不发 message_delta（stop_reason 无「错误」
                            // 官方枚举，严格 SDK 拒验）
                            send!("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
                        }
                        crate::api_server::routes::Protocol::Responses => {
                            // 流内错误 → response.failed（Responses 无 [DONE] 帧）
                            resp_ensure_created!();
                            let mut resp = responses_object(chat_id, model, "failed", vec![], None);
                            resp["error"] = json!({"code": code.to_string(), "message": msg});
                            resp_send(tx, "response.failed", json!({
                                "type": "response.failed",
                                "response": resp,
                            }));
                        }
                        _ => {
                            let body = json!({"error":{"message":msg,"type":"api_error","code":code}});
                            send!(format!("data: {}\n\n", body));
                            send!("data: [DONE]\n\n");
                        }
                    }
                    sent_any = true;
                    failed_inline = true;
                } else {
                    error_info = Some((code, msg));
                }
                break;
            }
            Some(WbEvent::Chunk { delta, finish, usage: u, id }) => {
                if !finish.is_empty() {
                    last_finish = finish.clone();
                }
                // 本帧是否携带 usage（issue #96：纯噪声帧跳过判定依据，
                // 需在 u 合并进函数级 usage 前捕获）
                let frame_has_usage = u.is_some();
                if let Some(x) = u {
                    usage = Some(x);
                }
                // 真实内容标记（issue #57 空完成检测）：空 delta chunk 不计入
                let frame_has_payload = delta.get("content").and_then(|c| c.as_str()).map_or(false, |s| !s.is_empty())
                    || delta
                        .get("reasoning_content")
                        .and_then(|c| c.as_str())
                        .map_or(false, |s| !s.is_empty())
                    || delta
                        .get("tool_calls")
                        .and_then(|t| t.as_array())
                        .map_or(false, |a| !a.is_empty());
                if frame_has_payload {
                    has_content = true;
                }
                if proto == crate::api_server::routes::Protocol::Anthropic {
                    // 审查修复（第五轮）：message_start 门控到本帧确有载荷——噪声帧/
                    // 空 delta 不再提前发 message_start，防「空完成换号重试」（sent_any
                    // 未置位）时客户端已收到 message_start 又被拼接第二份完整响应
                    // （与 Responses 侧 created 仅载荷帧下发的门控同口径）
                    if frame_has_payload {
                        anthropic_start(tx, &mut message_started, chat_id, model);
                    }
                    // T5.3/F-62：思考链增量 → thinking block（先于文本块）
                    if let Some(t) = delta.get("reasoning_content").and_then(|c| c.as_str()).filter(|s| !s.is_empty()) {
                        if !thinking_block_open {
                            // 文本块已开则先关闭（上游先文本后思考的异常次序兜底）
                            if text_block_open {
                                text_block_open = false;
                                let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                                    "event: content_block_stop\ndata: {}\n\n",
                                    json!({"type":"content_block_stop","index":block_index})
                                ))));
                            }
                            block_index += 1;
                            thinking_block_open = true;
                            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                                "event: content_block_start\ndata: {}\n\n",
                                json!({"type":"content_block_start","index":block_index,
                                       "content_block":{"type":"thinking","thinking":""}})
                            ))));
                        }
                        let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                            "event: content_block_delta\ndata: {}\n\n",
                            json!({"type":"content_block_delta","index":block_index,
                                   "delta":{"type":"thinking_delta","thinking":t}})
                        ))));
                        sent_any = true;
                    }
                    // 文本增量
                    if let Some(t) = delta.get("content").and_then(|c| c.as_str()).filter(|s| !s.is_empty()) {
                        // thinking 块先收口，再开文本块
                        if thinking_block_open {
                            thinking_block_open = false;
                            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                                "event: content_block_stop\ndata: {}\n\n",
                                json!({"type":"content_block_stop","index":block_index})
                            ))));
                        }
                        if !text_block_open {
                            block_index += 1;
                            text_block_open = true;
                            let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                                "event: content_block_start\ndata: {}\n\n",
                                json!({"type":"content_block_start","index":block_index,
                                       "content_block":{"type":"text","text":""}})
                            ))));
                        }
                        let _ = tx.blocking_send(Ok(bytes::Bytes::from(format!(
                            "event: content_block_delta\ndata: {}\n\n",
                            json!({"type":"content_block_delta","index":block_index,
                                   "delta":{"type":"text_delta","text":t}})
                        ))));
                        sent_any = true;
                    }
                    // 工具调用增量：按 index 缓冲，finish 时统一输出
                    if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(|i| i.as_i64()).unwrap_or(tool_buf.len() as i64);
                            let e = tool_buf.entry(idx).or_default();
                            if let Some(i) = tc.get("id").and_then(|i| i.as_str()) {
                                if !i.is_empty() {
                                    e.0 = i.to_string();
                                }
                            }
                            if let Some(n) = tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) {
                                if !n.is_empty() {
                                    // issue #158 P1-2：别名回改（缓冲即改，finish 发射自带原名）
                                    let mut n = n.to_string();
                                    rename_tool_back(tool_alias, &mut n);
                                    e.1 = n;
                                }
                            }
                            if let Some(a) = tc.get("function").and_then(|f| f.get("arguments")) {
                                match a {
                                    Value::String(s) => e.2.push_str(s),
                                    v if !v.is_null() => {
                                        if let Ok(s) = serde_json::to_string(v) {
                                            e.2.push_str(&s);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // 空数组不算真实流出（与 frame_has_payload 口径一致，
                        // 防 noise-only 流被误判已发内容而错过空完成换号）
                        if !tcs.is_empty() {
                            sent_any = true;
                        }
                    }
                } else {
                    match proto {
                        crate::api_server::routes::Protocol::OpenAi => {
                            // OpenAI chunk 归一化透传（rewrite id/model）。
                            // issue #96：Buddy 上游每个 delta 携带与内容无关的噪声
                            // 字段——空 tool_calls 数组、逐帧重复 role、空串
                            // content/reasoning_content/refusal、恒 null 的
                            // extra_fields/function_call。AI SDK v5 系客户端把
                            // "delta 存在 tool_calls 字段（哪怕空数组）"当作本轮
                            // reasoning 结束信号，空数组被放大为"每个思考碎片单独
                            // 成段"（深度思考模型一次响应被撕成上百张思考卡）。
                            // 透传前按 OpenAI 流式惯例做 delta 归一化。
                            let mut delta = delta;
                            if let Some(obj) = delta.as_object_mut() {
                                // 关键修复：空 tool_calls 数组整体移除
                                if obj
                                    .get("tool_calls")
                                    .and_then(|v| v.as_array())
                                    .map_or(false, |a| a.is_empty())
                                {
                                    obj.remove("tool_calls");
                                }
                                // role 只保留在首个下发帧，其余帧移除
                                if openai_role_sent {
                                    obj.remove("role");
                                } else if obj.contains_key("role") {
                                    openai_role_sent = true;
                                }
                                // 空字符串字段剥离
                                for key in ["content", "reasoning_content", "refusal"] {
                                    if obj.get(key).and_then(|v| v.as_str()) == Some("") {
                                        obj.remove(key);
                                    }
                                }
                                // 恒空噪声字段剥离
                                for key in ["extra_fields", "function_call"] {
                                    if obj.get(key).map_or(false, |v| v.is_null()) {
                                        obj.remove(key);
                                    }
                                }
                                // issue #158 P1-2：工具别名逆映射回改——归一化透传前把
                                // 上游所见别名换回客户端原名（客户端按名匹配 tool_calls，
                                // 单向改名即废；仅 tool_calls[].function.name，正文不动）
                                if let Some(tcs) = obj
                                    .get_mut("tool_calls")
                                    .and_then(|t| t.as_array_mut())
                                {
                                    for tc in tcs {
                                        if let Some(mut n) = tc
                                            .pointer("/function/name")
                                            .and_then(|v| v.as_str().map(str::to_string))
                                        {
                                            rename_tool_back(tool_alias, &mut n);
                                            if let Some(slot) = tc.pointer_mut("/function/name") {
                                                *slot = Value::String(n);
                                            }
                                        }
                                    }
                                }
                            }
                            // 剥离后为空、且本帧无 finish_reason 与 usage 的纯噪声
                            // 帧整帧跳过：has_content 基于非空语义判定，不受影响，
                            // 空完成哨兵检测（issue #57）语义不变
                            let frame_empty =
                                delta.as_object().map_or(true, |o| o.is_empty());
                            if !(frame_empty && finish.is_empty() && !frame_has_usage) {
                                let mut choice = json!({"index":0,"delta":delta});
                                if !finish.is_empty() {
                                    choice["finish_reason"] = json!(finish);
                                }
                                let mut chunk = json!({
                                    "id": if id.is_empty() { chat_id.to_string() } else { id },
                                    "object": "chat.completion.chunk",
                                    "created": now_ts(),
                                    "model": model,
                                    "choices": [choice],
                                });
                                if let Some(x) = &usage {
                                    // usage 归一化投影（同 solo 管线 sse.rs 口径）：
                                    // WB 原始字段 → OpenAI 标准
                                    // prompt_tokens_details.cached_tokens，下游只认标准字段
                                    chunk["usage"] = normalize_openai_usage(x);
                                }
                                send!(format!("data: {}\n\n", chunk));
                                sent_any = true;
                            }
                        }
                        crate::api_server::routes::Protocol::OpenAiText => {
                            // delta.content → text 块；tool_calls 无对应字段跳过
                            if let Some(t) = delta.get("content").and_then(|c| c.as_str()).filter(|s| !s.is_empty()) {
                                let mut choice = json!({"text":t,"index":0});
                                if !finish.is_empty() {
                                    choice["finish_reason"] = json!(finish);
                                }
                                let mut chunk = json!({
                                    "id": chat_id,
                                    "object": "text_completion",
                                    "created": now_ts(),
                                    "model": model,
                                    "choices": [choice],
                                });
                                if let Some(x) = &usage {
                                    // usage 归一化投影（同 OpenAi 分支口径）
                                    chunk["usage"] = normalize_openai_usage(x);
                                }
                                send!(format!("data: {}\n\n", chunk));
                                sent_any = true;
                            }
                        }
                        crate::api_server::routes::Protocol::Anthropic => unreachable!(),
                        crate::api_server::routes::Protocol::Responses => {
                            // 审查修复（macOS #1）：噪声帧门控——纯噪声帧（空 delta、
                            // 无 finish、无 usage）不再提前下发 created / 置 sent_any。
                            // 原实现空 delta chunk 也触发 created：空完成换号重试失效
                            // （调用方据 sent_any 误判「已发送数据」不再重试），且真
                            // 换号会向已含 created 的流拼接第二份响应（与下方 P2-9
                            // 注释矛盾）。审查修复（批次 2）：门控收窄到真实载荷帧
                            // （正文/思考/工具调用任一非空，与 has_content 判据一致）
                            // ——finish/usage-only 帧不再触发 created，否则「有 usage
                            // 无内容」流会先发 created 再按空完成换号，客户端收到
                            // 重复 created；收窄后不变式成立：created 已发 ⟺ 有内容
                            // ⟺ 不会走空完成换号
                            let frame_has_payload =
                                delta.get("content").and_then(|c| c.as_str()).map_or(false, |s| !s.is_empty())
                                || delta.get("reasoning_content").and_then(|c| c.as_str()).map_or(false, |s| !s.is_empty())
                                || delta.get("tool_calls").and_then(|t| t.as_array()).map_or(false, |a| !a.is_empty());
                            if frame_has_payload {
                                resp_ensure_created!();
                                // created 帧已下发：后续流内错误必须就地 response.failed，
                                // 不得再走「未发送数据」换号重试路径（否则客户端收到重复流）
                                sent_any = true;
                            }
                            // 思考增量 → reasoning 输出项 + reasoning_text.delta
                            //（T5.3/F-62 补漏，issue #285：置于 message 之前，与
                            // Anthropic 侧 thinking 块及伪流式 synth 口径一致）
                            if let Some(t) = delta.get("reasoning_content").and_then(|c| c.as_str()).filter(|s| !s.is_empty()) {
                                if !resp_reasoning_open {
                                    resp_reasoning_open = true;
                                    resp_output_index += 1;
                                    resp_reasoning_index = resp_output_index;
                                    resp_send(tx, "response.output_item.added", json!({
                                        "type": "response.output_item.added",
                                        "output_index": resp_reasoning_index,
                                        "item": {
                                            "id": format!("{}_rs_0", chat_id),
                                            "type": "reasoning",
                                            "status": "in_progress",
                                            "summary": [],
                                            "content": [],
                                        },
                                    }));
                                }
                                resp_reasoning_text.push_str(t);
                                resp_send(tx, "response.reasoning_text.delta", json!({
                                    "type": "response.reasoning_text.delta",
                                    "item_id": format!("{}_rs_0", chat_id),
                                    "output_index": resp_reasoning_index,
                                    "content_index": 0,
                                    "delta": t,
                                }));
                            }
                            // 文本增量 → message 输出项 + output_text.delta
                            if let Some(t) = delta.get("content").and_then(|c| c.as_str()).filter(|s| !s.is_empty()) {
                                if !resp_msg_open {
                                    resp_msg_open = true;
                                    resp_output_index += 1;
                                    resp_msg_index = resp_output_index;
                                    resp_send(tx, "response.output_item.added", json!({
                                        "type": "response.output_item.added",
                                        "output_index": resp_msg_index,
                                        "item": {
                                            "id": format!("{}_msg_0", chat_id),
                                            "type": "message",
                                            "status": "in_progress",
                                            "role": "assistant",
                                            "content": [],
                                        },
                                    }));
                                }
                                resp_text.push_str(t);
                                resp_send(tx, "response.output_text.delta", json!({
                                    "type": "response.output_text.delta",
                                    "item_id": format!("{}_msg_0", chat_id),
                                    "output_index": resp_msg_index,
                                    "content_index": 0,
                                    "delta": t,
                                }));
                            }
                            // 工具调用增量：按 index 缓冲，completed 时统一输出完整项
                            if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                                for tc in tcs {
                                    let idx = tc.get("index").and_then(|i| i.as_i64()).unwrap_or(tool_buf.len() as i64);
                                    let e = tool_buf.entry(idx).or_default();
                                    if let Some(i) = tc.get("id").and_then(|i| i.as_str()) {
                                        if !i.is_empty() {
                                            e.0 = i.to_string();
                                        }
                                    }
                                    if let Some(n) = tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) {
                                        if !n.is_empty() {
                                            // issue #158 P1-2：别名回改（缓冲即改，completed 发射自带原名）
                                            let mut n = n.to_string();
                                            rename_tool_back(tool_alias, &mut n);
                                            e.1 = n;
                                        }
                                    }
                                    if let Some(a) = tc.get("function").and_then(|f| f.get("arguments")) {
                                        match a {
                                            Value::String(s) => e.2.push_str(s),
                                            v if !v.is_null() => {
                                                if let Ok(s) = serde_json::to_string(v) {
                                                    e.2.push_str(&s);
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 上游断流（EOF 未收到 Done/Error 事件）优雅收尾（审查 P1-5，对齐
    // sse.rs SOLO finish_stream 语义）：已有内容 → 按协议补齐终止帧，避免
    // 严格客户端因未闭合的 content_block / message 项挂起；零内容不伪装
    // 成功，走下方空完成哨兵换号重试
    if error_info.is_none() && !finished && !failed_inline && has_content && !tx.is_closed() {
        finish_stream!();
        sent_any = true;
    }

    // 传输层掐断哨兵（issue #158 P2-2）：EOF 伴随底层读错误（h2 RST_STREAM/
    // 连接重置掐断长流）→ 哨兵上抛，对齐 Trae 池 sse.rs 口径。仅对直连
    // InterruptibleLines 的调用方生效（custom 池流式；Qoder/Buddy 竞速桥接
    // 路径的错误在 wb_upstream 共享槽，由路由层取出合并）。守卫与 EOF 断流
    // 兜底同型：正常 Done 收尾（finished）/ 流内失败（failed_inline）不算
    // 掐断；有内容时上方分支已补齐终止帧（客户端看到完整收尾），此处只补
    // 上抛——调用方按失败落账（不绑粘性不记成功）；零内容时覆盖空完成哨兵
    //（调用方换号且不计空完成指纹）
    // issue #213 S1b（轻量处理）：本函数返回值是四元组（调用方多处解构），
    // 断流现场字段 sent_bytes / last_frame_kind（累计 payload 字节数、最后
    // 帧类型 Chunk/Error/Done）暂不追加——改动面过大；归因现场可用信息 =
    // has_content（本函数局部）+ 上抛的底层读错误文本（已含在哨兵 msg 中，
    // 覆盖 cut 关键词库 mod.rs::is_transport_cut_text 全部形态）。后续如需
    // 字节级断点归因，先把返回值升级为结构体再补两字段。
    if error_info.is_none() && !finished && !failed_inline {
        if let Some(e) = parser.take_read_error() {
            // M3 审查收口：按特征分流——掐断特征（RST_STREAM 等）→ -9902
            //（账号无关免冷却）；其余读错误（读超时等）→ -9903（Server 口径，
            // 恢复账号质量熔断，与 Trae 池 sse.rs filter 门控同口径）
            let (code, msg) = super::read_error_sentinel(&e.to_string());
            error_info = Some((code, msg));
        }
    }

    // 空完成兜底（issue #57）：EOF 且零内容零错误 → 哨兵上抛；判定与客户端
    // 在线解耦——断连也上抛，否则调用方误判成功绑粘性（原样收尾会让客户端
    // 收到 "empty provider response"）
    if error_info.is_none() && !has_content && !failed_inline {
        error_info = Some((
            super::EMPTY_COMPLETION_CODE,
            super::EMPTY_COMPLETION_MSG.to_string(),
        ));
    }

    (error_info, sent_any, failed_inline, usage)
}

/// 兼容封装：旧三元组返回（B1 后生产侧已全部迁移 stream_forward_ex，仅测试使用，
/// #[cfg(test)] 门控消 dead_code；新调用方请用 stream_forward_ex）
#[cfg(test)]
pub fn stream_forward(
    lines: InterruptibleLines,
    tx: &Sender,
    proto: crate::api_server::routes::Protocol,
    chat_id: &str,
    model: &str,
    encoded: &HashSet<String>,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    let (error_info, sent_any, _failed_inline, usage) =
        stream_forward_ex(lines, tx, proto, chat_id, model, encoded, tool_alias);
    (error_info, sent_any, usage)
}

/// 非流式聚合：WB SSE → 内部 OpenAI completion（tool_calls 按 index 合并）
/// 返回 (completion|None, error|None)
pub fn aggregate<L: Iterator<Item = String>>(
    lines: L,
    chat_id: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<Value>, Option<(i64, String)>) {
    let mut parser = WbSseParser::new(lines);
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut finish = String::new();
    let mut usage: Option<Value> = None;
    // index → (id, name, args)
    let mut tools: BTreeMap<i64, (String, String, String)> = BTreeMap::new();
    let mut saw_done = false;

    loop {
        match parser.next_event() {
            None => break,
            Some(WbEvent::Done) => {
                saw_done = true;
                break;
            }
            Some(WbEvent::Error { code, msg }) => return (None, Some((code, msg))),
            Some(WbEvent::Chunk { delta, finish: f, usage: u, .. }) => {
                if let Some(x) = u {
                    usage = Some(x);
                }
                if !f.is_empty() {
                    finish = f;
                }
                if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
                    content.push_str(t);
                }
                if let Some(t) = delta.get("reasoning_content").and_then(|c| c.as_str()) {
                    reasoning.push_str(t);
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        let idx = tc
                            .get("index")
                            .and_then(|i| i.as_i64())
                            .unwrap_or(tools.len() as i64);
                        let e = tools.entry(idx).or_default();
                        if let Some(i) = tc.get("id").and_then(|i| i.as_str()) {
                            if !i.is_empty() {
                                e.0 = i.to_string();
                            }
                        }
                        if let Some(n) = tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) {
                            if !n.is_empty() {
                                // issue #158 P1-2：别名回改（收集即改，组装发射自带原名）
                                let mut n = n.to_string();
                                rename_tool_back(tool_alias, &mut n);
                                e.1 = n;
                            }
                        }
                        if let Some(a) = tc.get("function").and_then(|f| f.get("arguments")) {
                            match a {
                                Value::String(s) => e.2.push_str(s),
                                v if !v.is_null() => {
                                    if let Ok(s) = serde_json::to_string(v) {
                                        e.2.push_str(&s);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }

    // issue #280 回提（非流式聚合出口补齐，口径同 Trae 池 sse.rs collect_plain）：
    // 安静 EOF——未收到 [DONE]、也无 finish 信号（finish 缺省空），但已产出有效
    // payload（文本/推理/工具）→ 上游半截截断，finish 标 length 触发客户端续写，
    // 不得以缺省 stop 伪装自然结束。业务 Error 事件已在循环内提前 return，
    // 天然优先于截断判定；读错误由行源折叠为 EOF 后才到达本函数（take_read_error
    // 哨兵在流式出口/路由层接线），此处不可见。零内容安静 EOF 维持 stop，空响应
    // 口径由调用方空完成判定兜底。finish 赋值必须在下方 resp json! 构造之前，
    // 否则成 dead_code
    if !saw_done
        && finish.is_empty()
        && (!content.is_empty() || !reasoning.is_empty() || !tools.is_empty())
    {
        finish = "length".to_string();
    }

    let mut message = json!({"role": "assistant", "content": content});
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tools.is_empty() {
        let calls: Vec<Value> = tools
            .values()
            .enumerate()
            .map(|(i, (id, name, args))| {
                json!({
                    "id": if id.is_empty() { format!("call_{}_{}", chat_id, i) } else { id.clone() },
                    "type": "function",
                    "function": { "name": name, "arguments": args },
                })
            })
            .collect();
        message["tool_calls"] = json!(calls);
    }
    let mut resp = json!({
        "id": chat_id,
        "object": "chat.completion",
        "created": now_ts(),
        "model": "",
        "choices": [{ "index": 0, "message": message, "finish_reason": if finish.is_empty() { "stop" } else { &finish } }],
    });
    if let Some(u) = usage {
        resp["usage"] = u;
    }
    (Some(resp), None)
}

/// OpenAI finish_reason → Anthropic stop_reason 映射（P1 修复）
fn finish_to_stop(finish: &str) -> &'static str {
    match finish {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

/// 内部 OpenAI completion → Anthropic Messages 响应（非流式 /v1/messages）
pub fn completion_to_anthropic(
    v: &Value,
    msg_id: &str,
    model: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> Value {
    let choice = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(json!({}));
    let message = choice.get("message").cloned().unwrap_or(json!({}));
    let mut content: Vec<Value> = Vec::new();
    // T5.3/F-62：reasoning_content → thinking block（置于 text 之前）
    if let Some(t) = message
        .get("reasoning_content")
        .and_then(|c| c.as_str())
        .filter(|s| !s.is_empty())
    {
        content.push(json!({"type":"thinking","thinking":t}));
    }
    if let Some(t) = message.get("content").and_then(|c| c.as_str()) {
        if !t.is_empty() {
            content.push(json!({"type":"text","text":t}));
        }
    }
    if let Some(tcs) = message.get("tool_calls").and_then(|t| t.as_array()) {
        for tc in tcs {
            let args: Value = tc
                .pointer("/function/arguments")
                .and_then(|a| a.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(json!({}));
            // issue #158 P1-2：别名回改（发射前把上游所见别名换回客户端原名）
            let mut name = tc
                .pointer("/function/name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            rename_tool_back(tool_alias, &mut name);
            content.push(json!({
                "type": "tool_use",
                "id": tc.get("id").cloned().unwrap_or(json!("toolu_0")),
                "name": name,
                "input": args,
            }));
        }
    }
    if content.is_empty() {
        content.push(json!({"type":"text","text":""}));
    }
    let (it, ot) = v.get("usage").map(u64_pair).unwrap_or((0, 0));
    let cached = v.get("usage").map(cached_tokens_of).unwrap_or(0);
    let cache_write = v.get("usage").map(cache_write_tokens_of).unwrap_or(0);
    let mut usage_obj = json!({"input_tokens": it, "output_tokens": ot});
    if cached > 0 {
        usage_obj["cache_read_input_tokens"] = json!(cached);
    }
    if cache_write > 0 {
        usage_obj["cache_creation_input_tokens"] = json!(cache_write);
    }
    // P1 修复：stop_reason 读上游 finish_reason 映射（原硬编码 end_turn 丢失
    // tool_use/max_tokens 语义）；有 tool_calls 时强制 tool_use 兜底
    let has_tool_calls = message
        .get("tool_calls")
        .and_then(|t| t.as_array())
        .is_some_and(|a| !a.is_empty());
    let stop_reason = if has_tool_calls {
        "tool_use"
    } else {
        finish_to_stop(choice.get("finish_reason").and_then(|f| f.as_str()).unwrap_or(""))
    };
    json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage_obj,
    })
}

/// 内部 OpenAI completion → OpenAI legacy text_completion（非流式 /v1/completions）
pub fn completion_to_text(v: &Value, model: &str) -> Value {
    let text = v
        .pointer("/choices/0/message/content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let finish = v
        .pointer("/choices/0/finish_reason")
        .and_then(|f| f.as_str())
        .unwrap_or("stop")
        .to_string();
    let mut resp = json!({
        "id": v.get("id").cloned().unwrap_or(json!("cmpl-0")),
        "object": "text_completion",
        "created": now_ts(),
        "model": model,
        "choices": [{ "text": text, "index": 0, "logprobs": null, "finish_reason": finish }],
    });
    if let Some(u) = v.get("usage") {
        resp["usage"] = u.clone();
    }
    resp
}

/// usage tokens 宽口径提取（记账统一口径，审查 P2）：别名（input/output_tokens）
/// 与字符串数字形态不再静默得 0。供流式/非流式/toolexec/custom_route 各记账点共用
pub(crate) fn u64_pair(u: &Value) -> (u64, u64) {
    let get = |keys: &[&str]| -> u64 {
        keys.iter()
            .find_map(|k| u.get(*k).and_then(token_number))
            .unwrap_or(0)
    };
    (
        get(&["prompt_tokens", "input_tokens"]),
        get(&["completion_tokens", "output_tokens"]),
    )
}

/// 宽口径数值解析：对齐 workbuddy_stats::number()——u64 → i64 → f64（非负有限
/// 截断）→ 字符串 parse；浮点/字符串形态的 token 数不再静默得 0
pub(crate) fn token_number(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64))
        .or_else(|| v.as_str()?.trim().parse::<u64>().ok())
}

/// 正值提取：首个 > 0 的键生效（0 值别名不遮蔽后续别名，对齐
/// workbuddy_stats::positive_field——陈旧 0 值别名掩盖有效别名的场景已实证）
fn positive_of(u: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| u.get(*k).and_then(token_number).filter(|v| *v > 0))
}

/// 上游缓存读 tokens：宽口径提取（对齐 workbuddy_stats::cached_input_field），
/// 仅认正值。键集覆盖：
/// - cache_read_input_tokens：WB token_usage 主形态（glm 抓包实证）
/// - cache_read_token：用量历史 extra_info 同源口径
/// - cacheReadInputTokens / prompt_cache_hit_tokens：camelCase / 命中别名（用量统计同款）
/// - cached_tokens / cache_read_tokens：OpenAI 风格
/// 兜底嵌套：prompt_tokens_details.cached_tokens、inputTokensDetails[].cached_tokens
pub(crate) fn cached_tokens_of(u: &Value) -> u64 {
    positive_of(
        u,
        &[
            "cache_read_input_tokens",
            "cache_read_token",
            "cacheReadInputTokens",
            "prompt_cache_hit_tokens",
            "cached_tokens",
            "cache_read_tokens",
        ],
    )
    .or_else(|| {
        u.get("prompt_tokens_details")
            .and_then(|d| positive_of(d, &["cached_tokens"]))
    })
    .or_else(|| {
        u.get("inputTokensDetails")
            .and_then(|d| d.as_array())
            .and_then(|ds| ds.iter().find_map(|d| positive_of(d, &["cached_tokens"])))
    })
    .unwrap_or(0)
}

/// 上游缓存写 tokens（cache_creation 口径）：宽口径提取，仅认正值。键集覆盖：
/// - cache_creation_input_tokens：WB token_usage 主形态
/// - cache_write_input_tokens / cacheWriteInputTokens：camelCase / 备选别名
/// - prompt_cache_write_tokens：用量统计 CACHE_WRITE_KEYS 同款
/// - cache_write_token：用量历史 extra_info 同源单数口径（读侧 cache_read_token
///   的对称收录；usage_history 按此键落账）
pub(crate) fn cache_write_tokens_of(u: &Value) -> u64 {
    positive_of(
        u,
        &[
            "cache_creation_input_tokens",
            "cache_write_input_tokens",
            "cacheWriteInputTokens",
            "prompt_cache_write_tokens",
            "cache_write_token",
        ],
    )
    .unwrap_or(0)
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试行源：包装为可中断行源（stream_forward_ex 现要求 InterruptibleLines；
    /// 其同时实现 Iterator，aggregate 等泛型调用点无需区分）
    fn lines(v: &[&str]) -> InterruptibleLines {
        InterruptibleLines::from_iterator(Box::new(
            v.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter(),
        ))
    }

    /// 停滞 + 断连：上游永不产出、客户端已断连 → next_event_polling 应在一个
    /// 轮询窗口内返回 None（而非死等上游下一行 / 300s 读超时）
    #[test]
    fn next_event_polling_aborts_on_disconnect_during_stall() {
        let (_tx_keep, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        // sender 存活但无数据：桥接线程阻塞在行迭代器上，模拟上游停滞
        let stall = Box::new(rx.into_iter().filter_map(|r| r.ok()));
        let mut parser = WbSseParser::new(InterruptibleLines::from_iterator(stall));
        let client_gone = || true;
        let start = std::time::Instant::now();
        assert!(parser.next_event_polling(LINE_POLL, &client_gone).is_none());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "断连后应在一个轮询窗口内返回，实测 {:?}",
            start.elapsed()
        );
    }

    /// 活跃流 + 断连：上游持续产出且无 [DONE]（不断流），客户端通道已关闭 →
    /// 逐事件快速检测应立即终止（sent_any=false），而非读完整条流才结束
    #[test]
    fn stream_forward_aborts_immediately_when_client_gone() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        drop(rx); // 客户端已断连
        let data: Vec<String> = (0..1000)
            .flat_map(|i| {
                vec![
                    format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"t{}\"}}}}]}}", i),
                    String::new(),
                ]
            })
            .collect();
        let src = InterruptibleLines::from_iterator(Box::new(data.into_iter()));
        let start = std::time::Instant::now();
        let (_err, sent_any, _fi, _u) = stream_forward_ex(
            src, &tx, crate::api_server::routes::Protocol::OpenAi, "c", "m", &HashSet::new(), None,
        );
        assert!(!sent_any, "断连后不得有任何事件下发");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "活跃流断连应立即终止，实测 {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn parser_handles_multi_line_data_and_done() {
        let mut p = WbSseParser::new(lines(&[
            ": keep-alive",
            "data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"content\":\"he\"}}]}",
            "",
            "data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}",
            "",
            "data: [DONE]",
            "",
        ]));
        assert!(matches!(p.next_event(), Some(WbEvent::Chunk { .. })));
        match p.next_event() {
            Some(WbEvent::Chunk { delta, finish, usage, .. }) => {
                assert_eq!(delta["content"], json!("llo"));
                assert_eq!(finish, "stop");
                assert!(usage.is_some());
            }
            _ => panic!("expect chunk"),
        }
        assert!(matches!(p.next_event(), Some(WbEvent::Done)));
        assert!(p.next_event().is_none());
    }

    #[test]
    fn parser_detects_error_frame() {
        let mut p = WbSseParser::new(lines(&[
            "data: {\"error\":{\"message\":\"敏感内容\",\"code\":1001}}",
            "",
        ]));
        match p.next_event() {
            Some(WbEvent::Error { code, msg }) => {
                assert_eq!(code, 1001);
                assert_eq!(msg, "敏感内容");
            }
            _ => panic!("expect error"),
        }
    }

    /// 边缘加固：error 包裹块 null 值不产生伪错误；"choices": null 仍走顶层
    /// 错误判定（Some(Value::Null) 会绕过 is_none 漏检）
    #[test]
    fn parse_data_null_edge_cases() {
        // {"error": null}：非错误帧（部分网关心跳形态），不得产生伪 Error
        let ev = parse_data(r#"{"error":null}"#);
        assert!(!matches!(ev, Some(WbEvent::Error { .. })), "error:null 不得误报错误");
        // {"choices": null, "code": 11128}：顶层错误帧必须被识别
        match parse_data(r#"{"choices":null,"code":11128,"msg":"request illegal"}"#) {
            Some(WbEvent::Error { code, msg }) => {
                assert_eq!(code, 11128);
                assert_eq!(msg, "request illegal");
            }
            other => panic!("choices:null 顶层错误帧应被识别，实际 {:?}", other),
        }
        // {"choices": null} 无 code：不误报错误（落空 Chunk）
        assert!(!matches!(parse_data(r#"{"choices":null}"#), Some(WbEvent::Error { .. })));
    }

    #[test]
    fn aggregate_merges_tool_call_deltas_by_index() {
        let out = aggregate(
            lines(&[
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"get\",\"arguments\":\"{\\\"a\\\"\"}}]}}]}",
                "",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":1}\"}}]}}]}",
                "",
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
                "",
                "data: [DONE]",
                "",
            ]),
            "chat-1",
            None,
        );
        let (resp, err) = out;
        assert!(err.is_none());
        let r = resp.unwrap();
        let msg = &r["choices"][0]["message"];
        assert_eq!(msg["content"], json!("done"));
        assert_eq!(msg["tool_calls"][0]["function"]["arguments"], json!("{\"a\":1}"));
        assert_eq!(msg["tool_calls"][0]["function"]["name"], json!("get"));
        assert_eq!(r["usage"]["prompt_tokens"], json!(10));
        assert_eq!(r["choices"][0]["finish_reason"], json!("tool_calls"));
    }

    #[test]
    fn aggregate_reports_error_before_any_content() {
        let (resp, err) = aggregate(
            lines(&["data: {\"error\":{\"message\":\"boom\",\"code\":9}}", ""]),
            "c",
            None,
        );
        assert!(resp.is_none());
        assert_eq!(err.unwrap(), (9, "boom".to_string()));
    }

    // ==================== issue #280 回提：非流式聚合安静 EOF 截断判定 ====================

    #[test]
    fn aggregate_quiet_eof_partial_content_marks_length() {
        // 安静 EOF（无 [DONE]/无 finish 信号/无业务错误）但已产出有效 payload →
        // 半截截断标 length 触发客户端续写，不得以缺省 stop 伪装自然结束；
        // 文本/推理/工具三种 payload 形态同口径
        let cases: [&[&str]; 3] = [
            &[ "data: {\"choices\":[{\"delta\":{\"content\":\"半截\"}}]}", "" ],
            &[ "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"想一半\"}}]}", "" ],
            &[ "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"get\",\"arguments\":\"{}\"}}]}}]}", "" ],
        ];
        for src in cases {
            let (resp, err) = aggregate(lines(src), "c1", None);
            assert!(err.is_none(), "安静 EOF 无错误不得报错: {err:?}");
            let resp = resp.expect("有 payload 聚合应正常返回");
            assert_eq!(
                resp["choices"][0]["finish_reason"], "length",
                "安静 EOF 有 payload 必须标 length: {resp}"
            );
        }
        // 对照：零内容安静 EOF 维持缺省 stop（空响应口径由调用方空完成判定兜底）
        let (resp, err) = aggregate(lines(&["", ""]), "c1", None);
        assert!(err.is_none());
        let resp = resp.expect("零内容安静 EOF 返回空 completion（现状口径）");
        assert_eq!(resp["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn aggregate_normal_done_keeps_upstream_finish_reason() {
        // 对照组：正常收到 finish 信号 + [DONE] → 上游 finish 透传，不得被
        // 安静 EOF 截断判定改写
        for (upstream, expect) in [("stop", "stop"), ("length", "length")] {
            let finish_frame =
                format!("data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{upstream}\"}}]}}");
            let src = [
                "data: {\"choices\":[{\"delta\":{\"content\":\"完整\"}}]}",
                "",
                finish_frame.as_str(),
                "",
                "data: [DONE]",
                "",
            ];
            let (resp, err) = aggregate(lines(&src), "c1", None);
            assert!(err.is_none());
            let resp = resp.expect("完整流应正常返回");
            assert_eq!(
                resp["choices"][0]["finish_reason"], expect,
                "正常 [DONE] 的上游 finish 必须透传: {resp}"
            );
        }
    }

    #[test]
    fn aggregate_error_overrides_quiet_eof_length() {
        // error 优先于截断判定：已产出内容后流内错误帧提前 return，不得产出
        // length 标记的伪成功响应
        let src = [
            "data: {\"choices\":[{\"delta\":{\"content\":\"部分\"}}]}",
            "",
            "data: {\"error\":{\"message\":\"boom\",\"code\":9}}",
            "",
        ];
        let (resp, err) = aggregate(lines(&src), "c1", None);
        assert!(resp.is_none(), "业务 error 不得伪装 length 成功响应");
        assert_eq!(err.unwrap(), (9, "boom".to_string()));
    }

    #[test]
    fn converters_roundtrip() {
        let (resp, _) = aggregate(lines(&["data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}", "data: [DONE]", ""]), "c1", None);
        let v = resp.unwrap();
        let anth = completion_to_anthropic(&v, "msg_1", "glm-5.3", None);
        assert_eq!(anth["type"], json!("message"));
        assert_eq!(anth["content"][0]["text"], json!("你好"));
        let txt = completion_to_text(&v, "glm-5.3");
        assert_eq!(txt["choices"][0]["text"], json!("你好"));
        assert_eq!(txt["object"], json!("text_completion"));
    }

    /// Responses 流式投影：created → item.added → text.delta → item.done → completed
    #[test]
    fn stream_forward_emits_responses_event_sequence() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"he\"}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, usage) =
            stream_forward(lines, &tx, crate::api_server::routes::Protocol::Responses, "resp_1", "glm-5.3", &HashSet::new(), None);
        assert!(err.is_none());
        assert!(sent_any);
        assert!(usage.is_some());
        drop(tx);

        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(body.contains("event: response.created"));
        assert!(body.contains("event: response.output_item.added"));
        assert!(body.contains("event: response.output_text.delta"));
        assert!(body.contains("\"delta\":\"he\""));
        assert!(body.contains("event: response.output_item.done"));
        let completed = body.split("event: response.completed").nth(1).unwrap_or("");
        assert!(completed.contains("\"status\":\"completed\""));
        assert!(completed.contains("\"input_tokens\":3"));
        assert!(completed.contains("\"output_tokens\":2"));
        assert!(!body.contains("[DONE]"), "Responses 流不应出现 OpenAI [DONE] 帧");
    }

    /// 回归（F-40 审查修复）：文本已流出后遇错误帧 → created 已发即 sent_any=true，
    /// 错误就地 response.failed，不返回 error_info（否则上层换号重试会造成重复流）；
    /// failed_inline=true 供调用方跳过成功收尾（不记成功/不清冷却/不绑粘性）
    #[test]
    fn stream_forward_responses_instream_error_after_content_fails_inplace() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"部分输出\"}}]}",
            "",
            "data: {\"error\":{\"message\":\"中途失败\",\"code\":1001}}",
            "",
        ]);
        let (err, sent_any, failed_inline, _usage) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Responses, "resp_9", "m", &HashSet::new(), None);
        assert!(err.is_none(), "流内错误已就地下发，不得上抛触发换号重试");
        assert!(sent_any);
        assert!(failed_inline, "流内失败必须以 failed_inline 上报调用方");
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(body.contains("event: response.created"));
        assert!(body.contains("event: response.failed"));
        assert!(body.contains("中途失败"));
    }

    /// 审查修复（批次 2）：usage/finish-only 帧不得触发 created——「有 usage 无
    /// 内容」流此前会先发 created（frame_has_payload 含 usage）再按空完成哨兵
    /// 换号，客户端收到重复 created。门控收窄到真实载荷帧（与 has_content 判据
    /// 一致）后不变式成立：created 已发 ⟺ 有内容 ⟺ 不会走空完成换号
    #[test]
    fn stream_forward_responses_usage_only_frame_does_not_emit_created() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1}}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, failed_inline, usage) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Responses, "resp_u", "m", &HashSet::new(), None);
        assert_eq!(
            err,
            Some((
                crate::api_server::EMPTY_COMPLETION_CODE,
                crate::api_server::EMPTY_COMPLETION_MSG.to_string()
            )),
            "零内容流仍按空完成哨兵换号重试"
        );
        assert!(!sent_any, "usage-only 帧不得置 sent_any（否则换号重试失效）");
        assert!(!failed_inline);
        assert!(usage.is_some(), "usage 仍应上抛供记账");
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(
            !body.contains("event: response.created"),
            "usage-only 帧不得提前下发 created：{body}"
        );
    }

    /// 正常完成流：failed_inline 必须为 false（不得误报流内失败）
    #[test]
    fn stream_forward_success_reports_no_inline_failure() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, failed_inline, usage) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Responses, "resp_2", "m", &HashSet::new(), None);
        assert!(err.is_none());
        assert!(sent_any);
        assert!(!failed_inline);
        assert!(usage.is_none(), "上游未下发 usage 时不得伪造");
    }

    /// 回归（T5.3/F-62 补漏，issue #285）：真流式 Responses 出口必须把
    /// reasoning_content 投影为 reasoning item 且先于 message——流中
    /// output_item.added/reasoning_text.delta 事件序与收尾 completed 的 output
    /// 数组序均按 output_index 对齐（0=reasoning，1=message）
    #[test]
    fn stream_forward_responses_projects_reasoning_before_message() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先想\"}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{\"content\":\"答案\"}}]}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, failed_inline, _usage) = stream_forward_ex(
            lines, &tx, crate::api_server::routes::Protocol::Responses, "resp_10", "m", &HashSet::new(), None,
        );
        assert!(err.is_none());
        assert!(sent_any);
        assert!(!failed_inline);
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        // 流中：reasoning item 先打开，增量与收尾事件就位
        let rs_added = body.find("\"type\":\"reasoning\"").expect("必须有 reasoning item");
        let msg_added = body.find("\"type\":\"message\"").expect("必须有 message item");
        assert!(rs_added < msg_added, "reasoning item 必须先于 message 打开: {body}");
        assert!(body.contains("event: response.reasoning_text.delta"));
        assert!(body.contains("\"delta\":\"先想\""));
        assert!(body.contains("event: response.reasoning_text.done"));
        // 收尾：completed 的 output 数组序与 output_index 一致
        let completed = body.rsplit_once("event: response.completed").expect("必须有 completed").1;
        let out = completed.split("\"output\":").nth(1).expect("completed 必须带 output");
        let rs_in_out = out.find("\"type\":\"reasoning\"").unwrap();
        let msg_in_out = out.find("\"type\":\"message\"").unwrap();
        assert!(rs_in_out < msg_in_out, "completed 数组 reasoning 必须先于 message");
        // 收尾 done 事件帧：reasoning 占 index 0，message 占 index 1
        let dones: Vec<usize> = body
            .match_indices("event: response.output_item.done")
            .map(|(p, _)| p)
            .collect();
        assert_eq!(dones.len(), 2, "收尾应发 reasoning 与 message 两个 done 事件");
        let first_done = &body[dones[0]..];
        let second_done = &body[dones[1]..];
        assert!(
            first_done.contains("\"type\":\"reasoning\"") && first_done.contains("\"output_index\":0"),
            "reasoning done 事件 index 必须为 0: {first_done}"
        );
        assert!(
            second_done.contains("\"type\":\"message\"") && second_done.contains("\"output_index\":1"),
            "message done 事件 index 必须为 1: {second_done}"
        );
    }

    /// 流内失败标记对 Anthropic 协议同样生效（event: error 就地下发）
    #[test]
    fn stream_forward_anthropic_instream_error_marks_failed_inline() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"部分\"}}]}",
            "",
            "data: {\"error\":{\"message\":\"中途失败\",\"code\":7}}",
            "",
        ]);
        let (err, _sent_any, failed_inline, _usage) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Anthropic, "msg_3", "m", &HashSet::new(), None);
        assert!(err.is_none());
        assert!(failed_inline);
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(body.contains("event: error"));
    }

    /// 流开始前遇错误：错误上抛（error_info）、无 failed_inline（调用方换号重试）
    #[test]
    fn stream_forward_error_before_stream_uplifts() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&["data: {\"error\":{\"message\":\"boom\",\"code\":9}}", ""]);
        let (err, sent_any, failed_inline, _usage) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::OpenAi, "c", "m", &HashSet::new(), None);
        assert_eq!(err.unwrap(), (9, "boom".to_string()));
        assert!(!sent_any);
        assert!(!failed_inline);
    }

    /// Anthropic message_delta 的 usage 附带 input_tokens（上游已知时）
    #[test]
    fn anthropic_message_delta_includes_input_tokens_when_known() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, failed_inline, _u) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Anthropic, "msg_4", "m", &HashSet::new(), None);
        assert!(err.is_none() && sent_any && !failed_inline);
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        let md = body.split("event: message_delta").nth(1).unwrap_or("");
        assert!(md.contains("\"input_tokens\":7"), "message_delta 需携带 input_tokens: {md}");
        assert!(md.contains("\"output_tokens\":3"));
    }

    /// 上游未下发 usage 时 message_delta 的 input_tokens 保持 0
    #[test]
    fn anthropic_message_delta_input_tokens_zero_when_unknown() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}",
            "",
            "data: [DONE]",
            "",
        ]);
        let _ = stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Anthropic, "msg_5", "m", &HashSet::new(), None);
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        let md = body.split("event: message_delta").nth(1).unwrap_or("");
        assert!(md.contains("\"input_tokens\":0"));
    }

    /// Anthropic message_delta 透出缓存读 tokens（PR #97 审查补齐：WB 流式
    /// /v1/messages 出口此前恒缺缓存读）
    #[test]
    fn anthropic_message_delta_includes_cache_read_tokens() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":2}}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, _sent_any, _fi, _u) =
            stream_forward_ex(lines, &tx, crate::api_server::routes::Protocol::Anthropic, "msg_c", "m", &HashSet::new(), None);
        assert!(err.is_none());
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        let md = body.split("event: message_delta").nth(1).unwrap_or("");
        assert!(md.contains("\"cache_read_input_tokens\":5"), "message_delta 需携带缓存读: {md}");
        assert!(md.contains("\"cache_creation_input_tokens\":2"), "message_delta 需携带缓存写: {md}");
    }

    /// completion_to_anthropic 透出缓存读，多键并存时取最高优先级
    /// （多键并存 = 多轮累计遮蔽场景的回归防护）
    #[test]
    fn completion_to_anthropic_cache_read_priority() {
        let v = json!({
            "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "cache_read_input_tokens": 80,
                "cache_read_token": 7,
            },
        });
        let anth = completion_to_anthropic(&v, "msg_p", "m", None);
        assert_eq!(anth["usage"]["input_tokens"], json!(100));
        assert_eq!(anth["usage"]["output_tokens"], json!(20));
        assert_eq!(
            anth["usage"]["cache_read_input_tokens"], json!(80),
            "多键并存时必须取最高优先级键"
        );
    }

    /// completion_to_anthropic：上游无缓存字段时不伪造（usage 保持两键）
    #[test]
    fn completion_to_anthropic_no_cache_fields_when_absent() {
        let v = json!({
            "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2},
        });
        let anth = completion_to_anthropic(&v, "msg_n", "m", None);
        assert!(anth["usage"].get("cache_read_input_tokens").is_none());
        assert!(anth["usage"].get("cache_creation_input_tokens").is_none());
    }

    /// issue #96：Buddy 上游每个 delta 携带噪声字段（空 tool_calls 数组、逐帧
    /// role、空串 content/reasoning_content/refusal、null extra_fields/
    /// function_call）。AI SDK v5 系客户端把"delta 存在 tool_calls 字段（哪怕
    /// 空数组）"当作思考 part 封口信号，导致思考被撕成上百个碎片。归一化后：
    /// 空 tool_calls 剥离、role 仅首帧保留、空串/null 字段剥离、纯噪声帧整帧跳过。
    #[test]
    fn stream_forward_openai_strips_per_frame_noise_fields() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        // issue 原始抓包样例帧：verbose 噪声字段逐帧携带
        let verbose = |reasoning: &str, content: &str| {
            format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\",\"extra_fields\":null,\"function_call\":null,\"reasoning_content\":\"{}\",\"refusal\":\"\",\"role\":\"assistant\",\"tool_calls\":[]}}}}]}}",
                content, reasoning
            )
        };
        let mut data: Vec<String> = Vec::new();
        for (r, c) in [("The", ""), ("", ""), ("继续", ""), ("", "正文")] {
            data.push(verbose(r, c));
            data.push(String::new());
        }
        data.push(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}"
                .to_string(),
        );
        data.push(String::new());
        data.push("data: [DONE]".to_string());
        data.push(String::new());
        let src = InterruptibleLines::from_iterator(Box::new(data.into_iter()));
        let (err, sent_any, _fi, usage) = stream_forward_ex(
            src, &tx, crate::api_server::routes::Protocol::OpenAi, "chat_96", "step-5-preview", &HashSet::new(), None,
        );
        assert!(err.is_none());
        assert!(sent_any);
        assert!(usage.is_some());
        drop(tx);

        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        // 关键修复：空 tool_calls 数组必须整体剥离
        assert!(!body.contains("\"tool_calls\":[]"), "空 tool_calls 数组必须剥离");
        // role 只保留在首个下发帧
        assert_eq!(body.matches("\"role\"").count(), 1, "role 只应出现在首个下发帧");
        // 空串与恒 null 噪声字段剥离
        assert!(!body.contains("\"refusal\":\"\""), "空串 refusal 必须剥离");
        assert!(!body.contains("extra_fields"), "null extra_fields 必须剥离");
        assert!(!body.contains("\"function_call\""), "null function_call 必须剥离");
        // 思考与正文内容完整保留
        assert!(
            body.contains("The") && body.contains("继续") && body.contains("正文"),
            "思考与正文内容必须完整保留"
        );
        // finish 与 usage 照常下发，[DONE] 正常收尾
        assert!(body.contains("\"finish_reason\":\"stop\""), "finish 帧必须下发");
        assert!(body.contains("\"prompt_tokens\":3"), "usage 必须透传");
        assert!(body.ends_with("data: [DONE]\n\n"), "流必须以 [DONE] 收尾");
        // 纯噪声帧整帧跳过：4 个有效帧（首思考/续思考/正文/finish）+ [DONE]
        assert_eq!(body.matches("data: ").count(), 5, "纯噪声帧应整帧跳过");
    }

    /// 缓存读 tokens 宽口径提取：主形态、别名、嵌套兜底、正值过滤
    #[test]
    fn cached_tokens_of_wide_caliber() {
        // 主形态：WB token_usage（glm 抓包实证）
        assert_eq!(cached_tokens_of(&json!({"cache_read_input_tokens": 7})), 7);
        // 别名：用量历史 extra_info 同源口径
        assert_eq!(cached_tokens_of(&json!({"cache_read_token": 8})), 8);
        // camelCase / 命中别名（对齐用量统计口径）
        assert_eq!(cached_tokens_of(&json!({"cacheReadInputTokens": 3})), 3);
        assert_eq!(cached_tokens_of(&json!({"prompt_cache_hit_tokens": 12})), 12);
        // 0 值别名不遮蔽后续别名（对齐 positive_field 语义）
        assert_eq!(
            cached_tokens_of(&json!({"cache_read_input_tokens": 0, "prompt_cache_hit_tokens": 12})),
            12
        );
        // 嵌套兜底：OpenAI prompt_tokens_details
        assert_eq!(
            cached_tokens_of(&json!({"prompt_tokens_details": {"cached_tokens": 9}})),
            9
        );
        // 嵌套兜底：inputTokensDetails 数组
        assert_eq!(
            cached_tokens_of(&json!({"inputTokensDetails": [{"cached_tokens": 4}]})),
            4
        );
        // 全 0 与缺省均返回 0
        assert_eq!(cached_tokens_of(&json!({"cache_read_input_tokens": 0})), 0);
        assert_eq!(cached_tokens_of(&json!({})), 0);
    }

    // ==================== 传输层掐断哨兵（issue #158 P2-2）====================

    /// 产出一段 SSE 行后抛读错误的 reader（模拟 h2 RST_STREAM 掐断长流）
    struct CutAfterFirstRead {
        n: u8,
    }
    impl std::io::Read for CutAfterFirstRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.n == 0 {
                self.n = 1;
                // 字节串不可含非 ASCII，正文用 ASCII 占位
                let d = b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
                buf[..d.len()].copy_from_slice(d);
                Ok(d.len())
            } else {
                Err(std::io::Error::other("h2 RST_STREAM pushed"))
            }
        }
    }

    /// 直连 InterruptibleLines（custom 池流式形态）：内容帧已下发后流被掐断 →
    /// 哨兵上抛（-9902）+ 终止帧已按协议补发（客户端看到完整收尾）
    #[test]
    fn transport_cut_mid_stream_raises_sentinel_and_finishes() {
        let ilines = InterruptibleLines::from_reader(CutAfterFirstRead { n: 0 })
            .expect("首字窗口内应有产出");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (err, sent_any, failed_inline, _u) = stream_forward_ex(
            ilines, &tx, crate::api_server::routes::Protocol::OpenAi, "chat-1", "M",
            &HashSet::new(), None,
        );
        assert!(sent_any, "内容帧已流出发出");
        assert!(!failed_inline);
        let (code, msg) = err.expect("传输层掐断必须上抛哨兵");
        assert_eq!(code, super::super::TRANSPORT_CUT_CODE, "哨兵码 -9902");
        assert!(msg.starts_with("transport cut:"), "实际: {msg}");
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(body.contains("partial"), "掐断前内容已下发");
        assert!(
            body.contains("data: [DONE]"),
            "EOF-with-content 分支应补齐终止帧，实际: {body}"
        );
    }

    /// 正常 [DONE] 收尾不得被误判为掐断（finished 守卫）
    #[test]
    fn clean_done_stream_not_marked_as_cut() {
        let ilines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (tx, _rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (err, sent_any, failed_inline, _u) = stream_forward_ex(
            ilines, &tx, crate::api_server::routes::Protocol::OpenAi, "chat-2", "M",
            &HashSet::new(), None,
        );
        assert!(err.is_none() && sent_any && !failed_inline);
    }

    /// 缓存写 tokens 宽口径提取：别名覆盖与正值过滤
    #[test]
    fn cache_write_tokens_of_wide_caliber() {
        assert_eq!(cache_write_tokens_of(&json!({"cache_creation_input_tokens": 5})), 5);
        assert_eq!(cache_write_tokens_of(&json!({"cache_write_input_tokens": 6})), 6);
        assert_eq!(cache_write_tokens_of(&json!({"cacheWriteInputTokens": 7})), 7);
        assert_eq!(cache_write_tokens_of(&json!({"prompt_cache_write_tokens": 2})), 2);
        // 单数 cache_write_token：用量历史 extra_info 同源口径（读侧 cache_read_token 的对称收录）
        assert_eq!(cache_write_tokens_of(&json!({"cache_write_token": 8})), 8);
        // 0 值别名不遮蔽后续别名（含单数键）
        assert_eq!(
            cache_write_tokens_of(&json!({
                "cache_creation_input_tokens": 0,
                "prompt_cache_write_tokens": 3
            })),
            3
        );
        assert_eq!(
            cache_write_tokens_of(&json!({"cache_creation_input_tokens": 0, "cache_write_token": 3})),
            3
        );
        assert_eq!(cache_write_tokens_of(&json!({})), 0);
    }

    /// 宽口径数值解析对齐 workbuddy_stats::number()：f64 / 字符串形态不再静默得 0
    #[test]
    fn token_number_parses_f64_and_string() {
        // f64 截断（读侧与写侧键）
        assert_eq!(cached_tokens_of(&json!({"cached_tokens": 12.0})), 12);
        assert_eq!(cache_write_tokens_of(&json!({"cache_write_token": 7.0})), 7);
        // 字符串数字
        assert_eq!(cache_write_tokens_of(&json!({"cache_write_token": "7"})), 7);
        assert_eq!(cached_tokens_of(&json!({"cache_read_input_tokens": "34"})), 34);
        // u64_pair 同口径：prompt/completion 支持浮点与字符串
        assert_eq!(
            u64_pair(&json!({"prompt_tokens": 10.0, "completion_tokens": "3"})),
            (10, 3)
        );
        // 负值 / 非法字符串按缺省 0 处理
        assert_eq!(cached_tokens_of(&json!({"cached_tokens": -3})), 0);
        assert_eq!(cache_write_tokens_of(&json!({"cache_write_token": "abc"})), 0);
    }

    /// Anthropic 流式出口 message_delta 透传缓存读/写 tokens（0 值别名不遮蔽）
    #[test]
    fn anthropic_message_delta_carries_cache_tokens() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines = lines(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":6,\"cache_read_input_tokens\":0,\"prompt_cache_hit_tokens\":80,\"cache_creation_input_tokens\":5}}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, failed_inline, _u) = stream_forward_ex(
            lines, &tx, crate::api_server::routes::Protocol::Anthropic, "msg_6", "m", &HashSet::new(), None,
        );
        assert!(err.is_none() && sent_any && !failed_inline);
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        let md = body.split("event: message_delta").nth(1).unwrap_or("");
        assert!(md.contains("\"input_tokens\":100"), "message_delta 需携带 input_tokens: {md}");
        assert!(
            md.contains("\"cache_read_input_tokens\":80"),
            "0 值别名不得遮蔽正值别名: {md}"
        );
        assert!(md.contains("\"cache_creation_input_tokens\":5"), "需透传写侧 tokens: {md}");
    }

    /// Anthropic 非流式出口 completion_to_anthropic 透传缓存读/写 tokens
    #[test]
    fn completion_to_anthropic_carries_cache_tokens() {
        let v = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 9,
                "completion_tokens": 1,
                "cache_read_input_tokens": 0,
                "prompt_cache_hit_tokens": 80,
                "cache_creation_input_tokens": 5
            }
        });
        let out = completion_to_anthropic(&v, "msg_7", "glm-5.3", None);
        let usage = out.get("usage").cloned().unwrap_or(json!({}));
        assert_eq!(usage["input_tokens"], json!(9));
        assert_eq!(usage["output_tokens"], json!(1));
        assert_eq!(
            usage["cache_read_input_tokens"], json!(80),
            "0 值别名不得遮蔽正值别名"
        );
        assert_eq!(usage["cache_creation_input_tokens"], json!(5));
    }

    /// issue #93 审查修复 #1/#6 + F4 移植：Responses 流式 function_call 的 namespace
    /// 还原由请求侧编码名集合闸门控制——登记 `mcp__node_repl__js` 时拆回
    /// {name:"js", namespace:"mcp__node_repl"}；未登记（空集合）原样透传不拆
    #[test]
    fn stream_forward_responses_function_call_split_respects_flag() {
        // 登记编码名：拆分还原
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines1 = lines(&[
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_js\",\"function\":{\"name\":\"mcp__node_repl__js\",\"arguments\":\"{\\\"code\\\":\\\"1\\\"\"}}]}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}],\"finish_reason\":\"tool_calls\"}}]}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, sent_any, _fi, _u) = stream_forward_ex(
            lines1,
            &tx,
            crate::api_server::routes::Protocol::Responses,
            "resp_ns",
            "m",
            &HashSet::from(["mcp__node_repl__js".to_string()]),
            None,
        );
        assert!(err.is_none());
        assert!(sent_any);
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(body.contains("\"type\":\"function_call\""));
        assert!(body.contains("\"name\":\"js\""));
        assert!(body.contains("\"namespace\":\"mcp__node_repl\""));
        assert!(!body.contains("mcp__node_repl__js"), "拆分后不应残留编码名");

        // 未登记（空集合）：编码名原样透传，无 namespace 字段
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(256);
        let lines2 = lines(&[
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_js\",\"function\":{\"name\":\"mcp__node_repl__js\",\"arguments\":\"{}\"}}]}}]}",
            "",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}}]}",
            "",
            "data: [DONE]",
            "",
        ]);
        let (err, _sent, _fi, _u) = stream_forward_ex(
            lines2,
            &tx,
            crate::api_server::routes::Protocol::Responses,
            "resp_nosplit",
            "m",
            &HashSet::new(),
            None,
        );
        assert!(err.is_none());
        drop(tx);
        let mut body = String::new();
        while let Ok(frame) = rx.try_recv() {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        assert!(body.contains("\"name\":\"mcp__node_repl__js\""));
        assert!(!body.contains("\"namespace\""));
    }

    /// CodeArts 错误帧（HTTP 200 + `error_code`/`error_msg`）必须识别为流内错误。
    /// 漏认时落进 Chunk 空 delta → 流结束零内容 → -9901「空完成」，上游真实原因
    /// （会话并发上限 / 参数不合法 / 模型抖动）被彻底吞掉，账号还会被误计
    /// Server 熔断 30 分钟。
    #[test]
    fn parse_data_recognizes_codearts_error_frame() {
        match parse_data(
            r#"{"error_code":"TM.00001041","error_msg":"并发会话数已达上限(3个)，请关闭部分会话后重试。","request_id":"r1"}"#,
        ) {
            Some(WbEvent::Error { msg, .. }) => {
                assert!(msg.contains("TM.00001041"), "码值必须留在 message 里供归因: {msg}");
                assert!(msg.contains("并发会话数已达上限"), "{msg}");
            }
            other => panic!("CodeArts 错误帧必须识别为 Error，实际 {other:?}"),
        }
        // 嵌套在 error 里的 error_code/error_msg 同口径
        match parse_data(r#"{"error":{"error_code":"InferHub.001001005.400","error_msg":"The request param is invalid"}}"#) {
            Some(WbEvent::Error { msg, .. }) => {
                assert!(msg.contains("InferHub.001001005.400"), "{msg}");
                assert!(msg.contains("param is invalid"), "{msg}");
            }
            other => panic!("嵌套 error 包裹必须识别为 Error，实际 {other:?}"),
        }
        // 正常 chunk（带 choices）不得被误判为错误
        assert!(matches!(
            parse_data(r#"{"choices":[{"delta":{"content":"hi"}}],"id":"c1"}"#),
            Some(WbEvent::Chunk { .. })
        ));
    }

    /// 端到端：码道流内错误帧（零正文）必须原样上抛真实错误，而不是退化成
    /// -9901「空完成」。这是用户侧症状的**精确复现**——上游 HTTP 200 + 一帧
    /// error_code 之后直接 EOF 时，修复前调用方只看到「零内容」。
    #[test]
    fn codearts_error_frame_surfaces_real_error_not_empty_completion() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = lines(&[
            "data: {\"error_code\":\"TM.00001041\",\"error_msg\":\"并发会话数已达上限(3个)，请关闭部分会话后重试。\"}",
            "",
        ]);
        let (err, sent_any, failed_inline, _u) = stream_forward_ex(
            src, &tx, crate::api_server::routes::Protocol::OpenAi, "chat-3", "deepseek-v4.1-flash",
            &HashSet::new(), None,
        );
        let (code, msg) = err.expect("流内错误帧必须上抛错误（未流出任何内容）");
        assert!(
            !crate::api_server::is_empty_completion(code, &msg),
            "不得退化成空完成哨兵：code={code} msg={msg}"
        );
        assert!(msg.contains("TM.00001041"), "真实错误码必须保留: {msg}");
        assert!(msg.contains("并发会话数已达上限"), "真实原因必须保留: {msg}");
        assert!(!sent_any, "首帧即错误，不得向客户端下发内容帧");
        assert!(!failed_inline);
        // 客户端一个字节都没收到（错误在换号重试前不下发）
        assert!(rx.try_recv().is_err());
    }

    /// 对照：真正零内容的 EOF（影子风控）仍必须走 -9901 哨兵换号重试，
    /// 本次修复不得把「上游确实什么都没给」误判成业务错误。
    #[test]
    fn silent_eof_still_yields_empty_completion_sentinel() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = lines(&["", ""]);
        let (err, sent_any, failed_inline, _u) = stream_forward_ex(
            src, &tx, crate::api_server::routes::Protocol::OpenAi, "chat-4", "m", &HashSet::new(), None,
        );
        let (code, msg) = err.expect("零内容 EOF 必须上抛哨兵");
        assert_eq!(code, crate::api_server::EMPTY_COMPLETION_CODE);
        assert!(crate::api_server::is_empty_completion(code, &msg));
        assert!(!sent_any && !failed_inline);
    }

    /// 非流式聚合路径同口径：错误帧必须让 aggregate 返回错误而非空 completion
    #[test]
    fn aggregate_reports_codearts_error_frame() {
        let (resp, err) = aggregate(
            lines(&[
                "data: {\"error_code\":\"InferHub.001001005.400\",\"error_msg\":\"The request param is invalid\"}",
                "",
            ]),
            "chat-5",
            None,
        );
        assert!(resp.is_none(), "错误帧不得被聚合成空 completion");
        let (_code, msg) = err.expect("必须返回错误");
        assert!(msg.contains("InferHub.001001005.400"), "{msg}");
    }
}
