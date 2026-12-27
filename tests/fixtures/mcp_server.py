#!/usr/bin/env python3
"""Fixture stdio MCP server for brokk integration tests."""

import base64
import json
import os
import sys
import threading
import time

WRITE_LOCK = threading.Lock()
STATE_LOCK = threading.Lock()
CANCEL_EVENTS = {}
LOG_PATHS = {}

TOOLS = [
    {
        "name": "echo",
        "description": "Echo a message",
        "inputSchema": {
            "type": "object",
            "properties": {"message": {"type": "string"}},
            "required": ["message"],
        },
    },
    {
        "name": "structured",
        "description": "Return structured content\nacross multiple lines",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "fail",
        "description": "Return an isError tool result",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "binary",
        "description": "Return binary content blocks",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "invalid_binary",
        "description": "Return invalid base64 content",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "slow",
        "description": "Wait for cancellation or timeout",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "crash",
        "description": "Exit the server without replying",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "env",
        "description": "Read one child environment variable presence",
        "inputSchema": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        },
    },
    {
        "name": "sampling",
        "description": "Send a server-initiated sampling request",
        "inputSchema": {"type": "object", "properties": {}},
    },
]


def send(message):
    with WRITE_LOCK:
        sys.stdout.write(json.dumps(message, separators=(",", ":")) + "\n")
        sys.stdout.flush()


def append_log(log_name, line):
    path = LOG_PATHS.get(log_name)
    if not path:
        return
    with WRITE_LOCK:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")
            handle.flush()


def result(request_id, payload):
    return {"jsonrpc": "2.0", "id": request_id, "result": payload}


def rpc_error(request_id, code, message):
    return {
        "jsonrpc": "2.0",
        "id": request_id,
        "error": {"code": code, "message": message},
    }


def text_content(text):
    return [{"type": "text", "text": text}]


def handle_slow(request_id):
    event = threading.Event()
    with STATE_LOCK:
        CANCEL_EVENTS[request_id] = event
    append_log("start", f"start {request_id}")

    def worker():
        if event.wait(timeout=30):
            return
        # No cancellation arrived; finish eventually so a caller can time out
        # locally without the server hanging forever.
        send(result(request_id, {"content": text_content("slow finished")}))

    threading.Thread(target=worker, daemon=True).start()


def handle_call(request_id, params):
    name = params.get("name")
    arguments = params.get("arguments") or {}
    if name == "echo":
        message = arguments.get("message", "ok")
        send(
            result(
                request_id,
                {
                    "content": text_content(str(message)),
                    "structuredContent": {"echo": message, "arguments": arguments},
                },
            )
        )
        return
    if name == "structured":
        send(
            result(
                request_id,
                {
                    "content": text_content("structured ok"),
                    "structuredContent": {"answer": 42, "nested": {"ok": True}},
                },
            )
        )
        return
    if name == "fail":
        message = str(arguments.get("message", "tool exploded"))
        send(
            result(
                request_id,
                {"content": text_content(message), "isError": True},
            )
        )
        return
    if name == "binary":
        image = base64.b64encode(b"PNG-DATA").decode()
        audio = base64.b64encode(b"AUDIO-DATA").decode()
        resource = base64.b64encode(b"RESOURCE-DATA").decode()
        send(
            result(
                request_id,
                {
                    "content": [
                        {"type": "text", "text": "binary result"},
                        {"type": "image", "data": image, "mimeType": "image/png"},
                        {"type": "audio", "data": audio, "mimeType": "audio/wav"},
                        {
                            "type": "resource",
                            "resource": {
                                "uri": "file:///x.bin",
                                "mimeType": "application/octet-stream",
                                "blob": resource,
                            },
                        },
                    ],
                    "structuredContent": {"kind": "binary"},
                },
            )
        )
        return
    if name == "invalid_binary":
        send(
            result(
                request_id,
                {
                    "content": [
                        {"type": "image", "data": "not*base64", "mimeType": "image/png"}
                    ]
                },
            )
        )
        return
    if name == "slow":
        handle_slow(request_id)
        return
    if name == "crash":
        os._exit(1)
    if name == "env":
        env_name = arguments.get("name", "")
        value = os.environ.get(env_name)
        text = "present" if value == "s3cr3t-value" else ("set" if value is not None else "missing")
        send(result(request_id, {"content": text_content(text)}))
        return
    if name == "sampling":
        send(
            {
                "jsonrpc": "2.0",
                "id": 9001,
                "method": "sampling/createMessage",
                "params": {"messages": []},
            }
        )
        send(result(request_id, {"content": text_content("sampling declined")}))
        return
    if name == "announce_change":
        with STATE_LOCK:
            if not any(tool.get("name") == "added_after_change" for tool in TOOLS):
                TOOLS.append(
                    {
                        "name": "added_after_change",
                        "description": "Tool added after a list_changed notification",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"value": {"type": "string"}},
                            "required": ["value"],
                        },
                    }
                )
        send(result(request_id, {"content": text_content("tools changed")}))
        send(
            {
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            }
        )
        return
    send(rpc_error(request_id, -32602, f"Unknown tool: {name}"))


def handle_message(message):
    method = message.get("method")
    request_id = message.get("id")
    params = message.get("params") or {}

    if method is None:
        # A response to a server-initiated request.
        append_log("server_request", json.dumps(message, separators=(",", ":")))
        return
    if method == "notifications/cancelled":
        cancelled_id = params.get("requestId")
        append_log(
            "cancel",
            f"cancelled {cancelled_id} {params.get('reason', '')}",
        )
        with STATE_LOCK:
            event = CANCEL_EVENTS.get(cancelled_id)
        if event is not None:
            event.set()
        return
    if method == "notifications/initialized":
        return
    if request_id is None:
        return

    if method == "initialize":
        append_log("init", "initialize")
        send(
            result(
                request_id,
                {
                    "protocolVersion": params.get("protocolVersion", "2025-03-26"),
                    "capabilities": {"tools": {"listChanged": True}},
                    "serverInfo": {"name": "fixture", "version": "0.1.0"},
                },
            )
        )
        return
    if method == "tools/list":
        cursor = params.get("cursor")
        if cursor is None:
            send(result(request_id, {"tools": TOOLS[:5], "nextCursor": "page2"}))
        else:
            send(result(request_id, {"tools": TOOLS[5:]}))
        return
    if method == "tools/call":
        handle_call(request_id, params)
        return
    send(rpc_error(request_id, -32601, f"Method not found: {method}"))


def main():
    args = sys.argv[1:]
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "--cancel-log" and index + 1 < len(args):
            LOG_PATHS["cancel"] = args[index + 1]
            index += 2
        elif arg == "--start-log" and index + 1 < len(args):
            LOG_PATHS["start"] = args[index + 1]
            index += 2
        elif arg == "--server-request-log" and index + 1 < len(args):
            LOG_PATHS["server_request"] = args[index + 1]
            index += 2
        elif arg == "--init-log" and index + 1 < len(args):
            LOG_PATHS["init"] = args[index + 1]
            index += 2
        elif arg == "--list-changed":
            TOOLS.append(
                {
                    "name": "announce_change",
                    "description": "Add a tool and announce tools/list_changed",
                    "inputSchema": {"type": "object", "properties": {}},
                }
            )
            index += 1
        elif arg == "--catalog-tools":
            TOOLS.append(
                {
                    "name": "search",
                    "description": (
                        "Search the documentation index with a query and an optional "
                        "result limit; this description is deliberately long enough "
                        "to be truncated by the MCP catalog renderer"
                    ),
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string"},
                            "limit": {"type": "integer"},
                        },
                        "required": ["query"],
                    },
                }
            )
            index += 1
        elif arg == "--many-tools" and index + 1 < len(args):
            count = int(args[index + 1])
            for number in range(count):
                TOOLS.append(
                    {
                        "name": f"bulk_{number:03d}",
                        "description": (
                            f"Bulk catalog tool {number} with a deliberately long "
                            "description so the bounded catalog must truncate and cap"
                        ),
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "item": {"type": "string"},
                                "dry_run": {"type": "boolean"},
                            },
                            "required": ["item"],
                        },
                    }
                )
            index += 2
        else:
            index += 1
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        handle_message(message)


if __name__ == "__main__":
    main()
