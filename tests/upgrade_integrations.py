#!/usr/bin/env python3
"""Check automatic integration migration on local startup using an isolated binary/home."""
import argparse
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import tomllib
from urllib.request import Request, ProxyHandler, build_opener

from upgrade_013 import isolated_env, wait_for_mcp, stop


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=Path(__file__).resolve().parents[1] / 'target/debug/fetchira')
    source = parser.parse_args().binary.resolve()
    for mode in ('serve', 'bare', 'ui', 'finish', 'host'):
        with tempfile.TemporaryDirectory(prefix='fetchira-auto-upgrade-') as temporary:
            home = Path(temporary).resolve()
            data = home / 'data'
            data.mkdir()
            config = data / 'fetchira.toml'
            config.write_text('# existing user configuration\ndb_path = "usage.db"\n')
            before_config = config.read_bytes()
            # Model Homebrew removing the old keg while retaining a stable launcher.
            prefix = home / 'brew'
            binary = prefix / 'Cellar/fetchira/current/bin/fetchira'
            binary.parent.mkdir(parents=True)
            shutil.copy2(source, binary)
            stable = prefix / 'bin/fetchira'
            stable.parent.mkdir()
            stable.symlink_to(binary)
            old = prefix / 'Cellar/fetchira/0.1.13/bin/fetchira'
            codex = home / '.codex'
            skill = codex / 'skills/fetchira-mcp'
            skill.mkdir(parents=True)
            (skill / 'SKILL.md').write_text('old instructions')
            (skill / 'custom.txt').write_text('user content to preserve')
            registration = codex / 'config.toml'
            registration.write_text(f'''model = "user-choice"
[mcp_servers.fetchira]
command = "{old}"
args = ["serve"]
[mcp_servers.fetchira.env]
FETCHIRA_HOME = "{data}"
CUSTOM = "keep"
[mcp_servers.other]
command = "/user/other"
''')
            opencode = home / 'config/opencode/opencode.jsonc'
            opencode.parent.mkdir(parents=True)
            opencode_v2 = mode in ('bare', 'finish')
            servers = {
                'fetchira': {'type': 'local', 'command': [str(old), 'serve'],
                             'environment': {'FETCHIRA_HOME': str(data), 'CUSTOM': 'keep'},
                             'enabled': False, 'cwd': '/custom'},
                'other': {'type': 'local', 'command': ['/user/other']},
            }
            opencode.write_text('// user config\n' + json.dumps({'mcp': {'servers': servers} if opencode_v2 else servers}))
            opencode_json = opencode.with_suffix('.json')
            opencode_json.write_text(json.dumps({'mcp': {'servers': servers} if opencode_v2 else servers}))
            before_opencode = opencode.read_bytes()
            before_registration = registration.read_text()
            claude = home / 'claude-profile'
            claude.mkdir()
            claude_registration = claude / '.claude.json'
            claude_server = {'command': str(old), 'args': ['serve'], 'env': {'CUSTOM': 'keep', 'FETCHIRA_HOME': str(data)}}
            claude_registration.write_text(json.dumps({'mcpServers': {'fetchira': claude_server}}))
            env = isolated_env(home)
            env.update(CLAUDE_CONFIG_DIR=str(claude), FETCHIRA_HOME=str(data), FETCHIRA_NO_OPEN='1', PATH=str(stable.parent) + os.pathsep + env['PATH'])
            version = subprocess.run([str(stable), '--version'], env=env, cwd=home,
                                     capture_output=True, text=True, check=True).stdout.split()[-1]
            assert registration.read_text() == before_registration, '--version must not migrate integrations'
            assert (skill / 'SKILL.md').read_text() == 'old instructions'
            processes = []
            try:
                if mode == 'host':
                    env['FETCHIRA_MANAGED_BY'] = 'hermes'
                    update = subprocess.run([str(stable), 'update'], env=env, cwd=home,
                                            capture_output=True, text=True, timeout=15)
                    assert update.returncode and 'hermes' in update.stderr, update
                    processes.append(subprocess.Popen([str(stable), 'serve'], env=env, cwd=home,
                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0))
                    wait_for_mcp(processes[0])
                    assert not (data / 'agent-upgrade-complete').exists()
                    assert registration.read_text() == before_registration
                    assert (skill / 'SKILL.md').read_text() == 'old instructions'
                    assert not (home / '.agents').exists()
                    print('PASS FETCHIRA_MANAGED_BY: update refused, serve leaves agent files alone', flush=True)
                    continue
                if mode in ('serve', 'bare'):
                    # Two agents start together; both must get a clean MCP handshake.
                    for _ in range(2):
                        processes.append(subprocess.Popen([str(stable)] + (['serve'] if mode == 'serve' else []),
                            env=env, cwd=home, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, bufsize=0))
                    for process in processes:
                        wait_for_mcp(process)
                elif mode == 'ui':
                    with socket.socket() as sock:
                        sock.bind(('127.0.0.1', 0))
                        port = sock.getsockname()[1]
                    env.update(FETCHIRA_UI_PORT=str(port), FETCHIRA_UI_TOKEN='migration-test')
                    processes.append(subprocess.Popen([str(stable), 'ui'], env=env, cwd=home,
                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE))
                    request = Request(f'http://127.0.0.1:{port}/api/install/targets', headers={'x-fetchira-token': 'migration-test'})
                    opener = build_opener(ProxyHandler({}))
                    deadline = time.monotonic() + 15
                    while True:
                        try:
                            with opener.open(request, timeout=1) as response:
                                targets = json.load(response)
                            assert not targets['upgradePending']
                            assert targets['outdatedSkills'] == []
                            break
                        except OSError:
                            if time.monotonic() >= deadline:
                                raise
                            time.sleep(0.1)
                else:
                    subprocess.run([str(stable), '--finish-upgrade'], env=env, cwd=home,
                                   capture_output=True, check=True, timeout=15)
                assert (data / 'agent-upgrade-complete').read_text() == version
                assert tomllib.loads(registration.read_text()) == tomllib.loads(before_registration.replace(str(old), str(stable)))
                assert json.loads(claude_registration.read_text())['mcpServers']['fetchira'] == dict(claude_server, command=str(stable))
                assert not (home / '.claude.json').exists()
                expected_servers = json.loads(json.dumps(servers).replace(str(old), str(stable)))
                if opencode_v2:
                    expected_servers['fetchira']['disabled'] = True
                    del expected_servers['fetchira']['enabled']
                repaired = json.loads(opencode.read_text())['mcp']
                assert (repaired['servers'] if opencode_v2 else repaired) == expected_servers
                assert any(p.read_bytes() == before_opencode for p in data.rglob('*.bak'))
                repaired_json = json.loads(opencode_json.read_text())['mcp']
                assert (repaired_json['servers'] if opencode_v2 else repaired_json) == expected_servers
                opencode_time = opencode.stat().st_mtime_ns
                assert config.read_bytes() == before_config
                current_skill = home / '.agents/skills/fetchira-mcp'
                assert (current_skill / 'references.md').is_file()
                assert 'old instructions' not in (current_skill / 'SKILL.md').read_text()
                assert not (home / '.agents/skills/fetchira-cli').exists(), 'MCP choice must not change'
                preserved = list(home.rglob('custom.txt'))
                assert len(preserved) == 1 and preserved[0].read_text() == 'user content to preserve'
                marker_time = (data / 'agent-upgrade-complete').stat().st_mtime_ns
                subprocess.run([str(stable), '--finish-upgrade'], env=env, cwd=home,
                               capture_output=True, check=True, timeout=15)
                assert (data / 'agent-upgrade-complete').stat().st_mtime_ns == marker_time
                assert len(list(home.rglob('custom.txt'))) == 1
                assert opencode.stat().st_mtime_ns == opencode_time
                if mode == 'finish':
                    owned_skill = claude / 'skills/fetchira-cli'
                    owned_skill.mkdir(parents=True)
                    instructions = f"old instructions\n\n## Installation-specific command\n\n`FETCHIRA_HOME='{data}' '{old}'`"
                    (owned_skill / 'SKILL.md').write_text(instructions)
                    other_data = home / 'other-data'
                    other_data.mkdir()
                    other_env = dict(env, FETCHIRA_HOME=str(other_data))
                    registration.write_text(before_registration)
                    claude_registration.write_text(json.dumps({'mcpServers': {'fetchira': claude_server}}))
                    opencode.write_bytes(before_opencode)
                    opencode_json.write_text(json.dumps({'mcp': {'servers': servers} if opencode_v2 else servers}))
                    snapshots = {path: path.read_bytes() for path in (registration, claude_registration, opencode, opencode_json, owned_skill / 'SKILL.md')}
                    subprocess.run([str(stable), '--finish-upgrade'], env=other_env, cwd=home,
                                   capture_output=True, check=True, timeout=15)
                    for path, before in snapshots.items():
                        assert path.read_bytes() == before, f'foreign installation changed {path}'
                    (data / 'agent-upgrade-complete').unlink()
                    subprocess.run([str(stable), '--finish-upgrade'], env=env, cwd=home,
                                   capture_output=True, check=True, timeout=15)
                    assert str(stable) in (owned_skill / 'SKILL.md').read_text()
                    assert tomllib.loads(registration.read_text())['mcp_servers']['fetchira']['command'] == str(stable)
                    moved = home / 'moved/fetchira'
                    moved.parent.mkdir()
                    shutil.copy2(source, moved)
                    subprocess.run([str(moved), '--finish-upgrade'], env=env, cwd=home,
                                   capture_output=True, check=True, timeout=15)
                    assert str(moved) in (owned_skill / 'SKILL.md').read_text()
                    assert tomllib.loads(registration.read_text())['mcp_servers']['fetchira']['command'] == str(moved)

                if mode == 'finish':
                    second = home / 'second-profile'
                    second.mkdir()
                    second_config = second / '.claude.json'
                    second_config.write_text(json.dumps({'mcpServers': {'fetchira': claude_server}}))
                    second_env = dict(env, CLAUDE_CONFIG_DIR=str(second))
                    subprocess.run([str(stable), '--finish-upgrade'], env=second_env, cwd=home,
                                   capture_output=True, check=True, timeout=15)
                    assert json.loads(second_config.read_text())['mcpServers']['fetchira']['command'] == str(stable)
                print(f'PASS automatic {mode}: skill migration, Homebrew launcher repair, backups, choices, idempotency', flush=True)
            finally:
                for process in processes:
                    stop(process)


if __name__ == '__main__':
    main()
