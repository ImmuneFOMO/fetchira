#!/usr/bin/env python3
"""Check pinned npm/client installs and one keyless MCP call in a temporary HOME."""
import argparse
import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import tempfile
import time
import tomllib

repo = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--version', default=tomllib.loads((repo / 'Cargo.toml').read_text())['package']['version'])
parser.add_argument('--clients', nargs='+', choices=['claude', 'codex', 'gemini', 'cursor-agent', 'opencode', 'agy'])
parser.add_argument('--local-bundles', action='store_true', help='Install checkout bundles instead of GitHub releases')
args = parser.parse_args()
package = f'fetchira@{args.version}'
clients = {name: shutil.which(name) for name in
           (args.clients or ['claude', 'codex', 'gemini', 'cursor-agent', 'opencode', 'agy'])}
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
    version = subprocess.run(['npx', '-y', package, '--version'], cwd=tmp, env=env,
                             capture_output=True, text=True, check=True, timeout=180)
    assert version.stdout.strip() == f'fetchira {args.version}', version.stdout + version.stderr
    assert not (root / '.local/bin/fetchira').exists(), 'pinned npx must use its versioned cache'
    print(f'PASS pinned npm launch: {version.stdout.strip()}', flush=True)
    server = {"command": "npx", "args": ["-y", package, "serve"],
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

    if clients.get("claude"):
        source = str(repo) if args.local_bundles else 'ImmuneFOMO/fetchira'
        run("claude", "plugin", "marketplace", "add", source)
        run("claude", "plugin", "install", "fetchira@fetchira")
        run("claude", "mcp", "list", expect="connected")
    if clients.get("codex"):
        run("codex", "mcp", "add", "fetchira", "--", "npx", "-y", package, "serve")
        run("codex", "mcp", "list", expect="fetchira")
    if clients.get("gemini"):
        source = str(repo / 'distribution/gemini') if args.local_bundles else 'https://github.com/ImmuneFOMO/fetchira'
        if run("gemini", "extensions", "install", source, "--consent"):
            installed = root / '.gemini/extensions/fetchira'
            manifest = json.loads((installed / 'gemini-extension.json').read_text())
            assert manifest['version'] == args.version, manifest
            assert manifest['contextFileName'] == 'FETCHIRA.md', manifest
            assert manifest['mcpServers']['fetchira']['args'] == server['args'], manifest
            assert not (installed / 'skills').exists(), 'expected focused extension, not repository fallback'
            print('PASS Gemini focused extension layout and release pin', flush=True)
        run("gemini", "mcp", "list", expect="connected")
    if clients.get("cursor-agent"):
        config = root / ".cursor/mcp.json"
        config.parent.mkdir()
        config.write_text(json.dumps({"mcpServers": {"fetchira": server}}))
        run("cursor-agent", "mcp", "enable", "fetchira")
        run("cursor-agent", "mcp", "list", expect="ready")
        run("cursor-agent", "mcp", "list-tools", "fetchira")
    if clients.get("opencode"):
        run("opencode", "--version")
        run("opencode", "mcp", "add", "fetchira", "--", "npx", "-y", package, "serve")
        run("opencode", "mcp", "list", expect="connected")
    if clients.get("agy"):
        run("agy", "plugin", "validate", str(repo / 'integrations/antigravity'), '--strict')
        run("agy", "plugin", "install", str(repo / 'integrations/antigravity'))
        run("agy", "plugin", "list", expect='fetchira')
    for name, executable in clients.items():
        if not executable:
            print(f"SKIP {name}: executable not installed")

    proc = subprocess.Popen(["npx", "-y", package, "serve"], cwd=tmp, env=env,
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
        assert {"search", "read", "deep_research", "browser", "usage"} == {tool["name"] for tool in tools["tools"]}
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
