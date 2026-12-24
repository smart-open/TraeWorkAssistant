# -*- coding: utf-8 -*-
"""Trae create_agent_task 传输形态探针（明文/加密双模式，issue #277 方案验证）。

用账号池中任一带 JWT 的账号直连上游验证明文 JSON + agent_version=v3 +
render_context.variables.user_input 能否出字。不落盘任何凭证；stdout 对
uid/device_id 做掩码（前 4 后 4）；发真实网络请求前需 --yes 确认（门禁）。
运行后本脚本可删。
"""
import json
import os
import time
import uuid
import sqlite3
import urllib.request
import urllib.error
import ssl
import sys
import base64

# DB 路径：命令行参数 --db 优先，其次环境变量 AIWORK_DB；默认按平台取数据目录
#（审查修复：原硬编码本机绝对路径含个人用户名，已移除；三轮审查修复：
# APPDATA 是 Windows-only，mac 默认目录为 ~/Library/Application Support/
# AIWorkAssistant/data/aiwork.sqlite——否则退化为相对路径误导排障）
def _usage_and_exit(flag):
    # 最小参数守卫（审查修复）：--db/--ver 末位缺值时打印用法提示并退出，
    # 避免 argv[i+1] 越界 IndexError 或误把下一个开关当参数值
    print("用法：python probe_agent_task_277.py [--db <aiwork.sqlite 路径>] "
          "[--ver <agent_version>] [--plain] [--yes]")
    print("错误：%s 缺少参数值" % flag)
    raise SystemExit(2)

def _arg_value(argv, flag):
    if flag not in argv:
        return None
    idx = argv.index(flag) + 1
    # 审查修复：取到的值是下一个开关（如 `--ver --plain`）视为缺值守卫退出
    if idx >= len(argv) or argv[idx].startswith("--"):
        _usage_and_exit(flag)
    return argv[idx]

def _resolve_db():
    value = _arg_value(sys.argv, "--db")
    if value is not None:
        return value
    if os.environ.get("AIWORK_DB"):
        return os.environ["AIWORK_DB"]
    if sys.platform == "darwin":
        return os.path.join(os.path.expanduser("~"), "Library", "Application Support",
                            "AIWorkAssistant", "data", "aiwork.sqlite")
    return os.path.join(os.environ.get("APPDATA", ""), "AIWorkAssistant", "data", "aiwork.sqlite")

DB = _resolve_db()
ENDPOINT = "https://trae-api-cn.mchost.guru/api/agent/v3/create_agent_task"

# ---------- AES-256-GCM（trae2api-hub v1.13.0 方案） ----------
# gcm_encrypt 走本机 cryptography 库（需 pip install cryptography；早期版本内嵌
# 的约 150 行纯 Python AES/GHASH 参考实现未启用，已按审查意见删除，避免死代码
# 与「无依赖」的口径矛盾）
BASE_KEY = bytes.fromhex(
    "6195f24ca4d430f8a4833de7db8dac37d148a084e7464a351ffa68585c16b955")

def gcm_encrypt(key, nonce, plaintext, aad):
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM
    out = AESGCM(key).encrypt(nonce, plaintext, aad)
    return out[:-16], out[-16:]

# ---------- 凭证加载（不回显） ----------
def load_account():
    # 审查修复：原按 `where seq=<个人主键>` 硬编码取号——改为取池内任一带
    # 非空 JWT 的账号（逐行 JSON 解析过滤，不依赖 JSON1 扩展）
    # 二轮审查加固：只读模式打开（pathname2url 处理 Windows 盘符/空格路径），
    # 防探针误写库
    con = sqlite3.connect(
        "file:" + urllib.request.pathname2url(DB) + "?mode=ro", uri=True)
    try:
        rows = con.execute("select data from accounts order by seq").fetchall()
    finally:
        con.close()
    for (raw,) in rows:
        try:
            d = json.loads(raw)
        except Exception:
            continue
        if str(d.get("jwt") or "").strip():
            # 三轮审查修复：身份键改 .get 取并守卫——缺任一键的残缺行跳过，
            # 不再 KeyError 裸栈绕开友好提示
            uid = d.get("UserID")
            device_id = d.get("device_id")
            session_id = d.get("session_id")
            if not uid or not device_id or not session_id:
                continue
            return {
                "uid": uid,
                "jwt": d["jwt"],
                "device_id": device_id,  # 15 位纯数字形态
                "session_id": session_id,  # 64 hex
            }
    raise SystemExit(
        f"账号池中未找到带 JWT 的账号（DB={DB}）。请先导入账号或用 --db/环境变量 AIWORK_DB 指定库路径"
    )

# ---------- 请求构造（#277 方案字段组） ----------
def build_body(acct, prompt, function="solo_agent", model="kimi-k3.2-flash",
               conv_id=None, model_suffix="__dev", agent_version="v3"):
    now_date = time.strftime("%Y-%m-%d")
    variables = {
        "user_input": prompt,
        "date": now_date,
        "workspace_path": "",
    }
    conversation_id = conv_id or str(uuid.uuid4())
    body = {
        "conversation_id": conversation_id,
        "session_id": str(uuid.uuid4()),
        "user_id": acct["uid"],
        "agent_type": function,
        "agent_id": function,
        "agent_name": function,
        "config_name": model,
        "model_name": model + model_suffix,
        "function": function,
        "config_source": 1,
        "agent_version": agent_version,  # 必须精确 v3（--ver 可覆盖做判别实验）
        "mode_type": 0,
        "access_type": 1,
        "device_id": acct["device_id"],
        "ide_version": "3.4.42",
        "user_input": {
            "id": uuid.uuid4().hex[:24],
            "messages": [{"type": "text", "text_content": prompt}],
        },
        "render_context": {
            "variables": json.dumps(variables, ensure_ascii=False),
        },
        "available_tool_list": [],
        "mcp_tool_list": [],
        "mcp_tool_name": {},
    }
    return body, conversation_id

def build_headers(acct):
    trace = uuid.uuid4().hex
    jwt = acct["jwt"].strip()
    if jwt.startswith("Cloud-IDE-JWT "):
        jwt = jwt[len("Cloud-IDE-JWT "):].strip()
    h = {
        "Content-Type": "application/json",
        "Accept": "text/event-stream",
        "User-Agent": "TraeClient/TTNet",
        # mchost.guru 网关实测：x-ide-token 只接受裸 JWT（models_sync.rs 2026-09-19 消融探针）
        "x-ide-token": jwt,
        "X-Uid": acct["uid"],
        "X-Device-Id": acct["device_id"],
        "X-Machine-Id": acct["session_id"],       # 64 hex 形态
        "X-Device-Type": "windows",
        "X-Device-Cpu": "Intel",
        "X-OS-Version": "Windows 11 Pro",
        "X-Device-Brand": "All%20Series",
        "Request-Traffic-Type": "prod",
        "X-User-Region": "CN",
        "X-Harness": "1",
        "X-Bridge-Transport": "aha",
        "X-Agent-Host-Type": "0",
        "X-Lgw-Req-Sdk-Type": "3",
        "X-Custom-Trace-Id": trace,
        "X-Request-Id": "req_" + uuid.uuid4().hex,
        "X-Trae-Request-Id": str(uuid.uuid4()),
        # pin/requested-at 头组（2026-12-23 复核）：服务端按 X-Request-Pin 存在性分流——
        # 带 pin 头 → 请求体走 base64+AES-256-GCM 解密（明文会 400 base64 decode failed）；
        # 不带 → 请求体按明文 JSON 解析（#277 贡献者路径）。明文探针必须删除这组头，
        # 旧版此处固定带随机 pin 导致「明文不可行」误判
        "x-app-id": "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8",
        "x-app-version": "3.4.42",
        "x-app-version-code": "20261217",
        "x-ide-version": "3.4.42",
        "x-ide-version-code": "20261217",
        "x-ide-version-type": "stable",
        "x-plugin-channel": "stable_cn",
        "package-type": "stable_cn",
    }
    return h

# ---------- SSE 读取 ----------
def read_sse(req, timeout=60, max_seconds=90):
    ctx = ssl.create_default_context()
    started = time.time()
    events = []
    try:
        with urllib.request.urlopen(req, timeout=timeout, context=ctx) as resp:
            print("HTTP", resp.status)
            print("content-type:", resp.headers.get("content-type"))
            buf_event = None
            for raw in resp:
                line = raw.decode("utf-8", "replace").rstrip("\r\n")
                if line == "":
                    buf_event = None
                    continue
                if line.startswith("event:"):
                    buf_event = line[6:].strip()
                    events.append(buf_event)
                    print("[event]", buf_event)
                    continue
                if line.startswith("data:"):
                    data_str = line[5:].strip()
                    try:
                        obj = json.loads(data_str)
                    except Exception:
                        print("[data?] ", scrub(data_str[:200]))
                        continue
                    # 关键事件摘要（二轮审查修复：摘要输出统一过 scrub——上游
                    # 错误/回执信封可能回显 uid/device_id/session_id 原文）
                    code = obj.get("code")
                    if code is not None and code != 0:
                        print("  !! business code:", code, "msg:", scrub(str(obj.get("message"))[:160]))
                        if "extra" in obj:
                            print("     extra:", scrub(str(obj.get("extra"))[:200]))
                        return events, obj
                    # 三轮审查修复：删除死变量 ev（obj.get("event_type") 取后未用）
                    if buf_event == "model_config":
                        mc = obj.get("model_config") or obj
                        print("  model_config keys:", list(mc.keys())[:12])
                    elif buf_event == "thought":
                        th = obj.get("thought") or ""
                        rs = obj.get("reasoning_content") or ""
                        if th or rs:
                            print("  thought:", scrub((th or rs)[:120]).replace("\n", " "))
                    elif buf_event == "token_usage":
                        print("  usage:", {k: obj.get(k) for k in
                              ("prompt_tokens", "completion_tokens", "total_tokens") if k in obj} or list(obj.keys())[:10])
                    elif buf_event == "turn_completion":
                        print("  turn_completion:", scrub(json.dumps(obj, ensure_ascii=False)[:300]))
                    elif buf_event == "task_created":
                        print("  task_created:", scrub(json.dumps(obj, ensure_ascii=False)[:200]))
                    if time.time() - started > max_seconds:
                        print("  (time budget reached)")
                        break
            return events, None
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", "replace")
        print("HTTPError", e.code)
        print(scrub(body[:600]))
        return events, {"http": e.code, "body": scrub(body[:600])}
    except (urllib.error.URLError, TimeoutError) as e:
        # 三轮审查修复：断网/DNS/SSL/读流超时此前裸 traceback，RESULT 结论丢失
        print("连接失败:", scrub(str(e)))
        return events, {"transport": scrub(str(e))}
    except Exception as e:
        # 五轮审查修复（B-L3）：SSE 流中途的 IncompleteRead/ConnectionReset/chunked
        # 解码错误不再裸 traceback，RESULT 结论行照常输出
        print("读取失败:", scrub(str(e)))
        return events, {"transport": scrub(str(e))}

def mask(s):
    # stdout 掩码（审查修复：uid/device_id 属账号身份信息，只留前 4 后 4）
    s = str(s)
    return s if len(s) <= 8 else s[:4] + "..." + s[-4:]

# 审查修复：上游错误信封可能回显 uid/device_id/jwt 原文——HTTPError 错误体
# 输出前按身份串 scrub（main 载入账号后填充；主动打印路径已有 mask 覆盖）
_IDENTITY_SCRUB = []

def scrub(s):
    for v in _IDENTITY_SCRUB:
        if v:
            s = str(s).replace(str(v), "<identity>")
    return s

def main():
    # 显式执行门禁（审查修复）：本脚本会向 Trae 上游发送真实网络请求（消耗账号
    # 会话），需 --yes 确认才放行；不实现 --help（参数集固定，用法见模块
    # docstring 与 _usage_and_exit 提示），--db/--ver 缺值时守卫打印用法退出
    if "--yes" not in sys.argv:
        print("门禁：本脚本将发送真实网络请求（DB=%s）。确认执行请附加 --yes 重新运行。" % DB)
        return
    # 判别实验开关：--plain=明文发送；--ver X=agent_version 覆盖（默认 v3）
    plain = "--plain" in sys.argv
    ver = _arg_value(sys.argv, "--ver") or "v3"
    acct = load_account()
    # 二轮审查修复：scrub 身份串补 session_id（作 X-Machine-Id 外发，信封可能回显）
    _IDENTITY_SCRUB.extend(
        v for v in (acct.get("uid"), acct.get("device_id"), acct.get("session_id"), acct.get("jwt")) if v)
    print("uid:", mask(acct["uid"]), "device_id:", mask(acct["device_id"]), "jwt_len:", len(acct["jwt"]))
    print("MODE:", "PLAINTEXT" if plain else "AES-256-GCM", "| agent_version:", ver)
    prompt = "请直接回复两个字符：pong"
    body, conv = build_body(acct, prompt, agent_version=ver)
    print("conversation_id:", conv, "model: kimi-k3.2-flash function: solo_agent")
    plaintext = json.dumps(body, ensure_ascii=False).encode("utf-8")

    if plain:
        enc_body = plaintext
        h = build_headers(acct)
        print("plaintext body:", len(enc_body), "bytes (no encryption)")
    else:
        # AES-256-GCM 加密（trae2api-hub v1.13.0 方案）
        salt = os.urandom(8)
        pin = salt.hex()
        key = bytes(a ^ b for a, b in zip(BASE_KEY[:8], salt)) + BASE_KEY[8:]
        nonce = os.urandom(12)
        ts = str(int(time.time()))
        ct, tag = gcm_encrypt(key, nonce, plaintext, ts.encode("ascii"))
        enc_body = base64.b64encode(nonce + ct + tag)
        h = build_headers(acct)
        h["X-Request-Pin"] = pin
        h["X-Requested-At"] = ts
        h["X-Requested-At-Ms"] = str(int(time.time() * 1000))
        # 三轮审查修复：不再打印 pin（派生盐）——pin + 公开 BASE_KEY 可直接重构
        # 本次派生 key，与模块「不落盘任何凭证」口径保持一致
        print("encrypted body:", len(plaintext), "->", len(enc_body), "bytes")
    req = urllib.request.Request(ENDPOINT, data=enc_body, headers=h, method="POST")
    events, err = read_sse(req)
    print("events seen:", events[:24])
    if err:
        print("RESULT: ERROR", scrub(json.dumps(err, ensure_ascii=False)[:400]))
    else:
        print("RESULT: stream ended normally")

if __name__ == "__main__":
    main()
