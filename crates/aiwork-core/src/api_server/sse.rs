use std::io::{BufRead, BufReader, Read};

use serde_json::{json, Map, Value};

use super::wb_sse::{cache_write_tokens_of, cached_tokens_of};
use super::wb_upstream::{InterruptibleLines, LINE_POLL};
use crate::api_server::routes::stream_msg_or_fallback;

/// SOLO SSE 单事件
struct SoloEvent {
    event: String,
    response: String,
    reasoning: String,
    tool_calls: Option<Value>,
    usage: Option<Value>,
    finish_reason: String,
    error_code: Option<i64>,
    error_message: String,
}

impl SoloEvent {
    fn new(event: &str) -> Self {
        Self {
            event: event.to_string(),
            response: String::new(),
            reasoning: String::new(),
            tool_calls: None,
            usage: None,
            finish_reason: String::new(),
            error_code: None,
            error_message: String::new(),
        }
    }
}

/// 累积中的 cloud_agent tool_call（PR #303 移植）：上游会把 `arguments` 拆成
/// 多条字段级 JSON 片段（实测长参数按 `{"query":"片段"}` 连续多事件下发、
/// 同字段续写拼接），不能把每个片段当完整参数直接下发——否则产出多条
/// 残片调用（非法 JSON 参数，DSH Task 实测报 arguments 非 JSON）。
/// 按 toolcall_id 累积合并后，在事件边界统一转 OpenAI tool_calls
struct PendingToolCall {
    id: String,
    name: String,
    args: Map<String, Value>,
    /// arguments 无法按对象 patch 合并时的原文续写串（used_raw 置位）
    raw: String,
    used_raw: bool,
}

/// SSE 跨行状态
struct SseState {
    event: String,
    data: String,
    /// cloud_agent tool_call 计数：flush 时按事件序递增分配 OpenAI
    /// delta.tool_calls 的 index（#277 / PR #303 分片合并共用）
    tool_idx: u64,
    /// 累积中的 tool_call 参数分片（遇到下一个非 tool_call 事件边界再 flush）
    pending_tool_calls: Vec<PendingToolCall>,
    /// scan_line 一次扫描可能产出多个事件（先 flush tool_calls 再当前事件）：
    /// 事件队列暂存，调用方下一次调用继续吐出
    queued_events: std::collections::VecDeque<SoloEvent>,
    /// 传入行暂存（审查修复：queued_events 弹出返回时调用方传入的行不得
    /// 丢弃——先入队，排队事件吐完后继续处理，防 event:/data: 行丢失导致
    /// 下一事件解析错乱）
    queued_lines: std::collections::VecDeque<String>,
    /// A 修复（Medium）：收尾边界（done/turn_completion）已处理完成（含
    /// flush）标志——置位后迟到的 tool_call 参数片段直接丢弃（[DONE] 已发，
    /// 迟到 delta 违反 SSE 语义），第二个收尾边界的 flush 自然空转
    done_seen: bool,
}

impl SseState {
    fn new() -> Self {
        Self {
            event: String::new(),
            data: String::new(),
            tool_idx: 0,
            pending_tool_calls: Vec::new(),
            queued_events: std::collections::VecDeque::new(),
            queued_lines: std::collections::VecDeque::new(),
            done_seen: false,
        }
    }

    fn reset(&mut self) {
        self.event.clear();
        self.data.clear();
    }
}

/// 行源抽象（P1 修复2）：上游已经 wb_upstream::lines_with_first_byte_timeout
/// 包装（首字节 10s 超时 → 故障转移）产出的可中断行源。读错误等同 EOF
/// 终止转换（包装层已把读错误折叠为流结束）；上游停滞期间转换循环可通过
/// next_timeout 周期性醒来检查客户端断连
type LineSrc = InterruptibleLines;

/// 递归合并字段级参数片段：同字段字符串续写拼接（对象递归、数组追加，其余覆盖）
fn merge_tool_arg_patch(acc: &mut Map<String, Value>, patch: Map<String, Value>) {
    for (k, v) in patch {
        match (acc.get_mut(&k), v) {
            (Some(Value::String(a)), Value::String(b)) => a.push_str(&b),
            (Some(Value::Object(a)), Value::Object(b)) => merge_tool_arg_patch(a, b),
            (Some(Value::Array(a)), Value::Array(mut b)) => a.append(&mut b),
            (_, v) => {
                acc.insert(k, v);
            }
        }
    }
}

/// 累积一条 cloud_agent tool_call 事件（参数分片）：按 toolcall_id 定位既有
/// 累积项（缺失回退 id 字段，再缺失回退同名末条），合并 arguments patch
fn accumulate_tool_call_event(st: &mut SseState, data: &str) {
    // A 修复（done 后迟到分片守卫）：收尾边界（done/turn_completion）处理
    // 完成后到达的参数片段直接丢弃、不累积——[DONE] 已发（或即将发出），
    // 迟到 delta 违反 SSE 语义（drain_scan_tail 注释同款不变式）；顺带消除
    // 「跨 flush 同 id 续传重发完整 JSON 对象、拼接后非法」的残留路径
    if st.done_seen {
        return;
    }
    let Ok(raw) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let Some(obj) = raw.as_object() else { return };
    let name = obj
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let id = obj
        .get("toolcall_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let args_val = obj.get("arguments").cloned().unwrap_or(Value::Null);
    let pos = if !id.is_empty() {
        st.pending_tool_calls.iter().position(|p| p.id == id)
    } else if !name.is_empty() {
        // 无 id 回退：按同名末条定位（上游实测恒带 toolcall_id；两条同名无 id
        // 调用交错时理论上可能并流，属回退路径理论风险，注释固化假设）
        st.pending_tool_calls.iter().rposition(|p| p.name == name)
    } else if !st.pending_tool_calls.is_empty() {
        Some(st.pending_tool_calls.len() - 1)
    } else {
        None
    };
    let idx = match pos {
        Some(i) => i,
        None => {
            st.pending_tool_calls.push(PendingToolCall {
                id: id.clone(),
                name: name.clone(),
                args: Map::new(),
                raw: String::new(),
                used_raw: false,
            });
            st.pending_tool_calls.len() - 1
        }
    };
    let p = &mut st.pending_tool_calls[idx];
    if p.id.is_empty() && !id.is_empty() {
        p.id = id;
    }
    if p.name.is_empty() && !name.is_empty() {
        p.name = name;
    }
    match args_val {
        Value::String(s) => {
            if s.trim().is_empty() {
                return;
            }
            if p.used_raw {
                p.raw.push_str(&s);
                return;
            }
            match serde_json::from_str::<Value>(s.trim()) {
                Ok(Value::Object(patch)) => merge_tool_arg_patch(&mut p.args, patch),
                _ => {
                    // 非对象 JSON（片段首串即非法）：改走原文续写拼接
                    p.used_raw = true;
                    p.raw.push_str(&s);
                }
            }
        }
        Value::Object(patch) => merge_tool_arg_patch(&mut p.args, patch),
        Value::Null => {}
        other => {
            p.used_raw = true;
            p.raw = other.to_string();
        }
    }
}

/// 把累积的 tool_call 分片统一转成一条 OpenAI `tool_calls` 事件
/// （多调用 index 递增；run_mcp 解包 + mcp__local__ 前缀剥离口径同 #277）
fn flush_pending_tool_calls(st: &mut SseState) -> Option<SoloEvent> {
    if st.pending_tool_calls.is_empty() {
        return None;
    }
    let pending = std::mem::take(&mut st.pending_tool_calls);
    let mut calls = Vec::with_capacity(pending.len());
    for mut p in pending {
        // 空名畸形项（无 tool_name 也无分片回填）：跳过，不产出空 delta
        // 扰动 sent_any 语义（口径同 #277 原 tool_call 分支守卫）。
        // 审查修复（M1，2026-12-24）：删除 cont_index/flushed_ids 死代码——
        // flush 仅发生在收尾边界（其后 done_seen 置位、片段不再累积）与 EOF
        // drain（其后循环退出）两个位置，「flush 后同 id 再累积续传」不可达；
        // 且续传条目按完整对象重发会让客户端按 index 拼出非法 JSON
        if p.name.is_empty() {
            continue;
        }
        let idx = st.tool_idx;
        st.tool_idx += 1;
        let merged = if p.used_raw && !p.raw.trim().is_empty() {
            match serde_json::from_str::<Value>(p.raw.trim()) {
                Ok(Value::Object(m)) => {
                    // C 修复 + 审查 Medium 修复（2026-12-24）：raw 累积后可整体
                    // 解析为对象时，不得整段丢弃此前按对象形态合并累积的 p.args。
                    // raw 为后到片段且已构成完整对象 ⇒ 以 raw 对象为准、args 仅
                    // 补 raw 缺失键——此前经 merge_tool_arg_patch 合并，同键字符串
                    // 走「拼接」语义，args 与 raw 同键冲突会产出 `parfull` 式
                    // 损坏参数（回归测试 t13）
                    let mut merged_args = m;
                    for (k, v) in std::mem::take(&mut p.args) {
                        merged_args.entry(k).or_insert(v);
                    }
                    Value::Object(merged_args)
                }
                _ if !p.args.is_empty() => Value::Object(p.args),
                _ => Value::String(p.raw),
            }
        } else {
            Value::Object(p.args)
        };
        let (name, arguments) = if p.name == "run_mcp" {
            // solo_agent run_mcp 转发：内层 tool_name 为裸名；args 为参数对象
            // 或 JSON 字符串（原文即参数文本，两种形态都兼容，口径同 #277）
            let inner_name = merged
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let inner_args = merged.get("args").cloned().unwrap_or_else(|| json!({}));
            let arguments = match inner_args {
                Value::String(s) => s,
                other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
            };
            (
                if inner_name.is_empty() {
                    p.name.clone()
                } else {
                    inner_name
                },
                arguments,
            )
        } else {
            let stripped = p
                .name
                .strip_prefix("mcp__local__")
                .unwrap_or(&p.name)
                .to_string();
            (
                stripped,
                serde_json::to_string(&merged).unwrap_or_else(|_| "{}".into()),
            )
        };
        // name 缺省不写入 delta（防御性：片段仅携带参数形态），避免空名覆盖
        let mut function = Map::new();
        if !name.is_empty() {
            function.insert("name".into(), json!(name));
        }
        function.insert("arguments".into(), json!(arguments));
        calls.push(json!({
            "index": idx,
            "id": if p.id.is_empty() { json!(format!("call_{}", idx)) } else { json!(p.id) },
            "type": "function",
            "function": Value::Object(function),
        }));
    }
    if calls.is_empty() {
        return None;
    }
    let mut ev = SoloEvent::new("output");
    ev.tool_calls = Some(Value::Array(calls));
    Some(ev)
}

/// 流结束（EOF）时排出残留事件：先把滞留在 queued_lines 的传入行逐行喂回
/// 行解析逻辑（process_line）排空（B 修复——此前滞留行不参与解析，可构成
/// 完整 error/token_usage 事件被静默丢弃，最坏丢 error 按成功收尾），再按序
/// 弹出已排队事件；`flush_pending` 为真且未过收尾边界（done_seen 为假）时，
/// 最后把未 flush 的 tool_call 分片合并下发（收尾帧未发 = saw_done 为假）。
/// 上游在 tool_call 片段后直接断流（无 done/turn_completion 收尾帧）时避免
/// 整段已合并完成的工具调用静默丢失；saw_done/done_seen 后禁止 flush——
/// [DONE] 已发给客户端，迟到 delta 违反 SSE 语义（分片按原语义丢弃，A 修复：
/// done_seen 置位后片段不再累积）
fn drain_scan_tail(st: &mut SseState, flush_pending: bool) -> Option<SoloEvent> {
    while let Some(line) = st.queued_lines.pop_front() {
        process_line(st, &line);
    }
    if let Some(ev) = st.queued_events.pop_front() {
        return Some(ev);
    }
    if flush_pending && !st.done_seen {
        return flush_pending_tool_calls(st);
    }
    None
}

/// 处理一行 SSE 文本（B 修复抽出为可复用单行处理函数，scan_line 与
/// drain_scan_tail 共用）：空行 = 事件边界（解析并产出事件入队，收尾边界
/// 统一 flush tool_call 分片），event:/data: 前缀行累积当前事件字段
fn process_line(st: &mut SseState, line: &str) {
    if line.is_empty() {
        if st.event.is_empty() {
            st.reset();
            return;
        }
        let event = std::mem::take(&mut st.event);
        let data = std::mem::take(&mut st.data);
        st.reset();
        let cur = parse_solo_line(&event, &data);
        match event.trim() {
            "tool_call" => {
                // 参数分片：累积合并，不直接产出（片段非完整调用）；
                // done_seen 置位后迟到片段在 accumulate 内直接丢弃
                accumulate_tool_call_event(st, &data);
                return;
            }
            "error" => {
                // 错误优先：丢弃未完成的 tool_call 分片，仅下发错误事件。
                // 审查修复（2026-12-24 Low）：错误同为终态边界——置位 done_seen，
                // 其后同 id 迟到片段不再作为 cont 续传条目在 EOF drain 时产出
                // 孤儿 tool_calls delta（error 路径无收尾帧无 [DONE]）
                st.pending_tool_calls.clear();
                st.done_seen = true;
            }
            _ => {}
        }
        // 仅收尾边界 flush（done/turn_completion）：见 scan_line 函数头注释
        if matches!(event.trim(), "done" | "turn_completion") {
            if !st.pending_tool_calls.is_empty() {
                if let Some(flush) = flush_pending_tool_calls(st) {
                    if let Some(c) = cur {
                        st.queued_events.push_back(c);
                    }
                    st.queued_events.push_front(flush);
                    // A 修复：收尾边界处理完成（含 flush）——置位 done_seen，
                    // 其后迟到参数片段直接丢弃（不累积、不续传）
                    st.done_seen = true;
                    return;
                }
            }
            // A 修复：收尾边界事件已产出（转换器随即发收尾帧+[DONE]）——
            // 置位 done_seen，其后迟到参数片段直接丢弃
            st.done_seen = true;
        }
        if let Some(ev) = cur {
            st.queued_events.push_back(ev);
        }
        return;
    }
    if let Some(rest) = line.strip_prefix("event:") {
        st.event = rest.trim().to_string();
    } else if let Some(rest) = line.strip_prefix("data:") {
        // 审查修复（L）：SSE 规范多行 data 以 \n join——当前上游事件均单行
        // JSON 不受影响，防御性对齐规范（直连会把多行事件粘连成非法 JSON）
        if !st.data.is_empty() {
            st.data.push('\n');
        }
        st.data.push_str(rest);
    }
}

/// 处理一行，返回触发的事件（空行时解析并返回）。
/// cloud_agent tool_call 分片先累积，仅在 done/turn_completion 收尾边界
/// （或 EOF drain）flush 成完整 tool_calls 事件并优先返回，当前事件排队
/// （一次扫描可能产出多个事件）。审查修复：不在任意事件边界提前 flush——
/// 上游把同 id 参数片段与 output/token_usage 等事件交错下发时，提前 flush
/// 会把片段拆成多条残片调用（arguments 非法 JSON）；收尾边界统一 flush
/// 保证同 id 片段全部合并。传入行先入 queued_lines：排队事件吐完后继续
/// 处理，行不丢失。单行解析逻辑见 process_line（B 修复抽出，drain 复用）
fn scan_line(st: &mut SseState, line: &str) -> Option<SoloEvent> {
    st.queued_lines.push_back(line.to_string());
    loop {
        if let Some(ev) = st.queued_events.pop_front() {
            return Some(ev);
        }
        let Some(line) = st.queued_lines.pop_front() else {
            return None;
        };
        process_line(st, &line);
    }
}

fn parse_solo_line(event: &str, data: &str) -> Option<SoloEvent> {
    let mut ev = SoloEvent::new(event.trim());
    if data.is_empty() {
        return Some(ev);
    }
    let raw: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let obj = match raw.as_object() {
        Some(o) => o,
        None => return Some(ev),
    };
    match ev.event.as_str() {
        "output" => {
            if let Some(s) = obj.get("response").and_then(|v| v.as_str()) {
                ev.response = s.to_string();
            }
            if let Some(s) = obj.get("reasoning_content").and_then(|v| v.as_str()) {
                ev.reasoning = s.to_string();
            }
            if let Some(tc) = obj.get("tool_calls") {
                if !tc.is_null() {
                    ev.tool_calls = Some(tc.clone());
                }
            }
        }
        "thought" => {
            // create_agent_task 曾使用 event:thought，llm_utils_chat 使用 event:output
            // 保留 thought 处理以兼容两种端点
            if let Some(s) = obj.get("thought").and_then(|v| v.as_str()) {
                ev.response = s.to_string();
            }
            if let Some(s) = obj.get("reasoning_content").and_then(|v| v.as_str()) {
                ev.reasoning = s.to_string();
            }
            if let Some(tc) = obj.get("tool_calls") {
                if !tc.is_null() {
                    ev.tool_calls = Some(tc.clone());
                }
            }
        }
        "token_usage" => {
            ev.usage = Some(raw.clone());
        }
        // done / turn_completion 口径统一（issue #280）：finish_reason 非空
        // 透传，空值/缺省归一 stop；上游原生 "max_tokens" 是 length 的同义
        // 截断值，同义归一到 OpenAI 标准词表（审查修复：截断语义保留，Anthropic
        // 出口经 anthropic_stop_reason 正确映射 max_tokens，wb_responses 识别
        // incomplete）；其余词表外非标值透传由客户端自识别。
        // 此前 turn_completion 白名单把词表外值误归 stop（截断语义丢失）、
        // done 缺字段透传空串（OpenAI 收尾帧缺 finish_reason 字段）；
        // 工具回合 stop 升级逻辑见各出口收尾分支（issue #148）
        "done" | "turn_completion" => {
            let fr = obj
                .get("finish_reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("stop");
            ev.finish_reason = if fr == "max_tokens" { "length" } else { fr }.to_string();
        }
        // cloud_agent 工具调用（issue #277）：独立 tool_call 事件，携带完整
        // toolcall_id/tool_name/arguments（JSON 字符串）。归一为 output 事件 +
        // OpenAI tool_calls 数组形态 → 5 个既有消费点（流式转换/聚合/Anthropic/
        // Text）零改动。两种形态（#277 2B-pencil 实测）：
        // - solo_work_lite/solo_agent_lite 直露：tool_name = mcp__local__<name>
        // - solo_agent 走 run_mcp 转发：tool_name = "run_mcp"，arguments 内层
        //   {"args":{...},"server_name":"local","tool_name":"<name>"}
        // 统一解包出裸工具名 + 参数后下发；solo_agent 自带内置工具（Agent/
        // TaskStop/ToolSearch 等，#277 未解项）原样透传由客户端自识别
        // cloud_agent 工具调用（issue #277 + PR #303 分片合并）：独立 tool_call
        // 事件由 scan_line 按 toolcall_id 累积参数分片（上游会把 arguments 拆成
        // 多条字段级片段），事件边界统一 flush 为 OpenAI tool_calls 数组形态 →
        // 5 个既有消费点（流式转换/聚合/Anthropic/Text）零改动。此分支保留
        // 空操作：parse_solo_line 不再单独产出 tool_call 事件
        "tool_call" => {}
        "error" => {
            // PR #302 移植：code 可能为数字或数字字符串；亦兼容 {"error":{"code",
            // "message"}} 包装形态——顶层无 code 时回落 error 对象取值
            let err_obj = match obj.get("error").and_then(Value::as_object) {
                Some(e) if !obj.contains_key("code") => e,
                _ => obj,
            };
            let code_val = err_obj.get("code");
            ev.error_code = code_val.and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            });
            // T9 观测性修复：message 缺失、非字符串或空/纯空白串时回退读取 msg 字段，
            // 便于确认上游是否通过 msg 携带配额/受限详情
            ev.error_message = err_obj
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| err_obj.get("msg").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
        }
        _ => {}
    }
    Some(ev)
}

/// 工具名逆向回改映射（issue #150）：请求侧 apply_tool_alias_forward 产出的
/// 别名→原名逆映射，按请求作用域（与账号/轮换无关）；None = 无工具别名
type ToolAliasReverse = std::collections::HashMap<String, String>;

/// 工具名逆向回改（issue #150）：响应侧把上游所见别名换回客户端原名——
/// 客户端按名匹配响应 tool_calls/tool_use，单向改名即废。None / 未命中 = 原样
fn rename_tool_back(map: Option<&ToolAliasReverse>, name: &mut String) {
    if let Some(orig) = map.and_then(|m| m.get(name.as_str())) {
        *name = orig.clone();
    }
}

/// 流式转换：SOLO SSE → OpenAI SSE chunks，逐 chunk 通过 sender 发送
///
/// 返回 (错误信息, 是否已向客户端发送过数据, 上游 token usage)。
/// 若上游首个事件即 error（尚未发送任何数据），错误不下发，
/// 由调用方决定重试（如 4001 改 function）或透传给客户端。
/// 行源：wb_upstream::lines_with_first_byte_timeout 包装（首字 10s 超时 →
/// 故障转移）产出的可中断行源
pub fn stream_convert_lines(
    lines: InterruptibleLines,
    sender: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    chat_id: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    stream_convert_src(lines, sender, chat_id, tool_alias)
}

fn stream_convert_src(
    mut src: LineSrc,
    sender: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    chat_id: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    let mut st = SseState::new();
    let mut pending_usage: Option<Value> = None;
    let mut saw_done = false;
    let mut sent_any = false;
    // 真实内容标记（正文/思考链/工具调用任一非空）；占位 role chunk 不计入。
    // 空完成（影子风控）检测依据（issue #57）
    let mut has_content = false;
    // issue #148：本流是否出现过 tool_calls。Trae 上游对带工具调用的完成帧
    // 误标 finish_reason=stop，逐字透传会被严格客户端（Vercel AI SDK 等）
    // 取消全部 pending 工具并结束回合——收尾帧需按此状态升级
    let mut saw_tool_calls = false;
    let mut error_info: Option<(i64, String)> = None;

    let write_chunk = |delta: Value, finish: &str, pending_usage: &Option<Value>| -> String {
        let mut choices = vec![json!({
            "index": 0,
            "delta": delta,
        })];
        if !finish.is_empty() {
            if let Some(c) = choices.get_mut(0).and_then(|c| c.as_object_mut()) {
                c.insert("finish_reason".into(), json!(finish));
            }
        }
        let mut chunk = json!({
            "id": chat_id,
            "object": "chat.completion.chunk",
            "created": now_ts(),
            "model": "",
            "choices": choices,
        });
        if pending_usage.is_some() {
            if let Some(c) = chunk.as_object_mut() {
                c.insert("usage".into(), pending_usage.clone().unwrap());
            }
        }
        format!("data: {}\n\n", chunk)
    };

    loop {
        // 客户端断连：立即停止读上游，释放连接与账号并发槽（对齐 anthropic 版）
        if sender.is_closed() {
            break;
        }
        // 断连 + 上游停滞：带超时取行，停滞期间每 LINE_POLL 醒来检查客户端
        // 是否断连（sender.is_closed()），不再死等上游下一行（最长 300s 读超时）
        let mut eof = false;
        let line = match src.next_timeout(LINE_POLL) {
            Ok(Some(line)) => line,
            Ok(None) => {
                eof = true;
                String::new()
            } // 流结束（读错误折叠为 EOF）
            Err(()) => {
                if sender.is_closed() {
                    break; // 客户端已断连：退出，释放上游连接与账号并发槽
                }
                continue; // 仅停滞未断连：继续等待
            }
        };
        let ev = if eof {
            // EOF：排出残留事件（含 flush 未完成的 tool_call 分片），排空后退出
            drain_scan_tail(&mut st, !saw_done)
        } else {
            scan_line(&mut st, &line.trim_end())
        };
        if let Some(ev) = ev {
            match ev.event.as_str() {
                "output" | "thought" => {
                    let mut delta = Map::new();
                    if !ev.response.is_empty() {
                        delta.insert("content".into(), json!(ev.response));
                    }
                    if !ev.reasoning.is_empty() {
                        delta.insert("reasoning_content".into(), json!(ev.reasoning));
                    }
                    if let Some(tc) = &ev.tool_calls {
                        if let Some(arr) = tc.as_array() {
                            let converted: Vec<Value> = arr
                                .iter()
                                .map(|call| {
                                    let mut c = call.clone();
                                    if let Some(fc) = c.get("function_call").cloned() {
                                        if let Some(obj) = c.as_object_mut() {
                                            obj.insert("function".into(), fc);
                                            obj.remove("function_call");
                                        }
                                    }
                                    if let Some(fn_obj) = c.get("function").and_then(|f| f.as_object()).cloned() {
                                        let mut clean = fn_obj.clone();
                                        clean.remove("namespace");
                                        clean.remove("partial_arguments");
                                        // issue #150：别名回改——上游所见的别名换回客户端原名
                                        if let Some(m) = tool_alias {
                                            if let Some(n) =
                                                clean.get("name").and_then(Value::as_str)
                                            {
                                                if let Some(orig) = m.get(n) {
                                                    clean.insert(
                                                        "name".into(),
                                                        Value::String(orig.clone()),
                                                    );
                                                }
                                            }
                                        }
                                        if let Some(obj) = c.as_object_mut() {
                                            obj.insert("function".into(), Value::Object(clean));
                                        }
                                    }
                                    c
                                })
                                .collect();
                            if !converted.is_empty() {
                                saw_tool_calls = true;
                                delta.insert("tool_calls".into(), json!(converted));
                            }
                        }
                    }
                    if !delta.is_empty() {
                        has_content = true;
                        let data = write_chunk(Value::Object(delta), "", &pending_usage);
                        // 客户端断连检测：发送失败即退出读循环，释放上游与账号并发槽
                        if sender.blocking_send(Ok(bytes::Bytes::from(data))).is_err() {
                            break;
                        }
                        sent_any = true;
                    } else if !sent_any {
                        // 空 delta 的首个 output：上游已开始产出，
                        // 发出仅含 role 的空 chunk 占位，让 sent_any 语义与真实下发一致
                        let data = write_chunk(json!({ "role": "assistant" }), "", &pending_usage);
                        if sender.blocking_send(Ok(bytes::Bytes::from(data))).is_err() {
                            break;
                        }
                        sent_any = true;
                    }
                }
                "token_usage" => {
                    pending_usage = Some(normalize_openai_usage(
                        &ev.usage.clone().unwrap_or(json!({})),
                    ));
                }
                "done" | "turn_completion" => {
                    // 审查 Low 修复：上游偶发双完成事件（done + turn_completion），
                    // 首个完成帧已发则忽略后续，防同一 SSE 流拼接第二份收尾帧
                    if saw_done {
                        continue;
                    }
                    // 审查修复（第三轮 Medium）：error→done 序列下真实业务错误优先——
                    // error 未流出时延迟上抛（不 break），随后 done 会无条件以 EMPTY
                    // 哨兵覆盖 error_info，真实错误丢失。已有错误且无内容直接收束；
                    // 交叉审查回落：内容已流出时（error 后上游继续吐内容的罕见序列）
                    // 不提前 break，回落正常收尾发 finish+[DONE]，防客户端收到截断流
                    if error_info.is_some() && !has_content {
                        break;
                    }
                    if !has_content {
                        // 空完成（影子风控/上游异常）：不发收尾帧，以哨兵错误上抛
                        // 调用方换号重试（issue #57，不再把空响应伪装成正常完成）。
                        // 审查修复（2026-11-21）：error_info 已有值（上游「流内 error
                        // 帧+无正文+done 收尾」序列）不得覆盖为空完成哨兵——请求级
                        // 错误会被误走「空完成换号重试」全池轮换（上游同源，需回提 main）
                        if error_info.is_none() {
                            error_info = Some((
                                crate::api_server::EMPTY_COMPLETION_CODE,
                                super::EMPTY_COMPLETION_MSG.to_string(),
                            ));
                        }
                        break;
                    }
                    // issue #148：OpenAI 语义要求本流出现过 tool_calls 时收尾帧
                    // finish_reason 必须为 "tool_calls"（无论上游给 stop、空串还是
                    // turn_completion 缺省 stop），否则客户端取消全部工具调用；
                    // 仅升级 stop/空串，保留 length/content_filter 等真实截断语义
                    let finish = if saw_tool_calls
                        && (ev.finish_reason.is_empty() || ev.finish_reason == "stop")
                    {
                        "tool_calls"
                    } else {
                        ev.finish_reason.as_str()
                    };
                    let data = write_chunk(json!({}), finish, &pending_usage);
                    if sender.blocking_send(Ok(bytes::Bytes::from(data))).is_err() {
                        break;
                    }
                    let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                    saw_done = true;
                    sent_any = true;
                }
                "error" => {
                    // 迟到错误守卫（docker 审查 #2 同族）：done 已收口（[DONE] 已发）
                    // 后上游再滴出的 error 不得再向客户端拼接第二份 error+[DONE] 帧、
                    // 不得改写 error_info——已完整交付的请求被迟到错误记为失败会
                    // 触发调用方误落账/冷却正常账号
                    if saw_done {
                        continue;
                    }
                    let code = ev.error_code.unwrap_or(0);
                    error_info = Some((code, ev.error_message.clone()));
                    // 已有数据流出：就地透传错误并结束；否则延迟给调用方决策（可重试）
                    if sent_any {
                        // 空 message 兜底（issue #71）：inline 与延迟透传同防线
                        let (err_type, err_code, msg) =
                            if super::is_trae_plan_restricted_error(code, &ev.error_message) {
                                (
                                    "invalid_request_error",
                                    json!("plan_limit_exceeded"),
                                    super::format_trae_plan_restricted_msg(code, &ev.error_message),
                                )
                            } else {
                                (
                                    "api_error",
                                    json!(code),
                                    stream_msg_or_fallback(&ev.error_message, code).into_owned(),
                                )
                            };
                        let error_chunk = json!({
                            "error": {
                                "message": msg,
                                "type": err_type,
                                "code": err_code,
                            }
                        });
                        if sender.blocking_send(Ok(bytes::Bytes::from(format!(
                            "data: {}\n\n",
                            error_chunk
                        )))).is_err() {
                            break;
                        }
                        let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                        saw_done = true;
                    }
                }
                _ => {}
            }
        } else if eof {
            break;
        }
    }

    // 传输层掐断捕获（issue #158 报错A，P2-1）：读错误此前被折叠为 EOF——
    // 有内容时补帧静默伪装成功、零内容时误计空完成。按文本特征识别为传输
    // 掐断哨兵上抛（其余读错误维持折叠语义不变）
    let read_cut = src
        .take_read_error()
        .filter(|e| super::is_transport_cut_text(&e.to_string()));

    if !saw_done && error_info.is_none() {
        if let Some(e) = read_cut {
            if !has_content {
                // 零内容被掐：传输掐断哨兵（不用 EMPTY——网络掐断不应计入
                // 空完成指纹口径）；不发 [DONE]，交调用方换号重试
                error_info = Some((
                    super::TRANSPORT_CUT_CODE,
                    format!("{}{}", super::TRANSPORT_CUT_MSG_PREFIX, e),
                ));
            } else {
                // 有内容被掐：照旧补发收尾帧+[DONE]，但不再静默伪装成功——上抛
                // 哨兵供 route 层结构化日志观测（长流被掐从「不可见」变「可见」）。
                // issue #280：上游未发 done 即被掐，内容必为半截，收尾帧按 length
                // 标记截断（有工具时仍按 #148 升级 tool_calls）
                let finish = if saw_tool_calls { "tool_calls" } else { "length" };
                let data = write_chunk(json!({}), finish, &pending_usage);
                let _ = sender.blocking_send(Ok(bytes::Bytes::from(data)));
                let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                error_info = Some((
                    super::TRANSPORT_CUT_CODE,
                    format!("{}{}", super::TRANSPORT_CUT_MSG_PREFIX, e),
                ));
            }
        } else if !has_content {
            // EOF 且零内容：同样视为空完成（换号重试，不发 [DONE]）；判定与
            // 客户端在线解耦——断连也上抛哨兵，否则调用方误判成功绑粘性
            error_info = Some((
                crate::api_server::EMPTY_COMPLETION_CODE,
                super::EMPTY_COMPLETION_MSG.to_string(),
            ));
        } else {
            // issue #148：EOF 兜底补发收尾帧（含 finish_reason）再发 [DONE]——
            // 此前只发 [DONE]，带工具调用的半截流同样会被取消工具。
            // issue #280：上游未发 done 即 EOF，内容必为半截，无工具时按
            // length 标记截断而非伪装自然结束
            let finish = if saw_tool_calls { "tool_calls" } else { "length" };
            let data = write_chunk(json!({}), finish, &pending_usage);
            let _ = sender.blocking_send(Ok(bytes::Bytes::from(data)));
            let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
        }
    }

    (
        error_info.map(|(code, msg)| (code, msg)),
        sent_any,
        pending_usage,
    )
}

/// 流式转换：SOLO SSE → OpenAI legacy text completion SSE（/v1/completions，T9）
/// delta.content → choices[].text 块；reasoning_content 无对应字段，跳过
pub fn stream_convert_text_lines(
    lines: InterruptibleLines,
    sender: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    completion_id: &str,
    model: &str,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    stream_convert_text_src(lines, sender, completion_id, model)
}

fn stream_convert_text_src(
    mut src: LineSrc,
    sender: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    completion_id: &str,
    model: &str,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    let mut st = SseState::new();
    let mut pending_usage: Option<Value> = None;
    let mut saw_done = false;
    let mut sent_any = false;
    let mut has_content = false; // 空完成检测（issue #57）
    let mut error_info: Option<(i64, String)> = None;

    let write_chunk = |text: &str, finish: &str, usage: &Option<Value>| -> String {
        let mut choice = json!({ "text": text, "index": 0 });
        if !finish.is_empty() {
            choice["finish_reason"] = json!(finish);
        }
        let mut chunk = json!({
            "id": completion_id,
            "object": "text_completion",
            "created": now_ts(),
            "model": model,
            "choices": [choice],
        });
        if let Some(u) = usage {
            chunk["usage"] = u.clone();
        }
        format!("data: {}\n\n", chunk)
    };

    loop {
        // 客户端断连：立即停止读上游，释放连接与账号并发槽（对齐 anthropic 版）
        if sender.is_closed() {
            break;
        }
        // 断连 + 上游停滞：同 stream_convert_src，停滞期间周期性检查断连
        let mut eof = false;
        let line = match src.next_timeout(LINE_POLL) {
            Ok(Some(line)) => line,
            Ok(None) => {
                eof = true;
                String::new()
            }
            Err(()) => {
                if sender.is_closed() {
                    break;
                }
                continue;
            }
        };
        let ev = if eof {
            // EOF：排出残留事件（含 flush 未完成的 tool_call 分片），排空后退出
            drain_scan_tail(&mut st, !saw_done)
        } else {
            scan_line(&mut st, &line.trim_end())
        };
        if let Some(ev) = ev {
            match ev.event.as_str() {
                "output" | "thought" => {
                    if !ev.response.is_empty() {
                        has_content = true;
                        let data = write_chunk(&ev.response, "", &pending_usage);
                        if sender.blocking_send(Ok(bytes::Bytes::from(data))).is_err() {
                            break;
                        }
                        sent_any = true;
                    }
                }
                "token_usage" => {
                    pending_usage = Some(normalize_openai_usage(
                        &ev.usage.clone().unwrap_or(json!({})),
                    ));
                }
                "done" | "turn_completion" => {
                    // 审查 Low 修复：上游偶发双完成事件（done + turn_completion），
                    // 首个完成帧已发则忽略后续，防同一 SSE 流拼接第二份收尾帧
                    if saw_done {
                        continue;
                    }
                    // 审查修复（第三轮 Medium）：error→done 序列下真实业务错误优先，
                    // 口径同 stream_convert_lines（已有错误且无内容才收束；内容已流出
                    // 时回落正常收尾防截断流，同上）
                    if error_info.is_some() && !has_content {
                        break;
                    }
                    if !has_content {
                        // 空完成（影子风控/上游异常）：不发收尾帧，以哨兵错误上抛
                        // 调用方换号重试（issue #57）。审查修复（2026-11-21）：
                        // 已有流内 error 不得覆盖为空完成哨兵（同上，上游同源）
                        if error_info.is_none() {
                            error_info = Some((
                                crate::api_server::EMPTY_COMPLETION_CODE,
                                super::EMPTY_COMPLETION_MSG.to_string(),
                            ));
                        }
                        break;
                    }
                    let data = write_chunk("", &ev.finish_reason, &pending_usage);
                    if sender.blocking_send(Ok(bytes::Bytes::from(data))).is_err() {
                        break;
                    }
                    let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                    saw_done = true;
                    sent_any = true;
                }
                "error" => {
                    // 迟到错误守卫（docker 审查 #2 同族，与 stream_convert_lines 同款）
                    if saw_done {
                        continue;
                    }
                    let code = ev.error_code.unwrap_or(0);
                    error_info = Some((code, ev.error_message.clone()));
                    // 已有文本流出：就地透传错误并结束；否则延迟给调用方决策（可重试）
                    if sent_any {
                        // 空 message 兜底（issue #71）：inline 与延迟透传同防线
                        let (err_type, err_code, msg) =
                            if super::is_trae_plan_restricted_error(code, &ev.error_message) {
                                (
                                    "invalid_request_error",
                                    json!("plan_limit_exceeded"),
                                    super::format_trae_plan_restricted_msg(code, &ev.error_message),
                                )
                            } else {
                                (
                                    "api_error",
                                    json!(code),
                                    stream_msg_or_fallback(&ev.error_message, code).into_owned(),
                                )
                            };
                        let error_chunk = json!({
                            "error": {
                                "message": msg,
                                "type": err_type,
                                "code": err_code,
                            }
                        });
                        if sender.blocking_send(Ok(bytes::Bytes::from(format!(
                            "data: {}\n\n",
                            error_chunk
                        )))).is_err() {
                            break;
                        }
                        let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                        saw_done = true;
                    }
                }
                _ => {}
            }
        } else if eof {
            break;
        }
    }

    // 传输层掐断捕获（issue #158 报错A，P2-1）：同 stream_convert_lines
    let read_cut = src
        .take_read_error()
        .filter(|e| super::is_transport_cut_text(&e.to_string()));

    if !saw_done && error_info.is_none() {
        if let Some(e) = read_cut {
            if !has_content {
                // 零内容被掐：传输掐断哨兵（不用 EMPTY）；不发 [DONE]，交调用方换号
                error_info = Some((
                    super::TRANSPORT_CUT_CODE,
                    format!("{}{}", super::TRANSPORT_CUT_MSG_PREFIX, e),
                ));
            } else {
                // 有内容被掐：照旧补发收尾帧+[DONE]，再上抛哨兵供 route 层
                // 观测。issue #280：半截内容按 length 标记截断
                let data = write_chunk("", "length", &pending_usage);
                let _ = sender.blocking_send(Ok(bytes::Bytes::from(data)));
                let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
                error_info = Some((
                    super::TRANSPORT_CUT_CODE,
                    format!("{}{}", super::TRANSPORT_CUT_MSG_PREFIX, e),
                ));
            }
        } else if !has_content {
            // EOF 且零内容：同样视为空完成（换号重试，不发 [DONE]）；判定与
            // 客户端在线解耦——断连也上抛哨兵，否则调用方误判成功绑粘性
            error_info = Some((
                crate::api_server::EMPTY_COMPLETION_CODE,
                super::EMPTY_COMPLETION_MSG.to_string(),
            ));
        } else {
            // issue #148：EOF 兜底补发收尾帧；issue #280：legacy text 无工具
            // 语义，半截内容按 length 标记截断而非伪装自然结束
            let data = write_chunk("", "length", &pending_usage);
            let _ = sender.blocking_send(Ok(bytes::Bytes::from(data)));
            let _ = sender.blocking_send(Ok(bytes::Bytes::from("data: [DONE]\n\n")));
        }
    }

    (error_info, sent_any, pending_usage)
}

/// 纯文本收集器：output/thought 文本 + tool_calls 跨事件合并 + usage + error
struct PlainCollect {
    content: String,
    reasoning: String,
    finish_reason: String,
    usage: Option<Value>,
    error_info: Option<(i64, String)>,
    /// 传输层掐断读错误（issue #158 报错A，P2-1 聚合侧补齐）：此前读错误被
    /// `Err(_) => break` 静默折叠为 EOF——上游 h2 RST/连接重置掐断长响应时，
    /// 半截内容以 finish_reason="stop" 完整返回客户端，tool_calls 残缺也不换号。
    /// 仅留存传输掐断特征读错误（对齐流式侧 is_transport_cut_text 过滤口径），
    /// 其余读错误维持折叠语义不变；saw_done 后的读错误不算（完整响应后关闭）
    read_error: Option<String>,
    /// 审查修复（M6）：按 index 分段合并后的 tool_calls（与流式侧对称）
    tools: Vec<Value>,
}

/// 审查修复（M6）：SOLO tool_call 分片规范化——function_call 旧形态转
/// function、剔除 namespace/partial_arguments（与流式侧转换同口径）
fn normalize_tool_delta(mut c: Value) -> Value {
    if let Some(fc) = c.get("function_call").cloned() {
        if let Some(obj) = c.as_object_mut() {
            obj.insert("function".into(), fc);
            obj.remove("function_call");
        }
    }
    if let Some(fn_obj) = c.get("function").and_then(Value::as_object).cloned() {
        let mut clean = fn_obj;
        clean.remove("namespace");
        clean.remove("partial_arguments");
        if let Some(obj) = c.as_object_mut() {
            obj.insert("function".into(), Value::Object(clean));
        }
    }
    c
}

/// 审查修复（M6）：向既有 tool 槽位合并后续分片——id/type 非空覆盖（首片带全），
/// function.name 非空覆盖，function.arguments 字符串追加
fn merge_tool_slot(t: &mut Value, call: &Value) {
    let Some(obj) = t.as_object_mut() else { return };
    for k in ["id", "type"] {
        if let Some(v) = call.get(k).and_then(Value::as_str) {
            if !v.is_empty() {
                obj.insert(k.to_string(), json!(v));
            }
        }
    }
    let name = call
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = call
        .get("function")
        .and_then(|f| f.get("arguments"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if name.is_empty() && args.is_empty() {
        return;
    }
    if let Some(fo) = obj.get_mut("function").and_then(Value::as_object_mut) {
        if !name.is_empty() {
            fo.insert("name".into(), json!(name));
        }
        if !args.is_empty() {
            let cur = fo
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            fo.insert("arguments".into(), json!(format!("{cur}{args}")));
        }
    }
}

/// 非流式读错误 → 传输掐断哨兵：响应未收到完成事件前，任何读取失败都意味着
/// 聚合结果可能截断（含残缺 tool_calls JSON），不得按成功交付。
fn read_cut_error(e: &std::io::Error) -> (i64, String) {
    (
        crate::api_server::TRANSPORT_CUT_CODE,
        format!("{} {}", crate::api_server::TRANSPORT_CUT_MSG_PREFIX, e),
    )
}

/// 读取完整 SOLO SSE，收集文本/结束原因/用量/错误
fn collect_plain<R: Read + Send>(reader: R) -> PlainCollect {
    let br = BufReader::new(reader);
    let mut st = SseState::new();
    let mut saw_done = false;
    let mut out = PlainCollect {
        content: String::new(),
        reasoning: String::new(),
        finish_reason: "stop".to_string(),
        usage: None,
        error_info: None,
        read_error: None,
        tools: Vec::new(),
    };
    let mut lines = br.lines();
    loop {
        let mut eof = false;
        let line = match lines.next() {
            Some(Ok(l)) => l,
            Some(Err(e)) => {
                // 传输层掐断捕获（聚合侧补齐，口径同流式侧 take_read_error）：
                // 仅 !saw_done 且无业务错误时留存哨兵，交 aggregate/aggregate_text
                // 上抛；其余读错误维持折叠语义（main 保守门控，PR #162 的
                // read_cut_error 助手由 aggregate_anthropic 复用）
                if !saw_done && out.error_info.is_none() {
                    let text = e.to_string();
                    if super::is_transport_cut_text(&text) {
                        out.read_error = Some(text);
                    }
                }
                break;
            }
            None => {
                eof = true;
                String::new()
            }
        };
        let ev = if eof {
            // EOF：排出残留事件（含 flush 未完成的 tool_call 分片），排空后退出
            drain_scan_tail(&mut st, !saw_done)
        } else {
            scan_line(&mut st, &line.trim_end())
        };
        if let Some(ev) = ev {
            match ev.event.as_str() {
                "output" | "thought" => {
                    out.content.push_str(&ev.response);
                    out.reasoning.push_str(&ev.reasoning);
                    // 审查修复（M6）：非流式聚合补 tool_calls 跨事件合并——此前
                    // 仅收集文本，stream=false 客户端拿到空 content 丢工具调用
                    //（与流式 ToolBuf 不对称）；按 index 分段：首见创建条目、
                    // arguments 字符串追加
                    if let Some(arr) = ev.tool_calls.and_then(|tc| tc.as_array().cloned()) {
                        for call in arr {
                            let call = normalize_tool_delta(call);
                            match call.get("index").and_then(Value::as_u64) {
                                Some(i) => {
                                    if let Some(t) = out
                                        .tools
                                        .iter_mut()
                                        .find(|t| t.get("index").and_then(Value::as_u64) == Some(i))
                                    {
                                        merge_tool_slot(t, &call);
                                    } else {
                                        out.tools.push(call);
                                    }
                                }
                                // 无 index 的分片无法跨事件关联，按独立条目保留（与流式透传对称）
                                None => out.tools.push(call),
                            }
                        }
                    }
                }
                "token_usage" => {
                    out.usage = Some(normalize_openai_usage(&ev.usage.unwrap_or(json!({}))));
                }
                "done" | "turn_completion" => {
                    // 审查加固：双完成事件守卫对齐流式侧（首个完成事件生效，
                    // 后到忽略）——否则 done 与 turn_completion、聚合与流式
                    // 对同一上游形态可能产出不同 finish_reason
                    if saw_done {
                        continue;
                    }
                    if !ev.finish_reason.is_empty() {
                        out.finish_reason = ev.finish_reason;
                    }
                    saw_done = true;
                }
                "error" => {
                    // 迟到错误守卫（docker 审查 #2 同族，聚合侧补齐）：done/turn_completion
                    // 已收口后上游迟到的 error 不得改写 error_info——聚合读取同一上游流
                    // 且不 break 于 done（读到 EOF），已完整收集的响应被迟到错误丢弃会
                    // 触发调用方误落账/冷却/换号正常账号
                    if saw_done {
                        continue;
                    }
                    out.error_info = Some((ev.error_code.unwrap_or(0), ev.error_message));
                }
                _ => {}
            }
        } else if eof {
            break;
        }
    }
    // issue #280 回提（非流式聚合出口补齐）：安静 EOF——未收到 done/turn_completion
    // 且无业务错误、无读错误哨兵，但已产出有效 payload（文本/推理/工具）→ 上游
    // 半截截断，finish_reason 标 length 触发客户端续写，不得以缺省 stop 伪装自然
    // 结束；口径同流式出口（stream_convert 系列被掐内容帧收尾标 length）。
    // read_error 哨兵路径（上方留存分支）语义不动且优先于本判定：交
    // aggregate/aggregate_text 上抛换号；零内容安静 EOF 维持 stop，空响应口径
    // 由空完成哨兵兜底
    if !saw_done
        && out.error_info.is_none()
        && out.read_error.is_none()
        && (!out.content.is_empty() || !out.reasoning.is_empty() || !out.tools.is_empty())
    {
        out.finish_reason = "length".to_string();
    }
    out
}

/// 非流式聚合：读取完整 SOLO SSE，聚合为单个 OpenAI chat.completion
pub fn aggregate<R: Read + Send>(
    reader: R,
    chat_id: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<Value>, Option<(i64, String)>) {
    let mut c = collect_plain(reader);
    if let Some((code, msg)) = &c.error_info {
        return (None, Some((*code, msg.clone())));
    }
    // 传输层掐断哨兵上抛（聚合侧补齐，P2-1）：半截内容不得以 finish_reason="stop"
    // 伪装成功，交调用方丢弃换号重试（routes 聚合错误分支 is_transport_cut 预检）
    if let Some(e) = c.read_error {
        return (
            None,
            Some((
                super::TRANSPORT_CUT_CODE,
                format!("{} {e}", super::TRANSPORT_CUT_MSG_PREFIX),
            )),
        );
    }
    // issue #150：别名回改——合并后的 tool_calls.function.name 还原客户端原名
    if let Some(m) = tool_alias {
        for t in c.tools.iter_mut() {
            if let Some(orig) = t
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .and_then(|n| m.get(n))
                .cloned()
            {
                if let Some(slot) = t.get_mut("function").and_then(Value::as_object_mut) {
                    slot.insert("name".into(), Value::String(orig));
                }
            }
        }
    }

    let mut message = json!({
        "role": "assistant",
        "content": c.content,
    });
    if !c.reasoning.is_empty() {
        message["reasoning_content"] = json!(c.reasoning);
    }
    // 审查修复（M6）：非流式聚合补发合并后的 tool_calls（与流式侧对称）
    let has_tools = !c.tools.is_empty();
    if has_tools {
        message["tool_calls"] = json!(c.tools);
    }

    // issue #148：message.tool_calls 非空时 finish_reason 必须为 "tool_calls"——
    // Trae 上游误标 stop 逐字透传会让 stream=false 客户端同样取消工具；
    // 仅升级 stop（collect_plain 缺省值），保留 length/content_filter 等真实语义
    let finish_reason = if has_tools && c.finish_reason == "stop" {
        "tool_calls".to_string()
    } else {
        c.finish_reason
    };

    let mut resp = json!({
        "id": chat_id,
        "object": "chat.completion",
        "created": now_ts(),
        "model": "",
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
    });
    if let Some(u) = c.usage {
        resp["usage"] = u;
    }

    (Some(resp), None)
}

/// 非流式聚合：SOLO SSE → OpenAI legacy text completion（/v1/completions，T9）
pub fn aggregate_text<R: Read + Send>(
    reader: R,
    completion_id: &str,
    model: &str,
) -> (Option<Value>, Option<(i64, String)>) {
    let c = collect_plain(reader);
    if let Some((code, msg)) = &c.error_info {
        return (None, Some((*code, msg.clone())));
    }
    // 传输层掐断哨兵上抛（聚合侧补齐，P2-1）：同 aggregate
    if let Some(e) = c.read_error {
        return (
            None,
            Some((
                super::TRANSPORT_CUT_CODE,
                format!("{} {e}", super::TRANSPORT_CUT_MSG_PREFIX),
            )),
        );
    }

    let mut resp = json!({
        "id": completion_id,
        "object": "text_completion",
        "created": now_ts(),
        "model": model,
        "choices": [{
            "text": c.content,
            "index": 0,
            "logprobs": null,
            "finish_reason": c.finish_reason,
        }],
    });
    if let Some(u) = c.usage {
        resp["usage"] = u;
    }

    (Some(resp), None)
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ==================== Anthropic 协议输出（F-39：+Anthropic 适配） ====================

/// 工具调用缓冲：跨事件合并同名/同序工具的分片参数
#[derive(Default)]
struct ToolBuf {
    id: String,
    name: String,
    args: String,
    /// 上游分片的 index（无 index 时按事件内位置）
    slot: usize,
}

fn anthropic_stop_reason(finish: &str) -> &'static str {
    match finish {
        "length" => "max_tokens",
        // 防御分支（issue #280 审查修复）：解析层已把上游原生 max_tokens 归一为
        // length，此分支兜底未经归一的直接调用源，防截断伪装成 end_turn
        "max_tokens" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        // content_filter 是真实截断语义：映射 refusal（对齐 wb_sse 聚合出口），
        // 静默归 end_turn 会把「内容被过滤」伪装成「自然结束」
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

/// token 数值宽口径解析：整数直收；f64 四舍五入（上游偶发 123.0 形态）；字符串
/// 形态（"123"）解析。审查修复：原 as_i64 窄口径下这两种形态静默归零，可出现
/// 「缓存读 > 总输入」的矛盾账。
/// 负值过滤（审查收尾）：token 数恒非负，负值按缺省处理——对齐 wb_sse::token_number
/// 的 u64 口径（负数/负 f64/负字符串三分支同拒），避免求和被异常负值拉低出矛盾账
fn token_number(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return (n >= 0).then_some(n);
    }
    if let Some(f) = v.as_f64() {
        return f.is_finite().then(|| f.round() as i64).filter(|n| *n >= 0);
    }
    v.as_str()?.trim().parse::<i64>().ok().filter(|n| *n >= 0)
}

fn usage_i64(u: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| u.get(*k).and_then(token_number))
}

/// 归一化 OpenAI usage：WB token_usage 原始字段（cache_read_token 等）→
/// OpenAI 标准（prompt_tokens/completion_tokens + prompt_tokens_details.cached_tokens）。
/// 下游（CPA 等）只认标准字段，直接透传原始事件会导致缓存读恒为 0。
pub(crate) fn normalize_openai_usage(u: &Value) -> Value {
    let prompt = usage_i64(u, &["prompt_tokens", "input_tokens"]).unwrap_or(0);
    let completion = usage_i64(u, &["completion_tokens", "output_tokens"]).unwrap_or(0);
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        // 饱和求和：异常上游的超大值不 panic / 不回绕
        "total_tokens": prompt.saturating_add(completion),
        "prompt_tokens_details": { "cached_tokens": cached_tokens_of(u) },
    })
}

fn anthropic_event(name: &str, data: &Value) -> String {
    format!("event: {}\ndata: {}\n\n", name, data)
}

/// 流式转换：SOLO SSE → Anthropic Messages SSE（/v1/messages）
pub fn stream_convert_anthropic_lines(
    lines: InterruptibleLines,
    sender: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    msg_id: &str,
    model: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    stream_convert_anthropic_src(lines, sender, msg_id, model, tool_alias)
}

/// 事件序列：message_start → content_block_start/delta/stop… → message_delta → message_stop
/// 注：上游 reasoning_content 以未签名 thinking 块投影（thinking_delta 不带 signature）——
/// 签名缺失不构成本网关内的回传污染：请求侧 anthropic_to_openai 本就会丢弃历史中的 thinking 块；
/// Vercel AI SDK 系客户端解析 thinking_delta 不校验签名
// 宏内末次赋值（message_started/text_block_open）在收尾路径后不再读取，属预期行为
#[allow(unused_assignments)]
fn stream_convert_anthropic_src(
    mut src: LineSrc,
    sender: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    msg_id: &str,
    model: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<(i64, String)>, bool, Option<Value>) {
    let mut st = SseState::new();
    let mut message_started = false;
    let mut text_block_open = false;
    let mut thinking_block_open = false;
    let mut block_index: i64 = -1;
    let mut tools: Vec<ToolBuf> = Vec::new();
    let mut usage: Option<Value> = None;
    let mut finish_reason = String::new();
    let mut saw_done = false;
    let mut error_info: Option<(i64, String)> = None;
    // 客户端断连标志：宏内发送失败置位，主循环检测退出（宏也被循环外收尾调用，不能直接 break）
    let mut disconnected = false;

    macro_rules! send {
        ($s:expr) => {
            if sender.blocking_send(Ok(bytes::Bytes::from($s))).is_err() {
                disconnected = true;
            }
        };
    }

    macro_rules! send_event {
        ($name:expr, $data:expr) => {
            send!(anthropic_event($name, &$data));
        };
    }

    macro_rules! start_message {
        () => {
            if !message_started {
                message_started = true;
                send_event!(
                    "message_start",
                    json!({
                        "type": "message_start",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": model,
                            "content": [],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": {
                                "input_tokens": 0,
                                "output_tokens": 0,
                                "cache_read_input_tokens": 0,
                                "cache_creation_input_tokens": 0,
                            },
                        },
                    })
                );
            }
        };
    }

    macro_rules! open_text_block {
        () => {{
            block_index += 1;
            text_block_open = true;
            send_event!(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": block_index,
                    "content_block": { "type": "text", "text": "" },
                })
            );
        }};
    }

    macro_rules! close_text_block {
        () => {
            if text_block_open {
                text_block_open = false;
                send_event!(
                    "content_block_stop",
                    json!({ "type": "content_block_stop", "index": block_index })
                );
            }
        };
    }

    macro_rules! open_thinking_block {
        () => {{
            block_index += 1;
            thinking_block_open = true;
            send_event!(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": block_index,
                    "content_block": { "type": "thinking", "thinking": "" },
                })
            );
        }};
    }

    macro_rules! close_thinking_block {
        () => {
            if thinking_block_open {
                thinking_block_open = false;
                send_event!(
                    "content_block_stop",
                    json!({ "type": "content_block_stop", "index": block_index })
                );
            }
        };
    }

    macro_rules! finish_stream {
        () => {{
            // 审查 P2：纯 tool_calls 流（message_started=false，工具仅缓冲未输出）
            // EOF 收尾时先补 message_start——content_block 必须有 message 前缀，
            // 严格客户端（如 Claude Code）才会接受该序列；幂等（done 分支已先行调用）
            start_message!();
            close_thinking_block!();
            close_text_block!();
            // 工具块：text 之后统一追加（content_block_start + input_json_delta + stop）
            for (i, t) in tools.iter().enumerate() {
                let idx = block_index + 1 + i as i64;
                let id = if t.id.is_empty() {
                    format!("toolu_{}_{}", msg_id, i)
                } else {
                    t.id.clone()
                };
                send_event!(
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": { "type": "tool_use", "id": id, "name": t.name, "input": {} },
                    })
                );
                if !t.args.is_empty() {
                    send_event!(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "input_json_delta", "partial_json": t.args },
                        })
                    );
                }
                send_event!(
                    "content_block_stop",
                    json!({ "type": "content_block_stop", "index": idx })
                );
            }
            let mut out_tokens = None;
            // input_tokens 回填（message_start 时上游 usage 未到达只能置 0）：
            // 收尾时按 Anthropic 口径还原补入 message_delta.usage。语义差异：
            // Anthropic input_tokens = 未缓存基数（完整输入 = input_tokens +
            // cache_read + cache_creation）；OpenAI prompt_tokens = 含缓存命中
            // 总量（cached_tokens 是其子集）。故上游原生 input_tokens 优先直取；
            // 否则取 prompt_tokens 减 cached_tokens 还原未缓存基数，避免把
            // "含缓存总量"错填进"未缓存基数"造成缓存场景系统性高估
            let mut in_tokens = None;
            let mut cached_tokens = 0u64;
            let mut cache_write_tokens = 0u64;
            if let Some(u) = &usage {
                out_tokens = usage_i64(u, &["output_tokens", "completion_tokens"]);
                cached_tokens = cached_tokens_of(u);
                in_tokens = usage_i64(u, &["input_tokens"]).or_else(|| {
                    usage_i64(u, &["prompt_tokens"])
                        .map(|p| p.saturating_sub(cached_tokens.min(i64::MAX as u64) as i64))
                });
                cache_write_tokens = cache_write_tokens_of(u);
            }
            // issue #148：工具回合不得把误标的 stop/空串回落为 end_turn（严格
            // 客户端会取消全部工具调用）。与 wb_sse P1 修复意图一致但规则更
            // 保守——wb_sse 无条件强制 tool_use，此处仅升级 stop/空串，
            // length/content_filter 等真实截断语义保留（→ max_tokens/refusal）
            let stop_src = if !tools.is_empty()
                && (finish_reason.is_empty() || finish_reason == "stop")
            {
                "tool_calls"
            } else {
                finish_reason.as_str()
            };
            let mut message_delta = json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": anthropic_stop_reason(stop_src),
                    "stop_sequence": null,
                },
                "usage": {},
            });
            if let Some(o) = out_tokens {
                message_delta["usage"]["output_tokens"] = json!(o);
            }
            if let Some(i) = in_tokens {
                message_delta["usage"]["input_tokens"] = json!(i);
            }
            if cached_tokens > 0 {
                message_delta["usage"]["cache_read_input_tokens"] = json!(cached_tokens);
            }
            if cache_write_tokens > 0 {
                message_delta["usage"]["cache_creation_input_tokens"] = json!(cache_write_tokens);
            }
            send_event!("message_delta", message_delta);
            send_event!("message_stop", json!({ "type": "message_stop" }));
        }};
    }

    loop {
        // 客户端断连：立即停止读上游，释放连接与账号并发槽
        if disconnected {
            break;
        }
        // 断连 + 上游停滞：带超时取行，停滞期间周期性检查断连（同上两个转换）
        let mut eof = false;
        let line = match src.next_timeout(LINE_POLL) {
            Ok(Some(line)) => line,
            Ok(None) => {
                eof = true;
                String::new()
            }
            Err(()) => {
                if sender.is_closed() {
                    break;
                }
                continue;
            }
        };
        let ev = if eof {
            // EOF：排出残留事件（含 flush 未完成的 tool_call 分片），排空后退出
            drain_scan_tail(&mut st, !saw_done)
        } else {
            scan_line(&mut st, &line.trim_end())
        };
        if let Some(ev) = ev {
            match ev.event.as_str() {
                "output" | "thought" => {
                    // 完成后迟到的增量事件静默忽略（交叉审查修复）：上游乱序/
                    // 双尾巴时 done 后再到的 output 会重开内容块且永不闭合
                    //（事件追加在 message_stop 之后属协议违规）；同 done 分支
                    // 的 saw_done 守卫口径——首帧完成后不再接受任何增量
                    if saw_done {
                        continue;
                    }
                    // thinking 投影：reasoning_content → thinking_delta（文本块
                    // 之前输出，语义对齐 Anthropic thinking→text 块顺序）
                    if !ev.reasoning.is_empty() {
                        start_message!();
                        if !thinking_block_open {
                            close_text_block!();
                            open_thinking_block!();
                        }
                        send_event!(
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": block_index,
                                "delta": { "type": "thinking_delta", "thinking": ev.reasoning },
                            })
                        );
                    }
                    if !ev.response.is_empty() {
                        start_message!();
                        if !text_block_open {
                            close_thinking_block!();
                            open_text_block!();
                        }
                        send_event!(
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": block_index,
                                "delta": { "type": "text_delta", "text": ev.response },
                            })
                        );
                    }
                    if let Some(tc) = &ev.tool_calls {
                        if let Some(arr) = tc.as_array() {
                            for (pos, call) in arr.iter().enumerate() {
                                let mut c = call.clone();
                                if let Some(fc) = c.get("function_call").cloned() {
                                    if let Some(obj) = c.as_object_mut() {
                                        obj.insert("function".into(), fc);
                                        obj.remove("function_call");
                                    }
                                }
                                let fn_obj = c.get("function").and_then(|f| f.as_object()).cloned();
                                let fn_obj = match fn_obj {
                                    Some(mut f) => {
                                        f.remove("namespace");
                                        f.remove("partial_arguments");
                                        f
                                    }
                                    None => continue,
                                };
                                let mut name = fn_obj
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                // issue #150：别名回改——tool_use.name 还原客户端原名
                                rename_tool_back(tool_alias, &mut name);
                                let args = fn_obj
                                    .get("arguments")
                                    .and_then(|a| a.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let id = c
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let idx = c
                                    .get("index")
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as usize)
                                    .unwrap_or(pos);
                                // 找到同 index 的缓冲（或新建）
                                if let Some(existing) = tools.iter_mut().find(|t| t.slot == idx) {
                                    if existing.name.is_empty() {
                                        existing.name = name;
                                    }
                                    if existing.id.is_empty() {
                                        existing.id = id;
                                    }
                                    existing.args.push_str(&args);
                                } else {
                                    tools.push(ToolBuf {
                                        id,
                                        name,
                                        args: args,
                                        slot: idx,
                                    });
                                }
                                // 工具调用出现时先收口文本块与 thinking 块
                                close_thinking_block!();
                                close_text_block!();
                            }
                        }
                    }
                }
                "token_usage" => {
                    usage = Some(json!(ev.usage.clone().unwrap_or(json!({}))));
                }
                "done" | "turn_completion" => {
                    // 上游偶发双完成（sibling 两转换器同款守卫）：二次完成会重发全部
                    // tool_use 块 + message_delta/message_stop，对 Claude Code 等严格
                    // 客户端属协议违规——首帧后静默忽略后续完成事件
                    if saw_done {
                        continue;
                    }
                    // 审查修复（第三轮 Medium）：error→done 序列下真实业务错误优先，
                    // 口径同前两个转换器——error 未流出（message_started=false 且
                    // tools 空）且随后 done 无内容时，done 会以 EMPTY 哨兵覆盖
                    // error_info，此处提前收束保留真实错误；交叉审查回落：内容已流出
                    // 时（error 后上游继续吐内容的罕见序列）不提前 break，回落正常
                    // 收尾发 message_delta/message_stop，防客户端收到截断流
                    if error_info.is_some() && !(message_started || !tools.is_empty()) {
                        break;
                    }
                    if !ev.finish_reason.is_empty() {
                        finish_reason = ev.finish_reason;
                    }
                    if !(message_started || !tools.is_empty()) {
                        // 空完成（影子风控/上游异常）：不发 message_delta/message_stop，
                        // 以哨兵错误上抛调用方换号重试（issue #57）。审查修复
                        // （2026-11-21）：已有流内 error 不得覆盖为空完成哨兵（同上）
                        if error_info.is_none() {
                            error_info = Some((
                                crate::api_server::EMPTY_COMPLETION_CODE,
                                super::EMPTY_COMPLETION_MSG.to_string(),
                            ));
                        }
                        break;
                    }
                    start_message!();
                    finish_stream!();
                    saw_done = true;
                }
                "error" => {
                    // 迟到错误守卫（docker 审查 #2 同族）：done 已收口（message_stop
                    // 已发）后上游再滴出的 error 不得在 message_stop 后向客户端发
                    // 越界 event: error 帧、不得改写 error_info——已完整交付的请求
                    // 被迟到错误记为失败会触发调用方误落账/冷却/解绑正常账号
                    if saw_done {
                        continue;
                    }
                    let code = ev.error_code.unwrap_or(0);
                    error_info = Some((code, ev.error_message.clone()));
                    // 已有内容发出：就地透传错误并结束；否则延迟给调用方决策（可重试）
                    if message_started || !tools.is_empty() {
                        // P2 修复8：先收口打开的 content_block，再发 event:error——
                        // 此前直接 error 且置 saw_done 跳过 finish_stream，未闭合的
                        // content_block 会让严格客户端挂起/报错；不补发 message_stop
                        close_thinking_block!();
                        close_text_block!();
                        // 空 message 兜底（issue #71）：inline 与延迟透传同防线
                        let (err_type, msg) =
                            if super::is_trae_plan_restricted_error(code, &ev.error_message) {
                                (
                                    "permission_error",
                                    super::format_trae_plan_restricted_msg(code, &ev.error_message),
                                )
                            } else {
                                (
                                    "api_error",
                                    stream_msg_or_fallback(&ev.error_message, code).into_owned(),
                                )
                            };
                        send_event!(
                            "error",
                            json!({
                                "type": "error",
                                "error": {
                                    "type": err_type,
                                    "message": msg,
                                },
                            })
                        );
                        saw_done = true;
                    }
                }
                _ => {}
            }
        } else if eof {
            break;
        }
    }

    // 传输层掐断捕获（issue #158 报错A，P2-1）：同 stream_convert_lines
    let read_cut = src
        .take_read_error()
        .filter(|e| super::is_transport_cut_text(&e.to_string()));

    if !saw_done {
        if message_started || !tools.is_empty() {
            // 上游未发 done 即断流：把已收到的内容按正常收尾发出，避免客户端挂起
            // （仅发帧前检查断连；断连时发送失败无副作用）。
            // issue #280：断流收尾内容必为半截，无工具时按 length 标记截断
            //（anthropic_stop_reason → max_tokens），不再伪装自然结束；
            // 有工具时 finish_stream 仍升级 tool_use（issue #148 口径）
            if !disconnected {
                if finish_reason.is_empty() && tools.is_empty() {
                    finish_reason = "length".to_string();
                }
                finish_stream!();
            }
            // 传输掐断：就地收尾后上抛哨兵供 route 层观测（不覆盖流内错误事件）
            if error_info.is_none() {
                if let Some(e) = read_cut {
                    error_info = Some((
                        super::TRANSPORT_CUT_CODE,
                        format!("{}{}", super::TRANSPORT_CUT_MSG_PREFIX, e),
                    ));
                }
            }
        } else if error_info.is_none() {
            if let Some(e) = read_cut {
                // 零内容被掐：传输掐断哨兵（不用 EMPTY——网络掐断不应计入
                // 空完成指纹口径）；交调用方换号重试
                error_info = Some((
                    super::TRANSPORT_CUT_CODE,
                    format!("{}{}", super::TRANSPORT_CUT_MSG_PREFIX, e),
                ));
            } else {
                // 空流：以空完成哨兵上抛（原发一个空的合法 message，issue #57 改为
                // 换号重试，避免客户端收到 "empty provider response"）；判定与客户
                // 端在线解耦——断连也上抛，否则调用方误判成功绑粘性
                error_info = Some((
                    crate::api_server::EMPTY_COMPLETION_CODE,
                    super::EMPTY_COMPLETION_MSG.to_string(),
                ));
            }
        }
    }

    // sent_any 仅统计真实发出过的事件：
    // tools 只是聚合缓冲（input 尚未发送），不能视为已向客户端输出；
    // 但「工具已缓冲 + 中途错误」时 error 分支已就地透传错误事件，
    // 需计入 sent_any，否则调用方会重复下发 error / 误触发重试重放
    let sent_any = message_started || (!tools.is_empty() && error_info.is_some());
    (
        error_info.map(|(code, msg)| (code, msg)),
        sent_any,
        usage,
    )
}

/// 非流式聚合：SOLO SSE → Anthropic message 对象（/v1/messages）
pub fn aggregate_anthropic<R: Read + Send>(
    reader: R,
    msg_id: &str,
    model: &str,
    tool_alias: Option<&ToolAliasReverse>,
) -> (Option<Value>, Option<(i64, String)>) {
    let br = BufReader::new(reader);
    let mut st = SseState::new();
    let mut saw_done = false;
    // 段序聚合：按上游事件原始时序累积 (是否思考段, 文本)，仅合并相邻同类段。
    // 交错思考（thinking→text→thinking→…）场景下块序必须与生成顺序一致，
    // 事后归并（先拼完所有 reasoning 再拼 text）会破坏原始块序
    let mut segments: Vec<(bool, String)> = Vec::new();
    let mut finish_reason = "stop".to_string();
    let mut usage: Option<Value> = None;
    let mut tools: Vec<ToolBuf> = Vec::new();
    let mut error_info: Option<(i64, String)> = None;

    let mut lines = br.lines();
    loop {
        let mut eof = false;
        let line = match lines.next() {
            Some(Ok(l)) => l,
            Some(Err(e)) => {
                // 口径同 collect_plain（is_transport_cut_text 门控，PR #162 补齐
                // main 侧缺口）：完成前断流按传输掐断上抛哨兵（read_cut_error），
                // 不把截断的 Anthropic message 当成功交付；其余读错误维持折叠语义
                if !saw_done && error_info.is_none() {
                    let text = e.to_string();
                    if super::is_transport_cut_text(&text) {
                        error_info = Some(read_cut_error(&e));
                    }
                }
                break;
            }
            None => {
                eof = true;
                String::new()
            }
        };
        let ev = if eof {
            // EOF：排出残留事件（含 flush 未完成的 tool_call 分片），排空后退出
            drain_scan_tail(&mut st, !saw_done)
        } else {
            scan_line(&mut st, &line.trim_end())
        };
        if let Some(ev) = ev {
            match ev.event.as_str() {
                "output" | "thought" => {
                    // thinking 聚合：reasoning_content 以未签名 thinking 块输出
                    //（安全性同流式侧函数注释）；按事件时序追加段，相邻同类合并
                    if !ev.reasoning.is_empty() {
                        match segments.last_mut() {
                            Some((true, buf)) => buf.push_str(&ev.reasoning),
                            _ => segments.push((true, ev.reasoning.clone())),
                        }
                    }
                    if !ev.response.is_empty() {
                        match segments.last_mut() {
                            Some((false, buf)) => buf.push_str(&ev.response),
                            _ => segments.push((false, ev.response.clone())),
                        }
                    }
                    if let Some(tc) = &ev.tool_calls {
                        if let Some(arr) = tc.as_array() {
                            for (pos, call) in arr.iter().enumerate() {
                                let mut c = call.clone();
                                if let Some(fc) = c.get("function_call").cloned() {
                                    if let Some(obj) = c.as_object_mut() {
                                        obj.insert("function".into(), fc);
                                        obj.remove("function_call");
                                    }
                                }
                                let fn_obj = c.get("function").and_then(|f| f.as_object()).cloned();
                                let fn_obj = match fn_obj {
                                    Some(mut f) => {
                                        f.remove("namespace");
                                        f.remove("partial_arguments");
                                        f
                                    }
                                    None => continue,
                                };
                                let mut name = fn_obj
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                // issue #150：别名回改——tool_use.name 还原客户端原名
                                rename_tool_back(tool_alias, &mut name);
                                let args = fn_obj
                                    .get("arguments")
                                    .and_then(|a| a.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let id = c
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let idx = c
                                    .get("index")
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as usize)
                                    .unwrap_or(pos);
                                if let Some(existing) = tools.iter_mut().find(|t| t.slot == idx) {
                                    if existing.name.is_empty() {
                                        existing.name = name;
                                    }
                                    if existing.id.is_empty() {
                                        existing.id = id;
                                    }
                                    existing.args.push_str(&args);
                                } else {
                                    tools.push(ToolBuf {
                                        id,
                                        name,
                                        args,
                                        slot: idx,
                                    });
                                }
                            }
                        }
                    }
                }
                "token_usage" => {
                    usage = Some(json!(ev.usage.unwrap_or(json!({}))));
                }
                "done" | "turn_completion" => {
                    // 审查加固：双完成事件守卫对齐流式侧（首个完成事件生效）
                    if saw_done {
                        continue;
                    }
                    if !ev.finish_reason.is_empty() {
                        finish_reason = ev.finish_reason;
                    }
                    saw_done = true;
                }
                "error" => {
                    // 迟到错误守卫（docker 审查 #2 同族，聚合侧补齐）：done/turn_completion
                    // 已收口后上游迟到的 error 不得改写 error_info——下方 error_info 命中
                    // 即丢弃已完整聚合的 message 返回错误，会触发调用方误落账/冷却/换号
                    if saw_done {
                        continue;
                    }
                    error_info = Some((ev.error_code.unwrap_or(0), ev.error_message));
                }
                _ => {}
            }
        } else if eof {
            break;
        }
    }

    // issue #280 回提（审查修复）：Anthropic 聚合出口的安静 EOF 截断判定——口径同
    // collect_plain / wb_sse::aggregate：未收到 done/turn_completion 且无业务错误、
    // 无读错误哨兵，但已产出有效 payload（文本/推理/工具）→ 上游半截截断，
    // stop_reason 标 max_tokens（经 anthropic_stop_reason 映射）触发客户端续写，
    // 不得以缺省 end_turn 伪装自然结束。业务 error 优先（上方提前 return）；
    // 零内容安静 EOF 维持 end_turn，空响应口径由空完成判定兜底
    if !saw_done
        && error_info.is_none()
        && (!segments.is_empty() || !tools.is_empty())
    {
        finish_reason = "length".to_string();
    }

    if let Some((code, msg)) = &error_info {
        return (None, Some((*code, msg.clone())));
    }

    let mut blocks: Vec<Value> = Vec::new();
    // 按上游原始时序投影 thinking/text 段（tool_use 块沿用既有缓冲设计缀后）
    for (is_thinking, text) in segments {
        if is_thinking {
            blocks.push(json!({ "type": "thinking", "thinking": text }));
        } else {
            blocks.push(json!({ "type": "text", "text": text }));
        }
    }
    for (i, t) in tools.iter().enumerate() {
        let input: Value = serde_json::from_str(t.args.trim()).unwrap_or(json!({}));
        let id = if t.id.is_empty() {
            format!("toolu_{}_{}", msg_id, i)
        } else {
            t.id.clone()
        };
        blocks.push(json!({ "type": "tool_use", "id": id, "name": t.name, "input": input }));
    }

    let mut usage_obj = json!({ "input_tokens": 0, "output_tokens": 0 });
    if let Some(u) = &usage {
        // 口径对齐流式侧 message_delta 回填（交叉审查修复）：input_tokens
        // 优先直取；仅 prompt_tokens 时减 cached_tokens 还原未缓存基数
        //（OpenAI 含缓存总量 → Anthropic 未缓存基数），避免非流式出口在
        // 缓存命中场景与流式出口数字分叉（系统性高估 input_tokens）
        let cached = cached_tokens_of(u);
        let in_tokens = usage_i64(u, &["input_tokens"]).or_else(|| {
            usage_i64(u, &["prompt_tokens"])
                .map(|p| p.saturating_sub(cached.min(i64::MAX as u64) as i64))
        });
        if let Some(v) = in_tokens {
            usage_obj["input_tokens"] = json!(v);
        }
        if let Some(v) = usage_i64(u, &["output_tokens", "completion_tokens"]) {
            usage_obj["output_tokens"] = json!(v);
        }
        // 缓存读：宽口径提取（对齐 wb_sse::cached_tokens_of，正值过滤）
        if cached > 0 {
            usage_obj["cache_read_input_tokens"] = json!(cached);
        }
        // 缓存写 tokens（cache_creation_input_tokens）：写侧口径补齐
        let written = cache_write_tokens_of(u);
        if written > 0 {
            usage_obj["cache_creation_input_tokens"] = json!(written);
        }
    }

    let resp = json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": blocks,
        // issue #148：content 含 tool_use 块时，误标/缺省的 stop 不得回落为
        // end_turn——wb_sse 的 Anthropic 聚合出口（completion_to_anthropic）
        // 对此无条件强制 tool_use，此处仅升级 stop/空串并保留
        // length/content_filter 等真实截断语义（更符合协议语义，测试锁定）
        "stop_reason": anthropic_stop_reason(if !tools.is_empty()
            && (finish_reason.is_empty() || finish_reason == "stop")
        {
            "tool_calls"
        } else {
            finish_reason.as_str()
        }),
        "stop_sequence": null,
        "usage": usage_obj,
    });

    (Some(resp), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 收集转换输出的全部 SSE 事件（空行分段）；tx 在被测函数返回时 drop，
    /// 本测试运行于非 async 上下文，blocking_recv/blocking_send 均合法
    fn collect_events(
        mut rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(chunk) = rx.blocking_recv() {
            let s = String::from_utf8_lossy(&chunk.unwrap()).to_string();
            for part in s.split("\n\n") {
                if !part.is_empty() {
                    out.push(part.to_string());
                }
            }
        }
        out
    }

    /// 去掉 created 时间戳字段（跨秒边界两次调用可能不同），其余内容应一致
    fn without_created(s: &str) -> String {
        const MARKER: &str = "\"created\":";
        let mut res = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(pos) = rest.find(MARKER) {
            res.push_str(&rest[..pos + MARKER.len()]);
            let after = &rest[pos + MARKER.len()..];
            let digit_len = after.chars().take_while(|c| c.is_ascii_digit()).count();
            rest = &after[digit_len..];
        }
        res.push_str(rest);
        res
    }

    // ==================== P2 修复8：Anthropic 流内错误收口 ====================

    #[test]
    fn anthropic_midstream_error_closes_open_block_without_message_stop() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"hello\"}\n\n\
                     event: error\ndata: {\"code\":500,\"message\":\"boom\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, Some((500, "boom".to_string())));
        assert!(sent_any, "已有内容发出时 sent_any 应为 true");
        let events = collect_events(rx);
        let joined = events.join("\n");
        // P2 修复8：error 前必须先 content_block_stop 收口打开的文本块
        let stop_pos = events
            .iter()
            .position(|e| e.starts_with("event: content_block_stop"))
            .expect("应先发 content_block_stop 收口");
        let err_pos = events
            .iter()
            .position(|e| e.starts_with("event: error"))
            .expect("应发 event:error");
        assert!(stop_pos < err_pos, "content_block_stop 必须先于 event:error");
        assert!(joined.contains("event: message_start"));
        assert!(joined.contains("event: content_block_delta"));
        assert!(!joined.contains("message_stop"), "error 收口不重复补发 message_stop");
    }

    #[test]
    fn anthropic_error_before_message_start_is_deferred() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: error\ndata: {\"code\":4001,\"message\":\"model config is empty\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, Some((4001, "model config is empty".to_string())));
        assert!(!sent_any, "流未开始：错误延迟给调用方决策（可重试）");
        assert!(collect_events(rx).is_empty());
    }

    // ==================== thinking 块投影（reasoning_content → thinking_delta）====================

    #[test]
    fn anthropic_stream_reasoning_projects_to_thinking_block_before_text() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"reasoning_content\":\"先想一步\",\"response\":\"答案\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None);
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        // thinking 块：index 0，先于文本块
        assert!(joined.contains("\"content_block\":{\"thinking\":\"\",\"type\":\"thinking\"}"));
        assert!(joined.contains("\"delta\":{\"thinking\":\"先想一步\",\"type\":\"thinking_delta\"}"));
        assert!(joined.contains("\"delta\":{\"text\":\"答案\",\"type\":\"text_delta\"}"));
        let think_start = joined.find("\"type\":\"thinking\"").expect("应有 thinking 块");
        let text_delta = joined.find("\"type\":\"text_delta\"").expect("应有 text_delta");
        assert!(think_start < text_delta, "thinking 块必须先于文本块");
        // 收尾后无未闭合块：thinking_stop 出现在 text_delta 之前
        let think_stop = joined.find("event: content_block_stop").expect("应收口 thinking 块");
        assert!(think_stop < text_delta, "thinking 块必须在文本块开启前收口");
    }

    #[test]
    fn anthropic_stream_tool_call_closes_thinking_block() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"reasoning_content\":\"想想\"}\n\n\
                     event: output\ndata: {\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"name\":\"Bash\",\"arguments\":\"{}\"}}]}\n\n\
                     event: done\ndata: {\"finish_reason\":\"tool_calls\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None);
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        let think_stop = joined.find("event: content_block_stop").expect("thinking 块应收口");
        let tool_start = joined
            .find("\"content_block\":{\"id\":\"call_1\"")
            .or_else(|| joined.find("\"type\": \"tool_use\""))
            .or_else(|| joined.find("tool_use"))
            .expect("应有 tool_use 块");
        assert!(think_stop < tool_start, "thinking 块必须在 tool_use 块前收口");
    }

    #[test]
    fn anthropic_aggregate_reasoning_projects_to_thinking_block() {
        let input = "event: output\ndata: {\"reasoning_content\":\"先想\",\"response\":\"后答\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_1", "m", None);
        assert!(err.is_none());
        let resp = resp.expect("应有聚合响应");
        let blocks = resp["content"].as_array().expect("content 应为数组");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "先想");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "后答");
    }

    #[test]
    fn anthropic_stream_interleaved_reasoning_preserves_block_order() {
        // 交错思考：reasoning/text 交替到达时，块序按上游事件时序展开，
        // 不得把多个 thinking 段归并到一个块或统一提前
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"reasoning_content\":\"想1\",\"response\":\"答1\"}\n\n\
                     event: output\ndata: {\"reasoning_content\":\"想2\"}\n\n\
                     event: output\ndata: {\"response\":\"答2\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None);
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        let pos = |s: &str| joined.find(s).unwrap_or_else(|| panic!("应含 {s}"));
        assert!(pos("\"type\":\"thinking\"") < pos("答1"));
        assert!(pos("答1") < pos("想2"), "第二个 thinking 段必须晚于第一段 text");
        assert!(pos("想2") < pos("答2"), "第二个 text 段必须晚于第二个 thinking 段");
        assert_eq!(joined.matches("event: content_block_start").count(), 4, "应展开为 4 个独立内容块");
    }

    #[test]
    fn anthropic_aggregate_interleaved_reasoning_preserves_block_order() {
        let input = "event: output\ndata: {\"reasoning_content\":\"想1\",\"response\":\"答1\"}\n\n\
                     event: output\ndata: {\"reasoning_content\":\"想2\"}\n\n\
                     event: output\ndata: {\"response\":\"答2\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_1", "m", None);
        assert!(err.is_none());
        let resp = resp.expect("应有聚合响应");
        let blocks = resp["content"].as_array().expect("content 应为数组");
        assert_eq!(blocks.len(), 4, "交错段不得归并");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "想1");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "答1");
        assert_eq!(blocks[2]["type"], "thinking");
        assert_eq!(blocks[2]["thinking"], "想2");
        assert_eq!(blocks[3]["type"], "text");
        assert_eq!(blocks[3]["text"], "答2");
    }

    // ==================== usage input_tokens 口径还原 ====================

    /// 从事件流中取 message_delta 的 usage 对象
    fn message_delta_usage(events: &[String]) -> Value {
        for e in events {
            for line in e.lines() {
                if let Some(rest) = line.strip_prefix("data: ") {
                    if let Ok(v) = serde_json::from_str::<Value>(rest) {
                        if v.get("type").and_then(|t| t.as_str()) == Some("message_delta") {
                            return v["usage"].clone();
                        }
                    }
                }
            }
        }
        panic!("应含 message_delta 事件");
    }

    #[test]
    fn anthropic_stream_usage_input_tokens_subtracts_cached_from_prompt() {
        // OpenAI 口径：prompt_tokens 含缓存命中总量，须减 cached_tokens
        // 还原 Anthropic "未缓存基数"语义
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\n\
                     event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":800}}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (error_info, _, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None);
        let usage = message_delta_usage(&collect_events(rx));
        assert_eq!(usage["input_tokens"], 1000 - 800, "须按未缓存基数还原");
        assert_eq!(usage["output_tokens"], 10);
        assert_eq!(usage["cache_read_input_tokens"], 800);
    }

    #[test]
    fn anthropic_stream_usage_prefers_native_input_tokens_without_subtraction() {
        // 上游原生 input_tokens（已排除缓存）优先直取，不得再做减法
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\n\
                     event: token_usage\ndata: {\"input_tokens\":50,\"output_tokens\":5,\"cache_read_input_tokens\":800}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (error_info, _, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None);
        let usage = message_delta_usage(&collect_events(rx));
        assert_eq!(usage["input_tokens"], 50, "原生 input_tokens 直取，不做减法");
        assert_eq!(usage["cache_read_input_tokens"], 800);
    }

    #[test]
    fn anthropic_aggregate_usage_input_tokens_subtracts_cached_from_prompt() {
        // 非流式聚合出口口径对齐流式侧（交叉审查修复）：prompt_tokens 须减
        // cached_tokens 还原未缓存基数，不得与流式出口数字分叉
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\n\
                     event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":800}}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_1", "m", None);
        assert!(err.is_none());
        let usage = resp.expect("应有聚合响应")["usage"].clone();
        assert_eq!(usage["input_tokens"], 1000 - 800, "非流式同样须按未缓存基数还原");
        assert_eq!(usage["output_tokens"], 10);
        assert_eq!(usage["cache_read_input_tokens"], 800);
    }

    #[test]
    fn anthropic_aggregate_usage_prefers_native_input_tokens() {
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\n\
                     event: token_usage\ndata: {\"input_tokens\":50,\"output_tokens\":5,\"cache_read_input_tokens\":800}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_1", "m", None);
        assert!(err.is_none());
        let usage = resp.expect("应有聚合响应")["usage"].clone();
        assert_eq!(usage["input_tokens"], 50, "原生 input_tokens 直取，不做减法");
        assert_eq!(usage["cache_read_input_tokens"], 800);
    }

    #[test]
    fn anthropic_stream_late_output_after_done_is_ignored() {
        // done 后迟到的 output 事件须静默忽略（交叉审查修复）：重开内容块
        // 会把事件追加在 message_stop 之后（协议违规）且永不闭合
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"答1\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n\
                     event: output\ndata: {\"reasoning_content\":\"迟到思考\"}\n\n\
                     event: output\ndata: {\"response\":\"迟到文本\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None);
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        let stop_pos = joined.find("event: message_stop").expect("应有 message_stop");
        let tail = &joined[stop_pos..];
        assert!(!tail.contains("content_block_start"), "done 后不得再开内容块");
        assert!(!tail.contains("迟到思考"));
        assert!(!tail.contains("迟到文本"));
    }

    /// docker 审查 #2 同族回归：done 收口后迟到的 error 不得在 message_stop 后
    /// 向客户端发越界 event: error 帧、不得改写 error_info——已完整交付的请求
    /// 被迟到错误记为失败会触发调用方误落账/冷却正常账号（守卫应静默忽略）
    #[test]
    fn anthropic_late_error_after_done_is_ignored() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"答\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n\
                     event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert_eq!(error_info, None, "done 后迟到的 error 不得改写终态");
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(joined.contains("event: message_stop"), "正常收口应有 message_stop");
        let stop = joined.find("event: message_stop").unwrap();
        assert!(
            !joined[stop..].contains("event: error"),
            "message_stop 后不得再发越界 error 帧"
        );
        assert!(!joined.contains("迟到错误"), "迟到 error 应被静默忽略");
    }

    /// 同族回归（OpenAI chat 出口）：done 收口（[DONE] 已发）后迟到的 error
    /// 不得再拼第二份 error+[DONE] 帧、不得改写 error_info
    #[test]
    fn openai_late_error_after_done_is_ignored() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"答\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n\
                     event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        assert_eq!(error_info, None, "done 后迟到的 error 不得改写终态");
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        let done = joined.find("data: [DONE]").expect("正常收口应有 [DONE]");
        assert!(
            !joined[done..].contains("迟到错误"),
            "[DONE] 后不得再拼 error 帧"
        );
        assert_eq!(joined.matches("data: [DONE]").count(), 1, "不得重复 [DONE]");
    }

    /// 同族回归（OpenAI legacy text 出口）：同 stream_convert_lines 口径
    #[test]
    fn openai_text_late_error_after_done_is_ignored() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"答\"}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n\
                     event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_text_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            "m",
        );
        assert_eq!(error_info, None, "done 后迟到的 error 不得改写终态");
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        let done = joined.find("data: [DONE]").expect("正常收口应有 [DONE]");
        assert!(
            !joined[done..].contains("迟到错误"),
            "[DONE] 后不得再拼 error 帧"
        );
        assert_eq!(joined.matches("data: [DONE]").count(), 1, "不得重复 [DONE]");
    }

    /// 同族回归（OpenAI legacy text 出口，issue #280）：EOF 断流兜底收尾帧
    /// 标记 length 截断，不伪装自然结束
    #[test]
    fn openai_text_eof_fallback_marks_truncation_with_length() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"partial\"}\n\n";
        let (error_info, sent_any, _) = stream_convert_text_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            "m",
        );
        assert!(error_info.is_none());
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"finish_reason\":\"length\""),
            "text 出口 EOF 兜底应标记 length：{joined}"
        );
        assert!(
            !joined.contains("\"finish_reason\":\"stop\""),
            "不得伪装自然结束：{joined}"
        );
        assert!(joined.ends_with("data: [DONE]"));
    }

    /// 同族回归（OpenAI legacy text 出口，issue #280）：有内容被传输掐断时
    /// 收尾帧标记 length 且上抛哨兵
    #[test]
    fn openai_text_transport_cut_with_content_marks_length_and_raises_sentinel() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = InterruptibleLines::from_reader(CutAfterReader {
            data: b"event: output\ndata: {\"response\":\"partial\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        })
        .expect("首行应正常产出");
        let (error_info, sent_any, _) = stream_convert_text_lines(src, tx, "c1", "m");
        let (code, msg) = error_info.expect("掐断应上抛哨兵");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(msg.starts_with("transport cut:"), "msg 应带前缀: {msg}");
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"finish_reason\":\"length\""),
            "text 出口有内容被掐收尾帧应标记 length：{joined}"
        );
        assert!(joined.contains("partial"), "内容帧应已发出");
        assert!(
            joined.ends_with("data: [DONE]"),
            "有内容被掐应补发 [DONE] 让客户端正常收口"
        );
    }

    /// 聚合侧同族回归（docker 审查 #2 补齐）：done 收口后迟到的 error 不得丢弃
    /// 已完整聚合的 completion——collect_plain 不 break 于 done（读到 EOF），迟到
    /// error 若改写 error_info，aggregate 会丢弃完整响应返回错误，触发调用方误
    /// 落账/冷却/换号正常账号
    #[test]
    fn aggregate_late_error_after_done_is_ignored() {
        let sse = concat!(
            "event: output\ndata: {\"response\":\"答\"}\n",
            "\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n",
            "\n",
            "event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n",
            "\n",
        );
        let (resp, err) = aggregate(sse.as_bytes(), "c1", None);
        assert!(err.is_none(), "done 后迟到的 error 不得改写终态：{err:?}");
        let resp = resp.expect("完整聚合的 completion 应保留");
        assert_eq!(resp["choices"][0]["message"]["content"], "答");
        assert_eq!(resp["choices"][0]["finish_reason"], "stop");
    }

    /// 聚合侧同族回归（Anthropic）：done 收口后迟到的 error 不得丢弃已完整聚合
    /// 的 message（aggregate_anthropic error_info 命中即 return (None, err)）
    #[test]
    fn aggregate_anthropic_late_error_after_done_is_ignored() {
        let sse = concat!(
            "event: output\ndata: {\"response\":\"答\"}\n",
            "\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n",
            "\n",
            "event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n",
            "\n",
        );
        let (resp, err) = aggregate_anthropic(sse.as_bytes(), "msg_t", "glm-5.3", None);
        assert!(err.is_none(), "done 后迟到的 error 不得改写终态：{err:?}");
        let resp = resp.expect("完整聚合的 message 应保留");
        assert_eq!(resp["content"][0]["text"], "答");
    }

    // ==================== 行源等价性：IO 逐行读 vs 内存切分 ====================


    #[test]
    fn lines_entry_io_cursor_and_split_agree() {
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\nevent: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        // IO 逐行读形态（std::io::Cursor::lines，等价真实 reader 场景）
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let cursor_lines =
            std::io::Cursor::new(input).lines().map(|l| l.expect("读行失败"));
        let (e1, s1, _) =
            stream_convert_lines(InterruptibleLines::from_iterator(Box::new(cursor_lines)), tx, "c1", None);
        // 内存切分形态（首字超时包装产物形态）
        let (tx2, rx2) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let lines: InterruptibleLines =
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string)));
        let (e2, s2, _) = stream_convert_lines(lines, tx2, "c1", None);
        assert_eq!(e1, e2);
        assert_eq!(s1, s2);
        let a = collect_events(rx).join("\n");
        let b = collect_events(rx2).join("\n");
        assert_eq!(without_created(&a), without_created(&b));
        assert!(a.contains("\"finish_reason\":\"stop\""));
        assert!(a.ends_with("data: [DONE]"));
    }

    // ==================== issue #280：截断语义保留 ====================

    #[test]
    fn turn_completion_unknown_finish_reason_is_preserved() {
        // 上游原生 "max_tokens" 是 length 的同义截断值：解析层同义归一为
        // length（审查修复——原样透传会在 Anthropic 出口被 end_turn 兜底吞掉
        // 截断语义，且污染 OpenAI 标准词表），且不触发 #148 工具升级；
        // 空值仍归一 stop（缺省字段场景）
        let tool_frame = "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n";
        for done_data in ["{\"finish_reason\":\"max_tokens\"}", "{}"] {
            let input = format!("{tool_frame}event: turn_completion\ndata: {done_data}\n\n");
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
            let (error_info, _, _) = stream_convert_lines(
                InterruptibleLines::from_iterator(Box::new(
                    input
                        .lines()
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                        .into_iter(),
                )),
                tx,
                "c1",
                None,
            );
            assert!(error_info.is_none());
            let joined = collect_events(rx).join("\n");
            if done_data.contains("max_tokens") {
                assert!(
                    joined.contains("\"finish_reason\":\"length\""),
                    "max_tokens 应同义归一为 length（截断语义保留）：{joined}"
                );
                assert!(
                    !joined.contains("\"finish_reason\":\"tool_calls\""),
                    "length 是真实截断语义，不得升级 tool_calls：{joined}"
                );
            } else {
                assert!(
                    joined.contains("\"finish_reason\":\"tool_calls\""),
                    "空值归一 stop 后仍走 #148 工具升级：{joined}"
                );
            }
        }
    }

    #[test]
    fn eof_fallback_marks_truncation_with_length() {
        // 上游未发 done 即 EOF（无工具）：兜底收尾帧按 length 标记截断，
        // 不再伪装自然结束 stop
        let input = "event: output\ndata: {\"response\":\"partial\"}\n\n";
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        assert!(error_info.is_none());
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"finish_reason\":\"length\""),
            "EOF 兜底应标记 length：{joined}"
        );
        assert!(
            !joined.contains("\"finish_reason\":\"stop\""),
            "不得伪装自然结束：{joined}"
        );
        assert!(joined.ends_with("data: [DONE]"));
    }

    #[test]
    fn anthropic_eof_fallback_maps_truncation_to_max_tokens() {
        // Anthropic 出口 EOF 断流：stop_reason 经 length → max_tokens 映射，
        // 客户端可识别截断并触发续写
        let input = "event: output\ndata: {\"response\":\"partial\"}\n\n";
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert!(error_info.is_none());
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"stop_reason\":\"max_tokens\""),
            "断流收尾 stop_reason 应为 max_tokens：{joined}"
        );
        assert!(
            !joined.contains("\"stop_reason\":\"end_turn\""),
            "不得伪装自然结束：{joined}"
        );
    }

    // ==================== 空完成哨兵（issue #57 影子风控）====================

    #[test]
    fn empty_completion_done_without_output_returns_sentinel() {
        // 只有 done 帧零内容：不发收尾帧，以哨兵错误上抛调用方换号重试
        let input = "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        let (code, msg) = error_info.expect("空完成必须返回哨兵错误");
        assert_eq!(code, crate::api_server::EMPTY_COMPLETION_CODE);
        assert!(crate::api_server::is_empty_completion(code, &msg));
        assert!(!sent_any, "零内容不得置 sent_any");
        let joined = collect_events(rx).join("\n");
        assert!(
            !joined.contains("data: [DONE]"),
            "空完成不发收尾帧，客户端不得误认为正常结束"
        );
    }

    #[test]
    fn empty_completion_eof_without_output_returns_sentinel() {
        // 上游直接 EOF（无 done 帧零输出）：EOF 兜底同样命中哨兵
        let input = ": keep-alive\n\n";
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        let (code, _msg) = error_info.expect("EOF 零内容必须返回哨兵错误");
        assert_eq!(code, crate::api_server::EMPTY_COMPLETION_CODE);
        assert!(!sent_any);
        assert!(!collect_events(rx).join("\n").contains("data: [DONE]"));
    }

    // ==================== 传输层掐断哨兵（issue #158 报错A，P2-1） ====================

    /// 传输掐断文案识别矩阵：RST_STREAM 变体与干扰词正反例
    #[test]
    fn is_transport_cut_text_keyword_matrix() {
        let hits = [
            "http2 stream error RST_STREAM",
            "stream error received: RST Stream",
            "connection error: GOAWAY",
            "Connection reset by peer (os error 104)",
            "broken pipe (os error 32)",
            "connection closed before message completed",
            "h2 error: protocol violation",
            // issue #212：Windows 中文 locale 连接重置文案（502 报文与长流掐断同源）
            "远程主机强迫关闭了一个现有的连接。 (os error 10054)",
            "os error 10054",
        ];
        for s in hits {
            assert!(crate::api_server::is_transport_cut_text(s), "应命中: {s}");
        }
        let misses = [
            "",
            "weird os error 42",
            "upstream 500: internal server error",
            "stream completed normally",
            // 干扰反例：相近数字/短语不得命中
            "os error 1005",
            "远程主机主动断开",
        ];
        for s in misses {
            assert!(!crate::api_server::is_transport_cut_text(s), "不应命中: {s}");
        }
    }

    /// 哨兵双口径判定（对齐 is_empty_completion：码相等 || msg 前缀）
    #[test]
    fn is_transport_cut_matches_code_or_prefix() {
        assert!(crate::api_server::is_transport_cut(
            crate::api_server::TRANSPORT_CUT_CODE,
            "anything"
        ));
        assert!(crate::api_server::is_transport_cut(0, "transport cut: http2 ..."));
        assert!(!crate::api_server::is_transport_cut(
            crate::api_server::EMPTY_COMPLETION_CODE,
            crate::api_server::EMPTY_COMPLETION_MSG
        ));
    }

    /// 产出行后抛读错误的 Reader（模拟上游 h2 RST_STREAM 掐断长流）
    struct CutAfterReader {
        data: Vec<u8>,
        pos: usize,
        err: &'static str,
    }
    impl std::io::Read for CutAfterReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.data.len() {
                let n = (self.data.len() - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::Other, self.err))
            }
        }
    }

    #[test]
    fn transport_cut_with_content_keeps_client_frames_but_raises_sentinel() {
        // 有内容被掐：客户端可见行为不变（内容帧 + 补发收尾帧 + [DONE]），
        // 但后端不再静默伪装成功——上抛传输掐断哨兵
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = InterruptibleLines::from_reader(CutAfterReader {
            // Trae SOLO 协议（stream_convert_lines 解析目标格式）
            data: b"event: output\ndata: {\"response\":\"hi\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        })
        .expect("首行应正常产出");
        let (error_info, sent_any, _) = stream_convert_lines(src, tx, "c1", None);
        let (code, msg) = error_info.expect("掐断应上抛哨兵");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(crate::api_server::is_transport_cut(code, &msg));
        assert!(msg.starts_with("transport cut:"), "msg 应带前缀: {msg}");
        assert!(sent_any, "有内容被掐 sent_any 应为 true");
        // 不得误标空完成（网络掐断不进空完成指纹口径）
        assert!(!crate::api_server::is_empty_completion(code, &msg));
        let events = collect_events(rx);
        let joined = events.join("\n");
        assert!(joined.contains("hi"), "内容帧应已发出");
        assert!(
            joined.contains("\"finish_reason\":\"length\""),
            "有内容被掐收尾帧应标记截断 length（issue #280）"
        );
        assert!(
            events.last().map(|e| e.contains("[DONE]")).unwrap_or(false),
            "应发 [DONE]，客户端按正常结束处理"
        );
    }

    #[test]
    fn transport_cut_without_content_raises_sentinel_not_empty_completion() {
        // 零内容被掐：传输掐断哨兵（不用 EMPTY），不发 [DONE]，交调用方换号
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = InterruptibleLines::from_reader(CutAfterReader {
            data: b": keepalive\n\n".to_vec(),
            pos: 0,
            err: "connection reset by peer",
        })
        .expect("首行应正常产出");
        let (error_info, sent_any, _) = stream_convert_lines(src, tx, "c1", None);
        let (code, msg) = error_info.expect("掐断应上抛哨兵");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(crate::api_server::is_transport_cut(code, &msg));
        assert!(!sent_any, "零内容被掐未流出 sent_any 应为 false");
        assert!(
            !crate::api_server::is_empty_completion(code, &msg),
            "网络掐断不得计入空完成指纹口径"
        );
        assert!(!collect_events(rx).join("\n").contains("data: [DONE]"));
    }

    #[test]
    fn non_transport_read_error_keeps_legacy_eof_semantics() {
        // 对照组：非传输特征读错误维持旧行为——零内容折叠为 EOF → 空完成哨兵
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = InterruptibleLines::from_reader(CutAfterReader {
            data: b": keepalive\n\n".to_vec(),
            pos: 0,
            err: "weird os error 42",
        })
        .expect("首行应正常产出");
        let (error_info, sent_any, _) = stream_convert_lines(src, tx, "c1", None);
        let (code, _msg) = error_info.expect("EOF 零内容仍应命中空完成哨兵");
        assert_eq!(code, crate::api_server::EMPTY_COMPLETION_CODE);
        assert!(!sent_any);
        assert!(!collect_events(rx).join("\n").contains("data: [DONE]"));
    }

    #[test]
    fn anthropic_transport_cut_with_content_finishes_and_raises_sentinel() {
        // Anthropic 版有内容被掐：就地收尾（message_stop）+ 上抛哨兵
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        // 输入为 Trae SOLO 上游协议（scan_line 解析 event: output / response 字段）
        let src = InterruptibleLines::from_reader(CutAfterReader {
            data: b"event: output\ndata: {\"response\":\"hi\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        })
        .expect("首行应正常产出");
        let (error_info, sent_any, _) =
            stream_convert_anthropic_lines(src, tx, "msg_t", "m", None);
        let (code, msg) = error_info.expect("掐断应上抛哨兵");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(sent_any, "有内容被掐 sent_any 应为 true");
        assert!(!crate::api_server::is_empty_completion(code, &msg));
        assert!(
            collect_events(rx).join("\n").contains("event: message_stop"),
            "有内容被掐应就地收尾"
        );
    }

    #[test]
    fn anthropic_transport_cut_without_content_raises_sentinel() {
        // Anthropic 版零内容被掐：传输掐断哨兵（不用 EMPTY）
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let src = InterruptibleLines::from_reader(CutAfterReader {
            data: b": keepalive\n\n".to_vec(),
            pos: 0,
            err: "connection reset by peer",
        })
        .expect("首行应正常产出");
        let (error_info, sent_any, _) =
            stream_convert_anthropic_lines(src, tx, "msg_t", "m", None);
        let (code, _msg) = error_info.expect("掐断应上抛哨兵");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(!sent_any, "零内容被掐 sent_any 应为 false");
        assert!(
            !crate::api_server::is_empty_completion(code, _msg.as_str()),
            "网络掐断不得计入空完成指纹口径"
        );
        assert!(!collect_events(rx).join("\n").contains("message_stop"));
    }

    #[test]
    fn normal_done_with_output_not_flagged_empty() {
        // 对照组：有内容时 done 正常收尾，无哨兵且发 [DONE]
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\nevent: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        assert!(error_info.is_none(), "有内容不得触发哨兵");
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(joined.contains("hi"), "output 文本应已转发");
        assert!(joined.ends_with("data: [DONE]"));
    }

    // ==================== 非流式聚合断流（issue #158 同族缺口）====================

    #[test]
    fn nonstream_partial_transport_cut_discards_response() {
        let reader = CutAfterReader {
            data: b"event: output\ndata: {\"response\":\"partial\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        };
        let (resp, err) = aggregate(reader, "c1", None);
        assert!(resp.is_none(), "截断的部分响应必须丢弃，不得当成功交付");
        let (code, msg) = err.expect("断流必须转错误通道");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(crate::api_server::is_transport_cut(code, &msg));
        assert!(
            !crate::api_server::is_empty_completion(code, &msg),
            "传输掐断不得计入空完成指纹口径"
        );
    }

    #[test]
    fn nonstream_zero_content_transport_cut_is_not_empty_completion() {
        let reader = CutAfterReader {
            data: b": keepalive\n\n".to_vec(),
            pos: 0,
            err: "connection reset by peer",
        };
        let (resp, err) = aggregate(reader, "c1", None);
        assert!(resp.is_none());
        let (code, msg) = err.expect("零内容断流也必须上抛哨兵");
        assert!(crate::api_server::is_transport_cut(code, &msg));
        assert!(
            !crate::api_server::is_empty_completion(code, &msg),
            "网络掐断不得误判为影子风控空完成"
        );
    }

    #[test]
    fn nonstream_done_then_read_error_keeps_complete_response() {
        let reader = CutAfterReader {
            data: b"event: output\ndata: {\"response\":\"complete\"}\n\nevent: done\ndata: {\"finish_reason\":\"stop\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        };
        let (resp, err) = aggregate(reader, "c1", None);
        assert!(err.is_none(), "已收到 done 后的连接收尾错误不得推翻完整响应");
        let resp = resp.expect("完整响应应正常返回");
        assert_eq!(resp["choices"][0]["message"]["content"], "complete");
    }

    /// D 修复回归（OpenAI 聚合出口）：done 已收口后上游迟到的 error 不得把
    /// 已完整聚合的响应改判失败丢弃（同三个流式出口 saw_done 守卫口径）
    #[test]
    fn nonstream_late_error_after_done_keeps_complete_response() {
        let input = concat!(
            "event: output\ndata: {\"response\":\"complete\"}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
            "event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n\n",
        );
        let (resp, err) = aggregate(std::io::Cursor::new(input), "c1", None);
        assert!(err.is_none(), "done 后迟到的 error 不得改判完整响应: {err:?}");
        let resp = resp.expect("完整响应应正常返回");
        assert_eq!(resp["choices"][0]["message"]["content"], "complete");
        assert_eq!(resp["choices"][0]["finish_reason"], "stop");
    }

    /// D 修复回归（Anthropic 聚合出口）：同 collect_plain 口径——done 后
    /// 迟到的 error 不得把已完整聚合的 message 改判失败丢弃
    #[test]
    fn aggregate_anthropic_late_error_after_done_keeps_message() {
        let input = concat!(
            "event: output\ndata: {\"response\":\"完整\"}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
            "event: error\ndata: {\"code\":500,\"message\":\"迟到错误\"}\n\n",
        );
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_t", "m", None);
        assert!(err.is_none(), "done 后迟到的 error 不得改判完整 message: {err:?}");
        let resp = resp.expect("完整 message 应正常返回");
        assert_eq!(resp["content"][0]["type"], "text");
        assert_eq!(resp["content"][0]["text"], "完整");
        assert_eq!(resp["stop_reason"], "end_turn");
    }

    #[test]
    fn nonstream_anthropic_partial_transport_cut_discards_message() {
        let reader = CutAfterReader {
            data: b"event: output\ndata: {\"response\":\"partial\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        };
        let (resp, err) = aggregate_anthropic(reader, "msg_1", "m", None);
        assert!(resp.is_none(), "截断的 Anthropic message 必须丢弃");
        let (code, msg) = err.expect("断流必须转错误通道");
        assert!(crate::api_server::is_transport_cut(code, &msg));
        assert!(!crate::api_server::is_empty_completion(code, &msg));
    }

    // ==================== 非流式聚合 tool_calls 合并（审查修复 M6）====================

    #[test]
    fn aggregate_merges_tool_call_fragments_across_events() {
        // 上游 tool_calls 分片下发（首片 id+name+半截 arguments，次片补余下）：
        // 非流式聚合必须按 index 合并为单条目，否则 stream=false 客户端丢工具调用
        let input = concat!(
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]}\n\n",
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"北京\\\"}\"}}]}\n\n",
            "event: done\ndata: {\"finish_reason\":\"tool_calls\"}\n\n",
        );
        let (resp, err) = aggregate(std::io::Cursor::new(input), "c1", None);
        assert!(err.is_none());
        let resp = resp.expect("tool_calls 流必须产出聚合结果");
        let msg = &resp["choices"][0]["message"];
        let tools = msg["tool_calls"].as_array().expect("tool_calls 必须下发");
        assert_eq!(tools.len(), 1, "同 index 分片合并为单条目");
        assert_eq!(tools[0]["id"], "call_1");
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "get_weather");
        assert_eq!(
            tools[0]["function"]["arguments"].as_str().unwrap(),
            "{\"city\":\"北京\"}",
            "arguments 跨事件字符串追加"
        );
        assert_eq!(resp["choices"][0]["finish_reason"], "tool_calls");
    }

    // ==================== issue #148：工具回合 finish_reason 升级 ====================

    #[test]
    fn tool_call_stream_upgrades_stop_finish_reason() {
        // Trae 上游：output 带 tool_calls + done 误标 stop → 收尾帧必须为 tool_calls
        let input = concat!(
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
        );
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        assert!(error_info.is_none());
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"finish_reason\":\"tool_calls\""),
            "工具回合收尾帧必须升级为 tool_calls：{joined}"
        );
        assert!(
            !joined.contains("\"finish_reason\":\"stop\""),
            "不得透传上游误标的 stop：{joined}"
        );
        assert!(joined.ends_with("data: [DONE]"));
    }

    #[test]
    fn tool_call_turn_completion_upgrades_default_stop() {
        // turn_completion 兼容路径：缺省（{}）与显式空串（{"finish_reason":""}）
        // 两种形态均按缺省 stop 处理并升级（空串经词表白名单归一化为 stop）
        let tool_frame = "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n";
        for done_data in ["{}", "{\"finish_reason\":\"\"}"] {
            let input = format!("{tool_frame}event: turn_completion\ndata: {done_data}\n\n");
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
            let (error_info, _, _) = stream_convert_lines(
                // lines() 借用局部 input，先收集为自有 Vec 以满足 'static
                InterruptibleLines::from_iterator(Box::new(
                    input
                        .lines()
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                        .into_iter(),
                )),
                tx,
                "c1",
                None,
            );
            assert!(error_info.is_none());
            let joined = collect_events(rx).join("\n");
            assert!(
                joined.contains("\"finish_reason\":\"tool_calls\""),
                "{done_data}: {joined}"
            );
        }
    }

    #[test]
    fn tool_call_length_finish_reason_is_preserved() {
        // 真实截断语义保留：工具回合 + 上游 length 不得升级为 tool_calls
        let input = concat!(
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n",
            "event: done\ndata: {\"finish_reason\":\"length\"}\n\n",
        );
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, _, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        assert!(error_info.is_none());
        let joined = collect_events(rx).join("\n");
        assert!(joined.contains("\"finish_reason\":\"length\""), "{joined}");
    }

    #[test]
    fn tool_call_eof_fallback_sends_finish_frame() {
        // 上游未发 done 即 EOF：兜底需补发含 finish_reason 的收尾帧，不能只发 [DONE]
        let input = "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n";
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "c1",
            None,
        );
        assert!(error_info.is_none());
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"finish_reason\":\"tool_calls\""),
            "EOF 兜底必须补发 tool_calls 收尾帧：{joined}"
        );
        assert!(joined.ends_with("data: [DONE]"));
    }

    #[test]
    fn aggregate_upgrades_tool_call_finish_reason() {
        // 非流式聚合：tool_calls 非空 + 上游误标 stop → finish_reason 置 tool_calls
        let input = concat!(
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
        );
        let (resp, err) = aggregate(std::io::Cursor::new(input), "c1", None);
        assert!(err.is_none());
        let resp = resp.expect("聚合结果");
        assert_eq!(resp["choices"][0]["finish_reason"], "tool_calls");
        assert!(resp["choices"][0]["message"]["tool_calls"].is_array());
    }

    // ==================== issue #280 回提：非流式聚合安静 EOF 截断判定 ====================

    #[test]
    fn nonstream_quiet_eof_partial_content_marks_length() {
        // 安静 EOF（无 done/无业务错误/无读错误哨兵）但已产出有效 payload →
        // 半截截断标 length 触发客户端续写，不得以缺省 stop 伪装自然结束；
        // 文本/推理/工具三种 payload 形态同口径
        let cases = [
            "event: output\ndata: {\"response\":\"半截\"}\n\n",
            "event: output\ndata: {\"reasoning_content\":\"想一半\"}\n\n",
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n",
        ];
        for input in cases {
            let (resp, err) = aggregate(std::io::Cursor::new(input), "c1", None);
            assert!(err.is_none(), "安静 EOF 无错误不得报错: {err:?}");
            let resp = resp.expect("有 payload 聚合应正常返回");
            assert_eq!(
                resp["choices"][0]["finish_reason"], "length",
                "安静 EOF 有 payload 必须标 length: {resp}"
            );
        }
        // 对照：零内容安静 EOF 维持缺省 stop（空响应口径由空完成哨兵兜底）
        let (resp, err) = aggregate(std::io::Cursor::new(": keepalive\n\n"), "c1", None);
        assert!(err.is_none());
        let resp = resp.expect("零内容安静 EOF 返回空 completion（现状口径）");
        assert_eq!(resp["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn nonstream_normal_done_keeps_upstream_finish_reason() {
        // 对照组：正常收到 done → 上游 finish 透传，不得被安静 EOF 截断判定改写
        for (upstream, expect) in [("stop", "stop"), ("length", "length")] {
            let input = format!(
                "event: output\ndata: {{\"response\":\"完整\"}}\n\nevent: done\ndata: {{\"finish_reason\":\"{upstream}\"}}\n\n"
            );
            let (resp, err) = aggregate(std::io::Cursor::new(input), "c1", None);
            assert!(err.is_none());
            let resp = resp.expect("完整流应正常返回");
            assert_eq!(
                resp["choices"][0]["finish_reason"], expect,
                "正常 done 的上游 finish 必须透传: {resp}"
            );
        }
    }

    #[test]
    fn nonstream_error_paths_override_quiet_eof_length() {
        // error 优先于截断判定：业务 error 上抛；传输掐断（读错误哨兵）同样
        // 优先——半截内容交调用方丢弃换号，不得按 length 成功交付
        let (resp, err) = aggregate(
            std::io::Cursor::new(
                "event: output\ndata: {\"response\":\"部分\"}\n\nevent: error\ndata: {\"code\":7,\"message\":\"boom\"}\n\n",
            ),
            "c1",
            None,
        );
        assert!(resp.is_none(), "业务 error 不得伪装 length 成功响应");
        assert_eq!(err.unwrap(), (7, "boom".to_string()));

        let reader = CutAfterReader {
            data: b"event: output\ndata: {\"response\":\"partial\"}\n\n".to_vec(),
            pos: 0,
            err: "http2 stream error RST_STREAM",
        };
        let (resp, err) = aggregate(reader, "c1", None);
        assert!(resp.is_none(), "读错误哨兵路径不得按 length 成功交付");
        let (code, msg) = err.expect("传输掐断必须上抛哨兵");
        assert_eq!(code, crate::api_server::TRANSPORT_CUT_CODE);
        assert!(crate::api_server::is_transport_cut(code, &msg));
    }

    #[test]
    fn anthropic_tool_stream_forces_tool_use_stop_reason() {
        // Anthropic 出口：工具块 + 上游误标 stop → message_delta.stop_reason 必须 tool_use
        let input = concat!(
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
        );
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let (error_info, sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_t",
            "m",
            None,
        );
        assert!(error_info.is_none());
        assert!(sent_any);
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"stop_reason\":\"tool_use\""),
            "工具回合 stop_reason 必须为 tool_use：{joined}"
        );
        assert!(
            !joined.contains("\"stop_reason\":\"end_turn\""),
            "不得透传 end_turn：{joined}"
        );
    }

    #[test]
    fn aggregate_anthropic_tool_use_stop_reason() {
        // Anthropic 非流式聚合：tool_use 块 + 上游误标 stop → stop_reason 置 tool_use
        let input = concat!(
            "event: output\ndata: {\"response\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
        );
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_t", "m", None);
        assert!(err.is_none());
        let resp = resp.expect("聚合结果");
        assert_eq!(resp["stop_reason"], "tool_use");
        assert!(resp["content"].as_array().expect("blocks").iter().any(|b| b["type"] == "tool_use"));
    }

    // ==================== issue #280 回提（审查修复）：Anthropic 聚合安静 EOF 截断判定 ====================

    #[test]
    fn aggregate_anthropic_quiet_eof_partial_content_marks_max_tokens() {
        // 安静 EOF（无 done/无业务错误）但已产出有效 payload → 半截截断，
        // stop_reason 标 max_tokens 触发客户端续写，不得以缺省 end_turn 伪装自然结束
        let input = "event: output\ndata: {\"response\":\"半截\"}\n\n";
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_t", "m", None);
        assert!(err.is_none(), "安静 EOF 无错误不得报错: {err:?}");
        let resp = resp.expect("有 payload 聚合应正常返回");
        assert_eq!(
            resp["stop_reason"], "max_tokens",
            "安静 EOF 有 payload 必须标 max_tokens: {resp}"
        );
    }

    #[test]
    fn aggregate_anthropic_normal_done_keeps_upstream_stop_reason() {
        // 对照组：正常收到 done → 上游 stop_reason 透传，不得被安静 EOF 判定改写
        let input = concat!(
            "event: output\ndata: {\"response\":\"完整\"}\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
        );
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_t", "m", None);
        assert!(err.is_none());
        let resp = resp.expect("完整流应正常返回");
        assert_eq!(resp["stop_reason"], "end_turn");
    }

    #[test]
    fn aggregate_anthropic_error_overrides_quiet_eof_max_tokens() {
        // error 优先于截断判定：已产出内容后流内错误帧不得产出 max_tokens 伪成功响应
        let input = concat!(
            "event: output\ndata: {\"response\":\"部分\"}\n\n",
            "event: error\ndata: {\"code\":7,\"message\":\"boom\"}\n\n",
        );
        let (resp, err) = aggregate_anthropic(std::io::Cursor::new(input), "msg_t", "m", None);
        assert!(resp.is_none(), "业务 error 不得伪装 max_tokens 成功响应");
        assert_eq!(err.unwrap(), (7, "boom".to_string()));
    }

    #[test]
    fn aggregated_response_empty_detection() {
        // OpenAI chat：content/reasoning/tool_calls/text 全空 → 空
        let empty = serde_json::json!({
            "choices": [{"message": {"content": "", "reasoning_content": ""}, "finish_reason": "stop"}]
        });
        assert!(crate::api_server::aggregated_response_is_empty(&empty));
        // 缺字段同样视为空
        assert!(crate::api_server::aggregated_response_is_empty(&serde_json::json!({"choices": [{}]})));
        // 有内容 → 非空
        let with = serde_json::json!({
            "choices": [{"message": {"content": "hi"}}]
        });
        assert!(!crate::api_server::aggregated_response_is_empty(&with));
        // 仅有 tool_calls → 非空
        let tools = serde_json::json!({
            "choices": [{"message": {"content": "", "tool_calls": [{"id": "t1"}]}}]
        });
        assert!(!crate::api_server::aggregated_response_is_empty(&tools));
        // 仅有 legacy function_call → 非空（防御性：聚合器当前归一为 tool_calls，
        // 此处兜底未来透传形态；issue #57 审查修复）
        let legacy_fn = serde_json::json!({
            "choices": [{"message": {"content": "", "function_call": {"name": "f", "arguments": "{}"}}}]
        });
        assert!(!crate::api_server::aggregated_response_is_empty(&legacy_fn));
        // function_call 显式 null → 视为空
        assert!(crate::api_server::aggregated_response_is_empty(
            &serde_json::json!({"choices": [{"message": {"content": "", "function_call": null}}]})
        ));
        // Anthropic message：顶层 content 块数组为空 → 空
        assert!(crate::api_server::aggregated_response_is_empty(&serde_json::json!({"content": []})));
        // Anthropic 有文本块 → 非空
        let blocks = serde_json::json!({"content": [{"type": "text", "text": "hi"}]});
        assert!(!crate::api_server::aggregated_response_is_empty(&blocks));
    }
    #[test]
    fn normalize_openai_usage_maps_cache_read_token() {
        // WB token_usage 事件（上游字段 cache_read_token）→ OpenAI 标准 usage
        let u = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "cache_read_token": 80,
            "cache_write_token": 5,
        });
        let n = normalize_openai_usage(&u);
        assert_eq!(n["prompt_tokens"], serde_json::json!(100));
        assert_eq!(n["completion_tokens"], serde_json::json!(20));
        assert_eq!(n["total_tokens"], serde_json::json!(120));
        assert_eq!(n["prompt_tokens_details"]["cached_tokens"], serde_json::json!(80));
    }

    #[test]
    fn normalize_openai_usage_defaults_cached_zero_when_absent() {
        let u = serde_json::json!({"input_tokens": 10, "output_tokens": 3});
        let n = normalize_openai_usage(&u);
        assert_eq!(n["prompt_tokens"], serde_json::json!(10));
        assert_eq!(n["prompt_tokens_details"]["cached_tokens"], serde_json::json!(0));
    }

    #[test]
    fn normalize_openai_usage_total_saturates() {
        // 异常上游超大值：总数十饱和，不 panic / 不回绕
        let u = serde_json::json!({"prompt_tokens": i64::MAX, "completion_tokens": 1});
        let n = normalize_openai_usage(&u);
        assert_eq!(n["total_tokens"], serde_json::json!(i64::MAX));
    }

    #[test]
    fn normalize_openai_usage_accepts_f64_and_string_tokens() {
        // 审查修复回归：f64（123.0）与字符串（"20"）形态 token 不得静默归零
        let n = normalize_openai_usage(&serde_json::json!({
            "prompt_tokens": 100.7, "completion_tokens": "20"
        }));
        assert_eq!(n["prompt_tokens"], serde_json::json!(101));
        assert_eq!(n["completion_tokens"], serde_json::json!(20));
        assert_eq!(n["total_tokens"], serde_json::json!(121));
    }

    #[test]
    fn token_number_rejects_negative_values() {
        // 审查收尾回归：token 数恒非负，负值（数字/浮点/字符串三分支）按缺省处理，
        // 对齐 wb_sse::token_number 的 u64 口径
        assert_eq!(usage_i64(&serde_json::json!({"prompt_tokens": -3}), &["prompt_tokens"]), None);
        assert_eq!(usage_i64(&serde_json::json!({"prompt_tokens": -1.5}), &["prompt_tokens"]), None);
        assert_eq!(usage_i64(&serde_json::json!({"prompt_tokens": "-3"}), &["prompt_tokens"]), None);
        // 正值三分支不受影响
        assert_eq!(usage_i64(&serde_json::json!({"prompt_tokens": 5}), &["prompt_tokens"]), Some(5));
        assert_eq!(usage_i64(&serde_json::json!({"prompt_tokens": "5"}), &["prompt_tokens"]), Some(5));
    }

    #[test]
    fn cached_tokens_of_accepts_openai_style_keys() {
        assert_eq!(
            cached_tokens_of(&serde_json::json!({"cached_tokens": 7})),
            7
        );
        assert_eq!(
            cached_tokens_of(&serde_json::json!({"cache_read_tokens": 9})),
            9
        );
        assert_eq!(cached_tokens_of(&serde_json::json!({})), 0);
    }

    #[test]
    fn aggregate_anthropic_emits_cache_read_and_creation() {
        // SOLO token_usage 事件 → Anthropic usage：缓存读（宽口径正值）+ 缓存写透传
        // （issue #94：Trae 池 Anthropic 出口需与 WB 管线同口径输出读/写两侧）
        let sse = concat!(
            "event: output\n",
            "data: {\"response\": \"hi\"}\n",
            "\n",
            "event: token_usage\n",
            "data: {\"prompt_tokens\": 100, \"output_tokens\": 20, ",
            "\"cache_read_input_tokens\": 0, \"cache_read_token\": 80, ",
            "\"cache_creation_input_tokens\": 5}\n",
            "\n",
            "event: done\n",
            "data: {\"finish_reason\": \"stop\"}\n",
            "\n",
        );
        let (resp, err) = aggregate_anthropic(sse.as_bytes(), "msg_test", "glm-5.3", None);
        assert!(err.is_none());
        let resp = resp.expect("message");
        let usage = &resp["usage"];
        // 口径对齐流式侧（交叉审查修复）：prompt_tokens=100 含 cached=80，
        // 未缓存基数 = 100 - 80 = 20（input_tokens 与 cache_read 之和才是完整输入）
        assert_eq!(usage["input_tokens"], serde_json::json!(20));
        assert_eq!(usage["output_tokens"], serde_json::json!(20));
        // 0 值别名（cache_read_input_tokens=0）不遮蔽有效别名（cache_read_token=80）
        assert_eq!(usage["cache_read_input_tokens"], serde_json::json!(80));
        assert_eq!(usage["cache_creation_input_tokens"], serde_json::json!(5));
    }

    #[test]
    fn aggregate_anthropic_prompt_tokens_without_cache_untouched() {
        // 无缓存字段：prompt_tokens 原样透传为 input_tokens（不减法）
        let sse = concat!(
            "event: output\n",
            "data: {\"response\": \"hi\"}\n",
            "\n",
            "event: token_usage\n",
            "data: {\"prompt_tokens\": 50, \"output_tokens\": 10}\n",
            "\n",
            "event: done\n",
            "data: {\"finish_reason\": \"stop\"}\n",
            "\n",
        );
        let (resp, err) = aggregate_anthropic(sse.as_bytes(), "msg_test", "glm-5.3", None);
        assert!(err.is_none());
        let resp = resp.expect("message");
        assert_eq!(resp["usage"]["input_tokens"], serde_json::json!(50));
    }

    /// 原生 input_tokens 优先：上游已给 Anthropic 口径 input_tokens 时不与缓存
    /// 字段做减法（main bfa0bc2 同名测试移植，覆盖 native-first 的 or_else 短路）
    #[test]
    fn aggregate_anthropic_prefers_native_input_tokens() {
        let sse = concat!(
            "event: output\n",
            "data: {\"response\": \"hi\"}\n",
            "\n",
            "event: token_usage\n",
            "data: {\"input_tokens\": 50, \"prompt_tokens\": 100, \"cache_read_input_tokens\": 80, \"output_tokens\": 10}\n",
            "\n",
            "event: done\n",
            "data: {\"finish_reason\": \"stop\"}\n",
            "\n",
        );
        let (resp, err) = aggregate_anthropic(sse.as_bytes(), "msg_test", "glm-5.3", None);
        assert!(err.is_none());
        let resp = resp.expect("message");
        assert_eq!(resp["usage"]["input_tokens"], serde_json::json!(50));
    }

    /// Anthropic 流式出口透出缓存读/写 tokens（token_usage 的 usage 即 data 本体）
    #[test]
    fn anthropic_delta_emits_cache_read_and_creation_tokens() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let input = "event: output\ndata: {\"response\":\"hi\"}\n\n\
                     event: token_usage\ndata: {\"input_tokens\":10,\"output_tokens\":3,\"cache_read_input_tokens\":7,\"cache_creation_input_tokens\":2}\n\n\
                     event: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
        let (error_info, _sent_any, _) = stream_convert_anthropic_lines(
            InterruptibleLines::from_iterator(Box::new(input.lines().map(str::to_string))),
            tx,
            "msg_cache",
            "m",
            None,
        );
        assert!(error_info.is_none());
        let joined = collect_events(rx).join("\n");
        assert!(
            joined.contains("\"cache_read_input_tokens\":7"),
            "message_delta 需透出缓存读: {joined}"
        );
        assert!(
            joined.contains("\"cache_creation_input_tokens\":2"),
            "message_delta 需透出缓存写: {joined}"
        );
    }

    // ==================== 工具名别名响应侧回改（issue #150）====================

    const ALIAS_TOOL_SSE: &str = "event: output\ndata: {\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function_call\":{\"name\":\"ask_user\",\"arguments\":\"{\\\"q\\\":\\\"1\\\"}\"}}]}\n\nevent: done\ndata: {\"finish_reason\":\"stop\"}\n\n";

    fn alias_reverse() -> std::collections::HashMap<String, String> {
        let mut m = std::collections::HashMap::new();
        m.insert("ask_user".to_string(), "ask_user_question".to_string());
        m
    }

    /// OpenAI 流式：delta.tool_calls.function.name 把上游所见别名回改为客户端
    /// 原名（请求侧改写 + 响应侧回改，协议对客户端透明）
    #[test]
    fn tool_alias_reverse_applied_on_openai_stream() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let lines: InterruptibleLines =
            InterruptibleLines::from_iterator(Box::new(ALIAS_TOOL_SSE.lines().map(str::to_string)));
        let (e, s, _) = stream_convert_lines(lines, tx, "c1", Some(&alias_reverse()));
        assert_eq!(e, None);
        assert!(s);
        let joined = collect_events(rx).join("\n");
        assert!(joined.contains("ask_user_question"), "{joined}");
        assert!(
            !joined.contains("\"ask_user\""),
            "别名不得残留（原名为其前缀，须带引号精确断言）: {joined}"
        );
        // 收尾帧 finish_reason 应为 tool_calls（issue #148 语义）
        assert!(joined.contains("\"finish_reason\":\"tool_calls\""), "{joined}");
    }

    /// OpenAI 非流式聚合：合并后 tool_calls.function.name 回改原名
    #[test]
    fn tool_alias_reverse_applied_on_aggregate() {
        let (v, err) = aggregate(std::io::Cursor::new(ALIAS_TOOL_SSE), "c1", Some(&alias_reverse()));
        assert!(err.is_none());
        let v = v.expect("聚合应产出消息");
        assert_eq!(
            v["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            serde_json::json!("ask_user_question")
        );
    }

    /// Anthropic 流式：tool_use.name 回改原名
    #[test]
    fn tool_alias_reverse_applied_on_anthropic_stream() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let lines: InterruptibleLines =
            InterruptibleLines::from_iterator(Box::new(ALIAS_TOOL_SSE.lines().map(str::to_string)));
        let (e, s, _) = stream_convert_anthropic_lines(lines, tx, "msg_t", "m", Some(&alias_reverse()));
        assert_eq!(e, None);
        assert!(s);
        let joined = collect_events(rx).join("\n");
        assert!(joined.contains("\"type\":\"tool_use\""), "{joined}");
        assert!(joined.contains("ask_user_question"), "{joined}");
        assert!(!joined.contains("\"ask_user\""), "别名不得残留: {joined}");
    }
}

#[cfg(test)]
mod agent_v3_tool_call_tests {
    use super::*;

    /// 把 SSE 文本逐行喂入 scan_line，收集全部产出事件
    /// （EOF 时 drain 尾部——与转换器消费节奏一致）
    fn scan_all(input: &str) -> Vec<SoloEvent> {
        let mut st = SseState::new();
        let mut out = Vec::new();
        for line in input.lines() {
            while let Some(ev) = scan_line(&mut st, line.trim_end()) {
                out.push(ev);
            }
        }
        while let Some(ev) = drain_scan_tail(&mut st, true) {
            out.push(ev);
        }
        out
    }

    /// 全链路 stream_convert_lines 跑 SSE 文本，返回 (事件拼接文本, error_info, sent_any)
    fn convert_all(input: &str) -> (String, Option<(i64, String)>, bool) {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let owned: Vec<String> = input.lines().map(|l| l.to_string()).collect();
        let lines: InterruptibleLines =
            InterruptibleLines::from_iterator(Box::new(owned.into_iter()));
        let (e, s, _) = stream_convert_lines(lines, tx, "chatcmpl-t", None);
        let mut joined = String::new();
        for chunk in collect_rx(rx) {
            joined.push_str(&chunk);
            joined.push('\n');
        }
        (joined, e, s)
    }

    /// 收空 channel（collect_events 的模块内复刻）
    fn collect_rx(
        mut rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(chunk) = rx.blocking_recv() {
            out.push(String::from_utf8_lossy(&chunk.unwrap()).to_string());
        }
        out
    }

    /// issue #277 + PR #303：cloud_agent tool_call 事件归一（scan_line 累积 +
    /// 事件边界 flush）——lite 直露形态（mcp__local__ 剥离）与 solo_agent
    /// run_mcp 解包形态（args 对象/JSON 字符串两种）；index 按事件序递增；
    /// 畸形事件（无工具名）不产出
    #[test]
    fn t01_tool_call_normalization() {
        let sse = concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_x\",\"tool_name\":\"mcp__local__get_weather\",\"arguments\":\"{\\\"city\\\":\\\"Beijing\\\"}\",\"require_local_execution\":true}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_y\",\"tool_name\":\"run_mcp\",\"arguments\":\"{\\\"args\\\":{\\\"city\\\":\\\"Beijing\\\"},\\\"server_name\\\":\\\"local\\\",\\\"tool_name\\\":\\\"get_weather\\\"}\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_z\",\"tool_name\":\"run_mcp\",\"arguments\":\"{\\\"args\\\":\\\"{\\\\\\\"q\\\\\\\":1}\\\",\\\"tool_name\\\":\\\"search\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {\"task_completion\":false}\n",
            "\n",
        );
        let events = scan_all(sse);
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 3, "三条 tool_call 事件应产出 3 条调用: {calls:?}");
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[0]["id"], "call_x");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(calls[0]["function"]["arguments"], r#"{"city":"Beijing"}"#);
        // run_mcp 解包（args 对象形态）
        assert_eq!(calls[1]["index"], 1);
        assert_eq!(calls[1]["function"]["name"], "get_weather");
        assert_eq!(calls[1]["function"]["arguments"], r#"{"city":"Beijing"}"#);
        // run_mcp 解包（args JSON 字符串形态，原文即参数文本）
        assert_eq!(calls[2]["function"]["name"], "search");
        assert_eq!(calls[2]["function"]["arguments"], r#"{"q":1}"#);
        // 畸形（无工具名）→ 无 tool_calls 产出
        let malformed = scan_all("event: tool_call\ndata: {\"toolcall_id\":\"c\"}\n\n");
        assert!(malformed.iter().all(|e| e.tool_calls.is_none()));
    }

    /// PR #303 移植：cloud_agent 长参数 tool_call——上游把 arguments 拆成多条
    /// 字段级 JSON 片段（同字段字符串续写），需按 toolcall_id 累积合并后下发
    /// 合法 JSON，不能再把每个片段当独立 tool_call（此前 DSH 报 arguments 非 JSON）
    #[test]
    fn t03_fragmented_tool_call_arguments_are_merged() {
        let (joined, e, s) = convert_all(concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_f1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"description\\\":\\\"Inspect session log\\\"}\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_f1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"description\\\":\\\" for interruptions\\\",\\\"query\\\":\\\"You are\\\"}\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_f1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\" working now\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {\"task_completion\":false}\n",
            "\n",
        ));
        assert_eq!(e, None);
        assert!(s);
        let mut found = 0usize;
        for line in joined.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(tc) = v["choices"][0]["delta"].get("tool_calls") {
                let arr = tc.as_array().unwrap();
                assert_eq!(arr.len(), 1, "片段不得拆成多条 tool_calls: {joined}");
                let args = arr[0]["function"]["arguments"].as_str().unwrap();
                let parsed: Value =
                    serde_json::from_str(args).expect("合并后 arguments 必须合法 JSON");
                assert_eq!(parsed["description"], "Inspect session log for interruptions");
                assert_eq!(parsed["query"], "You are working now");
                found += 1;
            }
        }
        assert_eq!(found, 1, "同 id 分片应合并为一次 tool_calls 下发: {joined}");
        assert!(joined.contains("\"finish_reason\":\"tool_calls\""), "{joined}");
    }

    /// PR #303 移植：toolcall_id 缺失时回退读 id 字段，分片仍能合并
    #[test]
    fn t04_tool_call_id_field_fallback() {
        let events = scan_all(concat!(
            "event: tool_call\n",
            "data: {\"id\":\"call_i\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"You are\\\"}\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"id\":\"call_i\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\" here\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {}\n",
            "\n",
        ));
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "同 id 分片合并为一条: {calls:?}");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap())
            .expect("arguments 合法 JSON");
        assert_eq!(args["query"], "You are here");
    }

    /// 本地 EOF flush 优化（PR #303 未覆盖）：上游在 tool_call 分片后直接断流
    /// （无 done/turn_completion 收尾帧）时，EOF drain 把已合并的工具调用排出，
    /// 不静默丢失整段调用
    #[test]
    fn t05_eof_flushes_pending_tool_calls() {
        let sse = concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_e1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"half\\\"}\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_e1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\" stream\\\"}\"}\n",
            "\n",
        );
        // 不经 turn_completion 收尾：EOF drain 兜底
        let events = scan_all(sse);
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "EOF 应 flush 残留分片: {calls:?}");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap())
            .expect("arguments 合法 JSON");
        assert_eq!(args["query"], "half stream");
    }

    /// 错误事件优先：error 到达时丢弃未完成的 tool_call 分片，仅下发错误
    #[test]
    fn t06_error_discards_pending_fragments() {
        let sse = concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_r1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"pending\\\"}\"}\n",
            "\n",
            "event: error\n",
            "data: {\"code\":\"8000001\",\"message\":\"render failed\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {}\n",
            "\n",
        );
        let events = scan_all(sse);
        assert!(events.iter().all(|e| e.tool_calls.is_none()), "分片应被丢弃");
        let err = events.iter().find(|e| e.event == "error").expect("error 事件");
        assert_eq!(err.error_code, Some(8000001));
    }

    /// 审查修复回归：scan_line 传出行不得因排队事件丢失——tool_call 分片后
    /// 紧跟 done 时，flush 先产出、done 行必须完整处理（finish_reason 保留）
    #[test]
    fn t07_queued_flush_does_not_drop_following_lines() {
        let sse = concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_q1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"x\\\"}\"}\n",
            "\n",
            "event: done\n",
            "data: {\"finish_reason\":\"stop\"}\n",
            "\n",
        );
        let events = scan_all(sse);
        let done = events
            .iter()
            .find(|e| e.event == "done")
            .expect("done 事件行不得丢失");
        assert_eq!(done.finish_reason, "stop", "done 行丢失则 finish_reason 丢失");
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1);
    }

    /// EOF flush 与流式收尾联动（全链路）：分片后无收尾帧直接断流，flush 的
    /// 工具调用按 issue #148 语义补 finish_reason=tool_calls 收尾帧 + [DONE]
    #[test]
    fn t08_eof_flush_emits_tool_calls_finish_frame() {
        let (joined, e, s) = convert_all(concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_e2\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"tail\\\"}\"}\n",
            "\n",
        ));
        assert_eq!(e, None);
        assert!(s);
        assert!(joined.contains("\"name\":\"Task\""), "{joined}");
        assert!(joined.contains("\"finish_reason\":\"tool_calls\""), "{joined}");
        assert!(joined.contains("data: [DONE]"), "{joined}");
    }

    /// PR #302 移植：error 事件 code 兼容——数字字符串 code 与 {"error":{...}}
    /// 包装形态均可解析；顶层 code 优先于 error 包装（不回改既有行为）
    #[test]
    fn t02_error_event_code_compat() {
        // 数字字符串 code
        let ev = parse_solo_line("error", r#"{"code":"8000001","message":"template missing"}"#)
            .unwrap();
        assert_eq!(ev.error_code, Some(8000001));
        assert_eq!(ev.error_message, "template missing");
        // {"error":{...}} 包装
        let ev2 = parse_solo_line(
            "error",
            r#"{"error":{"code":5100000,"message":"unsupported agent"}}"#,
        )
        .unwrap();
        assert_eq!(ev2.error_code, Some(5100000));
        assert_eq!(ev2.error_message, "unsupported agent");
        // 包装 + 字符串 code 组合
        let ev3 = parse_solo_line("error", r#"{"error":{"code":"401","message":"unauthorized"}}"#)
            .unwrap();
        assert_eq!(ev3.error_code, Some(401));
        // 顶层 code 存在时不回落 error 包装（顶层优先）
        let ev4 = parse_solo_line(
            "error",
            r#"{"code":429,"error":{"code":1,"message":"inner"}}"#,
        )
        .unwrap();
        assert_eq!(ev4.error_code, Some(429));
        // 顶层优先：message 也取顶层（无则空串），不混用包装层字段
        assert_eq!(ev4.error_message, "");
        // 非 code 字段形态维持原状（None）
        let ev5 = parse_solo_line("error", r#"{"message":"no code here"}"#).unwrap();
        assert_eq!(ev5.error_code, None);
        assert_eq!(ev5.error_message, "no code here");
    }

    /// 审查修复：同 id 参数片段与 output 文本事件交错下发——不在任意事件
    /// 边界提前 flush，收尾边界统一合并，仍只产一条调用、arguments 合法
    #[test]
    fn t09_interleaved_fragments_not_split_by_event_boundary() {
        let (joined, e, s) = convert_all(concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_i1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"part one\\\"}\"}\n",
            "\n",
            "event: output\n",
            "data: {\"text\":\"hello\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_i1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\" part two\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {\"task_completion\":false}\n",
            "\n",
        ));
        assert_eq!(e, None);
        assert!(s);
        let mut found = 0usize;
        for line in joined.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(tc) = v["choices"][0]["delta"].get("tool_calls") {
                let arr = tc.as_array().unwrap();
                assert_eq!(arr.len(), 1, "交错事件不得拆裂同 id 调用: {joined}");
                let args: Value = serde_json::from_str(arr[0]["function"]["arguments"].as_str().unwrap())
                    .expect("合并后 arguments 必须合法 JSON");
                assert_eq!(args["query"], "part one part two");
                found += 1;
            }
        }
        assert_eq!(found, 1, "同 id 分片应合并为一次 tool_calls 下发: {joined}");
    }

    /// A 修复回归（Medium）：收尾边界（done/turn_completion）处理完成后置位
    /// done_seen——序列「片段→done（[DONE] 已发）→片段→turn_completion」中，
    /// [DONE] 后迟到的同 id 参数片段直接丢弃（SSE 语义：迟到 delta 不得在
    /// 收尾后追加，也不再跨 flush 续传重发完整 JSON 对象），第二个收尾边界
    /// flush 自然空转，只产出首条调用
    #[test]
    fn t10_late_fragment_after_done_boundary_is_dropped() {
        let events = scan_all(concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_c1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"first\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {\"task_completion\":false}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_c1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\" second\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {\"task_completion\":false}\n",
            "\n",
        ));
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "迟到片段应被丢弃，只产出首条调用: {calls:?}");
        assert_eq!(calls[0]["index"], 0);
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap())
            .expect("arguments 合法 JSON");
        assert_eq!(args["query"], "first", "迟到片段 ' second' 不得拼入参数");
    }

    /// B 修复回归：EOF drain 必须先排空滞留在 queued_lines 的传入行再弹
    /// 排队事件/flush pending——滞留行可构成完整 error/token_usage 事件，
    /// 静默丢弃最坏把 error 按成功收尾
    #[test]
    fn t11_drain_flushes_queued_lines_into_events() {
        let mut st = SseState::new();
        // 模拟 queued_events 弹出返回期间传入行被滞留的现场：error 事件
        // 三行整体滞留 queued_lines，随后 EOF
        for l in [
            "event: error",
            "data: {\"code\":7,\"message\":\"late boom\"}",
            "",
        ] {
            st.queued_lines.push_back(l.to_string());
        }
        let ev = drain_scan_tail(&mut st, false).expect("滞留的完整 error 事件应被 drain 排出");
        assert_eq!(ev.event, "error");
        assert_eq!(ev.error_code, Some(7));
        assert_eq!(ev.error_message, "late boom");
        // 排空后继续 drain 不再产出（无残留行、无 pending 分片）
        assert!(drain_scan_tail(&mut st, true).is_none());
    }

    /// C 修复回归：used_raw 且 raw 累积后可整体解析为对象时，不得整段丢弃
    /// 此前按对象形态合并累积的 p.args——raw 解析结果与 args 再合并
    /// （raw 优先、args 补充），混合形态不丢参数
    #[test]
    fn t12_raw_object_parse_keeps_accumulated_args() {
        let events = scan_all(concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_m1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"city\\\":\\\"Beijing\\\"}\"}\n",
            "\n",
            // 半截片段：非完整 JSON → 改走原文续写（used_raw 置位）
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_m1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"hal\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_m1\",\"tool_name\":\"Task\",\"arguments\":\"f\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {}\n",
            "\n",
        ));
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "同 id 分片合并为一条: {calls:?}");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap())
            .expect("arguments 合法 JSON");
        assert_eq!(
            args["city"], "Beijing",
            "对象形态累积的 args 不得被 raw 整段丢弃"
        );
        assert_eq!(args["query"], "half", "raw 续写片段完整解析后并入");
    }

    /// 审查 Medium 修复回归：raw 整体解析为对象且与 args 同键冲突时，以 raw
    /// 对象为准、args 仅补缺失键——不得走字符串拼接产出损坏参数（旧实现
    /// merge_tool_arg_patch 对同键字符串 push_str，产出 `parfull`）
    #[test]
    fn t13_raw_object_same_key_conflict_overrides_not_concatenates() {
        let events = scan_all(concat!(
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_n1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"city\\\":\\\"Beijing\\\",\\\"query\\\":\\\"par\\\"}\"}\n",
            "\n",
            // 半截片段：非完整 JSON → 改走原文续写（used_raw 置位）
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_n1\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"query\\\":\\\"ful\"}\n",
            "\n",
            "event: tool_call\n",
            "data: {\"toolcall_id\":\"call_n1\",\"tool_name\":\"Task\",\"arguments\":\"l\\\"}\"}\n",
            "\n",
            "event: turn_completion\n",
            "data: {}\n",
            "\n",
        ));
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|e| e.tool_calls.as_ref().and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "同 id 分片合并为一条: {calls:?}");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap())
            .expect("arguments 合法 JSON");
        assert_eq!(args["city"], "Beijing", "args 独有键保留");
        assert_eq!(
            args["query"], "full",
            "同键冲突由 raw 覆盖，不得拼接为 parfull"
        );
    }

    /// T9 观测性修复：`parse_solo_line` 的 error 事件在 `message` 缺失、非字符串或空串时
    /// 回退读取 `msg` 字段（同时保留 `message` 优先与 `{"error":{...}}` 包装形态）
    #[test]
    fn t15_error_event_msg_fallback() {
        // 1. 仅携带 msg（无 message）
        let ev1 = parse_solo_line("error", r#"{"code":1005,"msg":"model not in plan"}"#).unwrap();
        assert_eq!(ev1.error_code, Some(1005));
        assert_eq!(ev1.error_message, "model not in plan");

        // 2. message 非字符串（null / 数字）→ 回退 msg
        let ev2 = parse_solo_line(
            "error",
            r#"{"code":1005,"message":null,"msg":"plan limit exceeded"}"#,
        )
        .unwrap();
        assert_eq!(ev2.error_message, "plan limit exceeded");
        let ev3 = parse_solo_line("error", r#"{"code":1005,"message":123,"msg":"from msg"}"#)
            .unwrap();
        assert_eq!(ev3.error_message, "from msg");

        // 3. message 为空串或纯空白但 msg 非空 → 回退 msg
        let ev4 = parse_solo_line("error", r#"{"code":1005,"message":"","msg":"real detail"}"#)
            .unwrap();
        assert_eq!(ev4.error_message, "real detail");
        let ev4_ws = parse_solo_line(
            "error",
            r#"{"code":1005,"message":"  \t ","msg":"plan limit exceeded"}"#,
        )
        .unwrap();
        assert_eq!(ev4_ws.error_message, "plan limit exceeded");

        // 4. message 非空时优先于 msg
        let ev5 = parse_solo_line(
            "error",
            r#"{"code":1005,"message":"primary message","msg":"secondary msg"}"#,
        )
        .unwrap();
        assert_eq!(ev5.error_message, "primary message");

        // 5. {"error":{...}} 包装形态同样支持 msg 回退
        let ev6 = parse_solo_line(
            "error",
            r#"{"error":{"code":1005,"msg":"wrapped msg"}}"#,
        )
        .unwrap();
        assert_eq!(ev6.error_code, Some(1005));
        assert_eq!(ev6.error_message, "wrapped msg");

        // 6. 两者均缺失时仍为空串
        let ev7 = parse_solo_line("error", r#"{"code":1005}"#).unwrap();
        assert_eq!(ev7.error_code, Some(1005));
        assert_eq!(ev7.error_message, "");
    }

    /// T9：流式中途（已输出部分内容后）命中裸 1005 时，OpenAI / OpenAiText / Anthropic
    /// 三条内联错误分支按 plan_limit_exceeded（而非 api_error）格式化
    #[test]
    fn t16_inline_plan_restricted_error_frame_format() {
        let plan_sse = concat!(
            "event: output\n",
            "data: {\"response\":\"partial\"}\n",
            "\n",
            "event: error\n",
            "data: {\"code\":1005,\"message\":\"\"}\n",
            "\n",
        );

        // 1. OpenAI chat completions
        let (joined, err, sent) = convert_all(plan_sse);
        assert!(sent);
        assert_eq!(err, Some((1005, String::new())));
        let err_frame = joined
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v.get("error").is_some())
            .expect("OpenAI 流中途裸 1005 应产出内联 error 帧");
        assert_eq!(err_frame["error"]["type"], "invalid_request_error");
        assert_eq!(err_frame["error"]["code"], "plan_limit_exceeded");
        assert!(err_frame["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream code=1005 msg="));
        assert!(
            joined.contains("data: [DONE]"),
            "OpenAI 流中途错误帧后应包含 data: [DONE] 收尾"
        );

        // 2. OpenAI legacy text completions
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let owned: Vec<String> = plan_sse.lines().map(|l| l.to_string()).collect();
        let src = InterruptibleLines::from_iterator(Box::new(owned.into_iter()));
        let (err_txt, sent_txt, _) = stream_convert_text_lines(src, tx, "cmpl-t", "m");
        assert!(sent_txt);
        assert_eq!(err_txt, Some((1005, String::new())));
        let txt_joined = collect_rx(rx).join("\n");
        let txt_frame = txt_joined
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v.get("error").is_some())
            .expect("OpenAiText 流中途裸 1005 应产出内联 error 帧");
        assert_eq!(txt_frame["error"]["type"], "invalid_request_error");
        assert_eq!(txt_frame["error"]["code"], "plan_limit_exceeded");
        assert!(
            txt_joined.contains("data: [DONE]"),
            "OpenAiText 流中途错误帧后应包含 data: [DONE] 收尾"
        );

        // 3. Anthropic messages
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let owned: Vec<String> = plan_sse.lines().map(|l| l.to_string()).collect();
        let src = InterruptibleLines::from_iterator(Box::new(owned.into_iter()));
        let (err_anth, sent_anth, _) =
            stream_convert_anthropic_lines(src, tx, "msg_t", "m", None);
        assert!(sent_anth);
        assert_eq!(err_anth, Some((1005, String::new())));
        let anth_joined = collect_rx(rx).join("\n");
        let anth_frame = anth_joined
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v["type"] == "error")
            .expect("Anthropic 流中途裸 1005 应产出内联 error 帧");
        assert_eq!(anth_frame["error"]["type"], "permission_error");
        assert!(anth_frame["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream code=1005 msg="));

        // 4. 对照组：流中途 1005 携带账号配额短语（"plan limit exceeded"）时，
        //    保持 api_error + code=1005（不得被改写成 plan_limit_exceeded / permission_error）
        let quota_sse = concat!(
            "event: output\n",
            "data: {\"response\":\"partial\"}\n",
            "\n",
            "event: error\n",
            "data: {\"code\":1005,\"message\":\"plan limit exceeded\"}\n",
            "\n",
        );

        // 4a. OpenAI chat completions 对照
        let (joined_q, err_q, sent_q) = convert_all(quota_sse);
        assert!(sent_q);
        assert_eq!(err_q, Some((1005, "plan limit exceeded".to_string())));
        let err_frame_q = joined_q
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v.get("error").is_some())
            .expect("OpenAI 流中途含配额短语 1005 应产出内联 error 帧");
        assert_eq!(err_frame_q["error"]["type"], "api_error");
        assert_eq!(err_frame_q["error"]["code"], 1005);
        assert_eq!(err_frame_q["error"]["message"], "plan limit exceeded");
        assert!(
            joined_q.contains("data: [DONE]"),
            "OpenAI 对照组错误帧后应包含 data: [DONE] 收尾"
        );

        // 4b. OpenAI legacy text completions 对照
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let owned: Vec<String> = quota_sse.lines().map(|l| l.to_string()).collect();
        let src = InterruptibleLines::from_iterator(Box::new(owned.into_iter()));
        let (err_txt_q, sent_txt_q, _) = stream_convert_text_lines(src, tx, "cmpl-t", "m");
        assert!(sent_txt_q);
        assert_eq!(err_txt_q, Some((1005, "plan limit exceeded".to_string())));
        let txt_joined_q = collect_rx(rx).join("\n");
        let txt_frame_q = txt_joined_q
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v.get("error").is_some())
            .expect("OpenAiText 流中途含配额短语 1005 应产出内联 error 帧");
        assert_eq!(txt_frame_q["error"]["type"], "api_error");
        assert_eq!(txt_frame_q["error"]["code"], 1005);
        assert!(
            txt_joined_q.contains("data: [DONE]"),
            "OpenAiText 对照组错误帧后应包含 data: [DONE] 收尾"
        );

        // 4c. Anthropic messages 对照
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
        let owned: Vec<String> = quota_sse.lines().map(|l| l.to_string()).collect();
        let src = InterruptibleLines::from_iterator(Box::new(owned.into_iter()));
        let (err_anth_q, sent_anth_q, _) =
            stream_convert_anthropic_lines(src, tx, "msg_t", "m", None);
        assert!(sent_anth_q);
        assert_eq!(err_anth_q, Some((1005, "plan limit exceeded".to_string())));
        let anth_joined_q = collect_rx(rx).join("\n");
        let anth_frame_q = anth_joined_q
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v["type"] == "error")
            .expect("Anthropic 流中途含配额短语 1005 应产出内联 error 帧");
        assert_eq!(anth_frame_q["error"]["type"], "api_error");
        assert_eq!(anth_frame_q["error"]["message"], "plan limit exceeded");
    }
}
