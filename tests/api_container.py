#!/usr/bin/env python3
"""Check the browser-free image without provider calls: python3 tests/api_container.py IMAGE."""
import http.cookiejar
import json
import os
from pathlib import Path
import secrets
import shlex
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import HTTPCookieProcessor, ProxyHandler, Request, build_opener

from hosted_container import run


def main():
    image = sys.argv[1] if len(sys.argv) > 1 else 'fetchira-api:smoke'
    name = 'fetchira-api-' + secrets.token_hex(6)
    with tempfile.TemporaryDirectory(prefix='fetchira-api-') as temp:
        temp = Path(temp)
        wrapper = temp / 'fetchira'
        wrapper.write_text('#!/bin/sh\nexec docker run --rm -i --read-only --name '
                           + shlex.quote(name + '-stdio') + ' ' + shlex.quote(image) + ' "$@"\n')
        wrapper.chmod(0o700)
        try:
            smoke = Path(__file__).with_name('mcp_smoke.py')
            print(run(sys.executable, str(smoke), '--binary', str(wrapper), '--home', str(temp)))
            password = secrets.token_urlsafe(24)
            hashed = run('docker', 'run', '--rm', '-i', image, 'server', 'password', 'hash',
                         input=password + '\n')
            env = temp / 'env'
            env.write_text('FETCHIRA_MASTER_KEY=' + secrets.token_urlsafe(32)
                           + '\nFETCHIRA_ADMIN_PASSWORD=' + hashed + '\n')
            env.chmod(0o600)
            run('docker', 'run', '-d', '--name', name, '--read-only', '--cap-drop', 'ALL',
                '--security-opt', 'no-new-privileges:true', '--env-file', str(env),
                '-p', '127.0.0.1::7879', image, 'server')
            port = run('docker', 'port', name, '7879').rsplit(':', 1)[1]
            url = 'http://127.0.0.1:' + port
            cookies = http.cookiejar.CookieJar()
            opener = build_opener(ProxyHandler({}), HTTPCookieProcessor(cookies))
            deadline = time.monotonic() + 30
            while True:
                try:
                    with opener.open(url + '/readyz', timeout=1) as response:
                        assert response.status == 200
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise RuntimeError('API container did not become ready')
                    time.sleep(0.2)
            run('docker', 'exec', name, 'fetchira', 'server', 'healthcheck')
            login = Request(url + '/admin/login', json.dumps({'password': password}).encode(),
                            {'Content-Type': 'application/json'})
            with opener.open(login, timeout=10) as response:
                assert response.status == 200
            opener.addheaders = [('Cookie', '; '.join(cookie.name + '=' + cookie.value for cookie in cookies))]
            with opener.open(url + '/admin/update', timeout=5) as response:
                assert json.load(response)['job']['status'] == 'disabled'
            csrf = next(cookie.value for cookie in cookies if cookie.name == 'fetchira_csrf')
            update = Request(url + '/admin/update', b'{"mode":"now"}',
                             {'Content-Type': 'application/json', 'X-CSRF-Token': csrf})
            try:
                opener.open(update, timeout=5)
                raise AssertionError('disabled update accepted')
            except HTTPError as error:
                assert error.code == 403, error.code
                assert 'disabled' in json.load(error)['error']
            config = run('docker', 'exec', name, 'cat', '/data/fetchira.toml')
            assert 'enabled = false' in config
            run('docker', 'exec', name, 'sh', '-c',
                'test "$(id -u)" = 10001 && test ! -w /usr/local/bin/fetchira '
                '&& ! command -v Xvfb && ! command -v google-chrome-stable')
            print('PASS HTTP readiness, disabled updates, private defaults and read-only non-root runtime')
            print('Image bytes:', run('docker', 'image', 'inspect', '--format', '{{.Size}}', image))
        except Exception:
            logs = subprocess.run(['docker', 'logs', name], capture_output=True, text=True)
            print(logs.stdout + logs.stderr, file=sys.stderr)
            raise
        finally:
            for container in [name, name + '-stdio']:
                subprocess.run(['docker', 'rm', '-f', '-v', container], capture_output=True)


if __name__ == '__main__':
    main()
