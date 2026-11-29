#!/usr/bin/env python3
"""Check published client installs and one keyless MCP call without user credentials."""
import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import tempfile
import time

clients = {name: shutil.which(name) for name in ("claude", "codex", "gemini", "cursor-agent", "opencode")}
failed = False
with tempfile.TemporaryDirectory(prefix="fetchira-install-") as tmp:
    root = Path(tmp)
    bin_dir = root / "bin"
    bin_dir.mkdir()
    for name in ("node", "npm", "npx"):
        source = shutil.which(name)
        if not source:
            raise SystemExit(f"Required executable missing: {name}")
        (bin_dir / name).symlink_to(source)
    env = {"HOME": tmp, "PATH": f"{bin_dir}:/usr/bin:/bin:/usr/sbin:/sbin",
           "LANG": "en_US.UTF-8", "TMPDIR": tmp,
           "XDG_CONFIG_HOME": f"{tmp}/.config", "XDG_CACHE_HOME": f"{tmp}/.cache",
           "CODEX_HOME": f"{tmp}/.codex", "FETCHIRA_HOME": f"{tmp}/.config/fetchira",
           "FETCHIRA_DISABLE": "chatgpt_web,gemini_web,grok_web,create_image"}
    Path(env["CODEX_HOME"]).mkdir()
    assert shutil.which("fetchira", path=env["PATH"]) is None
    server = {"command": "npx", "args": ["-y", "fetchira@latest", "serve"],
              "env": {"FETCHIRA_DISABLE": env["FETCHIRA_DISABLE"]}}

    def run(name, *args, expect=None):
        global failed
        print("+", name, *args, flush=True)
        try:
            proc = subprocess.run([clients[name], *args], cwd=tmp, env=env,
                                  capture_output=True, text=True, timeout=120)
            print(proc.stdout + proc.stderr, flush=True)
            if proc.returncode or (expect and expect not in proc.stdout.lower()):
                failed = True
                print("FAIL: command failed or expected status missing", flush=True)
            return proc.returncode == 0
        except subprocess.TimeoutExpired:
            print("FAIL: timed out", flush=True)
            failed = True
            return False

    if clients["claude"]:
        run("claude", "plugin", "marketplace", "add", "ImmuneFOMO/fetchira")
        run("claude", "plugin", "install", "fetchira@fetchira")
        run("claude", "mcp", "list", expect="connected")
    if clients["codex"]:
        run("codex", "mcp", "add", "fetchira", "--", "npx", "-y", "fetchira@latest", "serve")
        run("codex", "mcp", "list", expect="fetchira")
    if clients["gemini"]:
        run("gemini", "extensions", "install", "https://github.com/ImmuneFOMO/fetchira", "--consent")
        run("gemini", "mcp", "list", expect="connected")
    if clients["cursor-agent"]:
        config = root / ".cursor/mcp.json"
        config.parent.mkdir()
        config.write_text(json.dumps({"mcpServers": {"fetchira": server}}))
        run("cursor-agent", "mcp", "enable", "fetchira")
        run("cursor-agent", "mcp", "list", expect="ready")
        run("cursor-agent", "mcp", "list-tools", "fetchira")
    if clients["opencode"]:
        run("opencode", "--version")
        run("opencode", "mcp", "add", "fetchira", "--", "npx", "-y", "fetchira@latest", "serve")
        run("opencode", "mcp", "list", expect="connected")
    for name, executable in clients.items():
        if not executable:
            print(f"SKIP {name}: executable not installed")

    proc = subprocess.Popen(["npx", "-y", "fetchira@latest", "serve"], cwd=tmp, env=env,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    pending = b""

    def request(number, method, params):
        global pending
        proc.stdin.write((json.dumps({"jsonrpc": "2.0", "id": number, "method": method,
                                     "params": params}) + "\n").encode())
        proc.stdin.flush()
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if b"\n" not in pending:
                if not select.select([proc.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
                    break
                chunk = os.read(proc.stdout.fileno(), 65536)
                assert chunk, "MCP server exited"
                pending += chunk
                continue
            line, pending = pending.split(b"\n", 1)
            reply = json.loads(line)
            if reply.get("id") == number:
                assert "error" not in reply, reply
                return reply["result"]
        raise AssertionError(f"MCP timeout: {method}")

    try:
        request(1, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                  "clientInfo": {"name": "install-check", "version": "1"}})
        proc.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        proc.stdin.flush()
        tools = request(2, "tools/list", {})
        assert {"search", "read", "usage"} <= {tool["name"] for tool in tools["tools"]}
        reply = request(3, "tools/call", {"name": "search", "arguments": {
            "query": "Rust programming language", "provider": "keenable", "max_results": 1}})
        assert not reply.get("isError"), reply
        assert "https://" in json.dumps(reply), reply
        print("PASS published launch: tools/list and keyless search returned a source URL")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
if failed:
    raise SystemExit("Client checks failed; inspect output above")
