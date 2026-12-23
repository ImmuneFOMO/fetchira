#!/usr/bin/env python3
"""Offline install API check. Run after cargo build: python3 tests/cli_install.py"""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, ProxyHandler, build_opener


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=Path(__file__).resolve().parents[1] / 'target/debug/fetchira')
    binary = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory(prefix='fetchira-install-api-') as temp:
        home = Path(temp)
        for parent in ('.claude', '.cursor', '.codex', '.gemini', 'config', 'data'):
            (home / parent).mkdir()
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        url = f'http://127.0.0.1:{port}'
        env = dict(os.environ, HOME=temp, USERPROFILE=temp,
                   XDG_CONFIG_HOME=str(home / 'config'), FETCHIRA_HOME=str(home / 'data'),
                   FETCHIRA_UI_PORT=str(port), FETCHIRA_UI_TOKEN='install-test',
                   FETCHIRA_NO_OPEN='1', RUST_LOG='off',
                   HTTP_PROXY='http://127.0.0.1:9', HTTPS_PROXY='http://127.0.0.1:9',
                   ALL_PROXY='http://127.0.0.1:9', NO_PROXY='127.0.0.1,localhost')
        for name in list(env):
            if name in ('CODEX_HOME', 'CLAUDE_CONFIG_DIR') or name.startswith('XDG_'):
                env.pop(name, None)
        env['XDG_CONFIG_HOME'] = str(home / 'config')
        env['PATH'] = os.pathsep.join(p for p in env.get('PATH', '').split(os.pathsep) if p != str(Path.home() / '.local/bin'))
        opener = build_opener(ProxyHandler({}))

        def request(path, body=None, token='install-test'):
            data = json.dumps(body).encode() if body is not None else None
            req = Request(url + path, data=data, headers={
                'x-fetchira-token': token, 'Origin': url, 'Content-Type': 'application/json',
            })
            try:
                with opener.open(req, timeout=3) as response:
                    return response.status, json.load(response)
            except HTTPError as error:
                return error.code, error.read().decode()

        with (home / 'server.log').open('w+') as log:
            process = subprocess.Popen([str(binary), 'ui'], env=env, cwd=temp,
                                       stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 10
                while True:
                    try:
                        status, initial = request('/api/install/targets')
                        assert status == 200
                        break
                    except URLError:
                        assert process.poll() is None, 'dashboard exited before startup'
                        assert time.monotonic() < deadline, 'dashboard startup timed out'
                        time.sleep(0.05)
                assert initial['skills'] == []
                assert initial.get('setup') is None or initial['setup']['mode'] == 'local'
                status, result = request('/api/setup', {'mode': 'hosted', 'endpoint': 'http://example.org/mcp', 'api_key': 'bad'})
                assert status == 400 and 'API key' in result
                assert not (home / 'data/fetchira.toml').exists()
                assert request('/api/setup')[1]['saved'] is False
                status, result = request('/api/setup', {'mode': 'local'})
                assert status == 200 and result['setup']['mode'] == 'local', result
                assert request('/api/install', {'targets': [], 'skill': 'cli'}, token='wrong')[0] == 401
                # Invalid skill must be rejected before even a selected MCP target writes.
                assert request('/api/install', {'targets': ['Codex CLI'], 'skill': 'bad'})[0] == 400
                assert not (home / '.codex/config.toml').exists()
                status, result = request('/api/install', {'targets': []})
                assert status == 200 and result['results'] == []
                assert not (home / '.codex/skills').exists()
                status, result = request('/api/install', {'targets': [], 'skill': 'cli'})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                assert not (home / '.agents/skills/fetchira-cli').exists()
                chosen = ['Codex CLI']
                status, result = request('/api/install', {'targets': chosen, 'skill': 'cli'})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                folder = home / '.agents/skills/fetchira-cli'
                skill_text = (folder / 'SKILL.md').read_text()
                assert 'name: fetchira-cli' in skill_text
                assert str(binary) in skill_text and str(home / 'data') in skill_text
                assert '## Sessions' in (folder / 'references.md').read_text()
                for parent in ('.claude', '.cursor', '.codex', '.gemini'):
                    assert not (home / parent / 'skills/fetchira-cli').exists()
                assert not (home / '.codex/config.toml').exists(), 'CLI-only must not register MCP'
                status, detection = request('/api/install/targets')
                assert status == 200 and detection['skills'] == ['cli']
                status, result = request('/api/install', {'targets': chosen, 'skill': 'cli'})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                assert not (home / '.agents/fetchira-skill-backups').exists(), 'unchanged install must be idempotent'
                # Unselected shared-root conflicts must fail before writing MCP configs.
                status, result = request('/api/install', {'targets': ['Cursor'], 'skill': 'mcp'})
                assert status == 400, result
                assert not (home / '.cursor/mcp.json').exists()
                assert (folder / 'SKILL.md').read_text() == skill_text
                custom = folder / 'custom.md'
                custom.write_text('keep this user file')
                status, result = request('/api/install', {'targets': chosen, 'skill': 'both'})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                assert not folder.exists()
                assert (home / '.agents/skills/fetchira/SKILL.md').is_file()
                assert any(p.read_text() == 'keep this user file' for p in (home / '.agents/fetchira-skill-backups').rglob('custom.md'))
                config_before = (home / '.codex/config.toml').read_bytes()
                assert str(home / 'data').encode() in config_before
                assert str(binary).encode() in config_before
                assert request('/api/install', {'targets': chosen, 'skill': 'skip'})[0] == 200
                assert (home / '.codex/config.toml').read_bytes() == config_before
                assert request('/api/install/targets')[1]['skills'] == ['both']
                # Explicit refresh keeps MCP byte-for-byte and preserves customized instructions.
                old_skill = home / '.agents/skills/fetchira'
                (old_skill / 'SKILL.md').write_text('old single-file Fetchira skill')
                (old_skill / 'references.md').unlink()
                status, detection = request('/api/install/targets')
                assert status == 200 and detection['outdatedSkills']
                assert request('/api/install/refresh', {}, token='wrong')[0] == 401
                status, result = request('/api/install/refresh', {})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                assert (home / '.codex/config.toml').read_bytes() == config_before
                assert (old_skill / 'references.md').exists()
                assert request('/api/install/targets')[1]['outdatedSkills'] == []
                # CLI-only without opt-in must leave an existing registration untouched.
                status, result = request('/api/install', {'targets': chosen, 'skill': 'cli'})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                assert (home / '.codex/config.toml').read_bytes() == config_before
                assert request('/api/install', {'targets': chosen, 'skill': 'mcp', 'remove_mcp': True})[0] == 400
                # Only Fetchira is removed; unrelated TOML data and the original backup survive.
                config_file = home / '.codex/config.toml'
                config_file.write_text(config_file.read_text() + '\n[mcp_servers.other]\ncommand = "keep-me"\n')
                before_conversion = config_file.read_bytes()
                status, result = request('/api/install', {'targets': chosen, 'skill': 'cli', 'remove_mcp': True})
                assert status == 200 and all(r['ok'] for r in result['results']), result
                import tomllib
                converted = tomllib.loads(config_file.read_text())
                assert 'fetchira' not in converted['mcp_servers']
                assert converted['mcp_servers']['other']['command'] == 'keep-me'
                assert (home / '.agents/skills/fetchira-cli/SKILL.md').exists()
                assert any(p.read_bytes() == before_conversion for p in home.rglob('*.bak'))
                assert not next(t for t in request('/api/install/targets')[1]['agents'] if t['name'] == 'Codex CLI')['mcpInstalled']
                opencode = home / 'config/opencode/opencode.jsonc'
                opencode.parent.mkdir(parents=True)
                for v2 in (False, True):
                    servers = {'other': {'type': 'local', 'command': ['keep']}}
                    opencode.write_text('// user config\n' + json.dumps({'mcp': {'servers': servers} if v2 else servers}))
                    original_jsonc = opencode.read_bytes()
                    status, result = request('/api/install', {'targets': ['OpenCode']})
                    assert status == 200 and all(r['ok'] for r in result['results']), result
                    assert any('normalized JSONC' in r['msg'] for r in result['results'])
                    assert any(p.read_bytes() == original_jsonc for p in opencode.parent.rglob('*.bak'))
                    installed = json.loads(opencode.read_text())['mcp']
                    installed = installed['servers'] if v2 else installed
                    assert installed['fetchira']['command'] == [str(binary)]
                    assert installed['fetchira']['environment']['FETCHIRA_HOME'] == str(home / 'data')
                    assert ('enabled' in installed['fetchira']) is (not v2)
                    assert installed['other'] == servers['other']
                    assert next(t for t in request('/api/install/targets')[1]['agents'] if t['name'] == 'OpenCode')['mcpInstalled']
                    installed['fetchira']['environment']['CUSTOM'] = 'keep'
                    if v2:
                        installed['fetchira']['enabled'] = False
                    opencode.write_text(json.dumps({'mcp': {'servers': installed} if v2 else installed}))
                    status, result = request('/api/install/refresh', {})
                    assert status == 200 and all(r['ok'] for r in result['results']), result
                    refreshed = json.loads(opencode.read_text())['mcp']
                    refreshed = refreshed['servers'] if v2 else refreshed
                    assert refreshed['fetchira']['environment']['CUSTOM'] == 'keep'
                    if v2:
                        assert refreshed['fetchira']['disabled'] is True
                        assert 'enabled' not in refreshed['fetchira']
                assert not opencode.with_suffix('.json').exists()
                custom_home = home / 'claude-home'
                custom = custom_home / 'profile'
                custom.mkdir(parents=True)
                custom_config = custom / '.claude.json'
                custom_config.write_text(json.dumps({'mcpServers': {'other': {'command': 'keep'}}}))
                custom_env = dict(env, HOME=str(custom_home), USERPROFILE=str(custom_home),
                                  XDG_CONFIG_HOME=str(custom_home / 'config'),
                                  FETCHIRA_HOME=str(custom_home / 'data'), CLAUDE_CONFIG_DIR=str(custom))
                for flags in (['--mcp'], ['--cli', '--remove-mcp']):
                    subprocess.run([str(binary), 'install', *flags, '--agents', 'claude-code'],
                                   env=custom_env, cwd=custom_home, capture_output=True, check=True, timeout=15)
                    custom_servers = json.loads(custom_config.read_text())['mcpServers']
                    assert custom_servers['other']['command'] == 'keep'
                    if '--mcp' in flags:
                        assert custom_servers['fetchira']['command'] == str(binary)
                        assert (custom / 'skills/fetchira-mcp/SKILL.md').is_file()
                    else:
                        assert 'fetchira' not in custom_servers
                        assert (custom / 'skills/fetchira-cli/SKILL.md').is_file()
                assert not (custom_home / '.claude.json').exists()
                assert not (custom_home / '.claude').exists()
                for order, custom in (('exa', True), ('reset', False)):
                    subprocess.run([str(binary), 'priority', 'search', order], env=env, cwd=temp,
                                   capture_output=True, check=True, timeout=15)
                    row = next(r for r in request('/api/state')[1]['priority'] if r['capability'] == 'search')
                    assert row['custom'] is custom and (row['order'][0] == 'exa') is custom, row
                print('install API passed: auth, validation, compatibility, refresh, opt-in conversion, preservation, detection')
            finally:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


if __name__ == '__main__':
    main()
