#!/usr/bin/env python3
"""测试用的最小 MCP 服务（stdio，JSON-RPC 每行一条）。只用标准库。

工具：echo（原样返回）、add（两数相加）、pid（返回本进程号，用来判断是否重连）。
设置环境变量 MCP_TEST_LOG 时，每次启动向该文件追加一行 "start <pid>"。
"""
import json
import os
import sys

TOOLS = [
    {
        "name": "echo",
        "description": "原样返回 text",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    },
    {
        "name": "add",
        "description": "返回 a + b",
        "inputSchema": {
            "type": "object",
            "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
            "required": ["a", "b"],
        },
    },
    {"name": "pid", "description": "返回服务进程号", "inputSchema": {"type": "object", "properties": {}}},
]


def reply(msg_id, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": msg_id}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def text(t, is_error=False):
    return {"content": [{"type": "text", "text": str(t)}], "isError": is_error}


def main():
    log = os.environ.get("MCP_TEST_LOG")
    if log:
        with open(log, "a") as f:
            f.write(f"start {os.getpid()}\n")

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        method, msg_id = msg.get("method"), msg.get("id")
        if msg_id is None:  # 通知，不回复
            continue
        params = msg.get("params") or {}
        if method == "initialize":
            reply(msg_id, {
                "protocolVersion": params.get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "echo-test", "version": "1.0"},
            })
        elif method == "ping":
            reply(msg_id, {})
        elif method == "tools/list":
            reply(msg_id, {"tools": TOOLS})
        elif method == "tools/call":
            name, args = params.get("name"), params.get("arguments") or {}
            if name == "echo":
                reply(msg_id, text(args.get("text", "")))
            elif name == "add":
                reply(msg_id, text(args.get("a", 0) + args.get("b", 0)))
            elif name == "pid":
                reply(msg_id, text(os.getpid()))
            else:
                reply(msg_id, text(f"未知工具 {name}", is_error=True))
        else:
            reply(msg_id, error={"code": -32601, "message": f"不支持的方法 {method}"})


if __name__ == "__main__":
    main()
