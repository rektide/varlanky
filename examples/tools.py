#!/usr/bin/env python3
"""Tiny MCP stdio peer for trying the Varlink façade. Python 3, stdlib only."""

import json
import sys


def send(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)


def tool(name):
    return {
        "name": name,
        "description": "Return the text" + (" in uppercase" if name == "upper" else ""),
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }


for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if "id" not in request or not method:
        continue
    key = request["id"]
    params = request.get("params", {})
    if method == "initialize":
        result = {
            "protocolVersion": "2025-11-25",
            "serverInfo": {"name": "text", "version": "1"},
            "capabilities": {"tools": {}},
        }
    elif method == "ping":
        result = {}
    elif method == "tools/list":
        if "cursor" not in params:
            result = {"tools": [tool("echo")], "nextCursor": "page:2"}
        elif params["cursor"] == "page:2":
            result = {"tools": [tool("upper")]}
        else:
            send(id=key, error={"code": -32602, "message": "Unknown cursor"})
            continue
    elif method == "tools/call":
        name = params["name"]
        if name not in ("echo", "upper"):
            send(id=key, error={"code": -32602, "message": "Unknown tool", "data": {"name": name}})
            continue
        text = params.get("arguments", {}).get("text")
        if not isinstance(text, str):
            result = {"isError": True, "content": [{"type": "text", "text": "Expected text"}]}
        else:
            if name == "upper":
                text = text.upper()
            result = {
                "content": [{"type": "text", "text": text}],
                "structuredContent": {"text": text},
                "_meta": {"operation": name},
            }
    else:
        send(id=key, error={"code": -32601, "message": "Method not found"})
        continue
    send(id=key, result=result)
