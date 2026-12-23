# -*- coding: utf-8 -*-
"""Trae create_agent_task 明文 JSON 探针（issue #277 方案验证）。

用池内真账号（cheng_1836 seq=2756，JWT exp 2027-01-04）直连上游验证
明文 JSON + agent_version=v3 + render_context.variables.user_input 能否出字。
不落盘任何凭证；运行后本脚本可删。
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
import hashlib

DB = r"C:/Users/tianw/AppData/Roaming/AIWorkAssistant/data/aiwork.sqlite"
ENDPOINT = "https://trae-api-cn.mchost.guru/api/agent/v3/create_agent_task"

# ---------- AES-256-GCM（trae2api-hub v1.13.0 方案，纯 Python，无依赖） ----------
BASE_KEY = bytes.fromhex(
    "6195f24ca4d430f8a4833de7db8dac37d148a084e7464a351ffa68585c16b955")

_SBOX = None
_INV_SBOX = None
_RCON = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36, 0x6C, 0xD8]

def _init_aes_tables():
    global _SBOX, _INV_SBOX
    if _SBOX is not None:
        return
    # AES S-box 生成（仿射变换）
    p = q = 1
    sbox = [0] * 256
    sbox[0] = 0x63
    while True:
        p = p ^ ((p << 1) & 0xFF) ^ (0x1B if p & 0x80 else 0)
        q ^= q << 1
        q ^= q << 2
        q ^= q << 4
        q &= 0xFF
        if q & 0x80:
            q ^= 0x09
        x = q ^ ((q << 1) | (q >> 7)) & 0xFF
        x ^= (q << 2) & 0xFF
        x ^= (q << 3) & 0xFF
        x ^= (q << 4) & 0xFF
        sbox[p] = x & 0xFF
        if p == 1:
            break
    _SBOX = sbox
    _INV_SBOX = [0] * 256
    for i, v in enumerate(sbox):
        _INV_SBOX[v] = i

_init_aes_tables()

def _xtime(a):
    a <<= 1
    if a & 0x100:
        a = (a ^ 0x1B) & 0xFF
    return a

def _key_expansion(key):
    nk = len(key) // 4
    nr = nk + 6
    w = [list(key[4 * i:4 * i + 4]) for i in range(nk)]
    for i in range(nk, 4 * (nr + 1)):
        temp = list(w[i - 1])
        if i % nk == 0:
            temp = temp[1:] + temp[:1]
            temp = [_SBOX[b] for b in temp]
            temp[0] ^= _RCON[i // nk - 1]
        elif nk > 6 and i % nk == 4:
            temp = [_SBOX[b] for b in temp]
        w.append([w[i - nk][j] ^ temp[j] for j in range(4)])
    return w, nr

def _aes_encrypt_block(w, nr, block):
    state = [list(block[i::4]) for i in range(4)]  # column-major
    def add_round_key(r):
        for c in range(4):
            for j in range(4):
                state[j][c] ^= w[4 * r + c][j]
    add_round_key(0)
    for rnd in range(1, nr):
        for j in range(4):
            for c in range(4):
                state[j][c] = _SBOX[state[j][c]]
        # shift rows
        for j in range(1, 4):
            state[j] = state[j][j:] + state[j][:j]
        # mix columns
        for c in range(4):
            a = [state[j][c] for j in range(4)]
            t = a[0] ^ a[1] ^ a[2] ^ a[3]
            for j in range(4):
                state[j][c] = a[j] ^ t ^ _xtime(a[j] ^ a[(j + 1) % 4])
        add_round_key(rnd)
    for j in range(4):
        for c in range(4):
            state[j][c] = _SBOX[state[j][c]]
    for j in range(1, 4):
        state[j] = state[j][j:] + state[j][:j]
    add_round_key(nr)
    out = bytearray(16)
    for c in range(4):
        for j in range(4):
            out[c * 4 + j] = state[j][c]
    return bytes(out)

def _gcm_ghash(h, aad, ct):
    # GF(2^128) GHASH, MSB-first
    def gf_mul(x, y):
        z = 0
        v = y
        for i in range(127, -1, -1):
            if (x >> i) & 1:
                z ^= v
            v = (v >> 1) ^ (0xE1000000000000000000000000000000 if v & 1 else 0)
        return z
    data = aad + b"\x00" * ((16 - len(aad) % 16) % 16)
    data += ct + b"\x00" * ((16 - len(ct) % 16) % 16)
    data += len(aad).to_bytes(8, "big") + len(ct).to_bytes(8, "big")
    y = 0
    for i in range(0, len(data), 16):
        y = gf_mul(y ^ int.from_bytes(data[i:i + 16], "big"), h)
    return y

def gcm_encrypt(key, nonce, plaintext, aad):
    # 本机有 cryptography 库，直接用（纯 Python 实现留作参考未启用）
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM
    out = AESGCM(key).encrypt(nonce, plaintext, aad)
    return out[:-16], out[-16:]

# ---------- 凭证加载（不回显） ----------
def load_account():
    con = sqlite3.connect(DB)
    row = con.execute("select data from accounts where seq=2756").fetchone()
    con.close()
    d = json.loads(row[0])
    return {
        "uid": d["UserID"],
        "jwt": d["jwt"],
        "device_id": d["device_id"],  # 15 位纯数字形态
        "session_id": d["session_id"],  # 64 hex
    }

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
                        print("[data?] ", data_str[:200])
                        continue
                    # 关键事件摘要
                    code = obj.get("code")
                    if code is not None and code != 0:
                        print("  !! business code:", code, "msg:", str(obj.get("message"))[:160])
                        if "extra" in obj:
                            print("     extra:", str(obj.get("extra"))[:200])
                        return events, obj
                    ev = obj.get("event_type") or ""
                    if buf_event == "model_config":
                        mc = obj.get("model_config") or obj
                        print("  model_config keys:", list(mc.keys())[:12])
                    elif buf_event == "thought":
                        th = obj.get("thought") or ""
                        rs = obj.get("reasoning_content") or ""
                        if th or rs:
                            print("  thought:", (th or rs)[:120].replace("\n", " "))
                    elif buf_event == "token_usage":
                        print("  usage:", {k: obj.get(k) for k in
                              ("prompt_tokens", "completion_tokens", "total_tokens") if k in obj} or list(obj.keys())[:10])
                    elif buf_event == "turn_completion":
                        print("  turn_completion:", json.dumps(obj, ensure_ascii=False)[:300])
                    elif buf_event == "task_created":
                        print("  task_created:", json.dumps(obj, ensure_ascii=False)[:200])
                    if time.time() - started > max_seconds:
                        print("  (time budget reached)")
                        break
            return events, None
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", "replace")
        print("HTTPError", e.code)
        print(body[:600])
        return events, {"http": e.code, "body": body[:600]}

def main():
    # 判别实验开关：--plain=明文发送；--ver X=agent_version 覆盖（默认 v3）
    plain = "--plain" in sys.argv
    ver = "v3"
    if "--ver" in sys.argv:
        ver = sys.argv[sys.argv.index("--ver") + 1]
    acct = load_account()
    print("uid:", acct["uid"], "device_id:", acct["device_id"], "jwt_len:", len(acct["jwt"]))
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
        print("encrypted body:", len(plaintext), "->", len(enc_body), "bytes, pin:", pin)
    req = urllib.request.Request(ENDPOINT, data=enc_body, headers=h, method="POST")
    events, err = read_sse(req)
    print("events seen:", events[:24])
    if err:
        print("RESULT: ERROR", json.dumps(err, ensure_ascii=False)[:400])
    else:
        print("RESULT: stream ended normally")

if __name__ == "__main__":
    main()
