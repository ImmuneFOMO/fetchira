#!/usr/bin/env python3
"""Run isolated HTTPS OAuth + MCP checks: python3 tests/self_host_compose.py [IMAGE]."""
import argparse
import base64
import hashlib
import http.cookiejar
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import (HTTPCookieProcessor, HTTPRedirectHandler, HTTPSHandler,
                            ProxyHandler, Request, build_opener)

from hosted_container import run


class Form(HTMLParser):
    def __init__(self, body):
        super().__init__()
        self.fields = {}
        self.feed(body)
        assert set(self.fields) == {'ticket', 'csrf'}, self.fields.keys()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == 'input' and attrs.get('type') == 'hidden':
            self.fields[attrs['name']] = attrs['value']


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image', nargs='?')
    parser.add_argument('--live-search', action='store_true',
                        help='also call the public keyless search provider')
    args = parser.parse_args()
    source = Path(__file__).resolve().parents[1]
    project = 'fetchira-self-test-' + secrets.token_hex(6)
    projects = [project]
    hostname = 'fetchira.test'
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]
    origin = f'https://{hostname}:{port}'
    resolve = socket.getaddrinfo

    def loopback(host, *args, **kwargs):
        return resolve('127.0.0.1' if host == hostname else host, *args, **kwargs)

    socket.getaddrinfo = loopback
    with tempfile.TemporaryDirectory(prefix=project) as directory:
        temp = Path(directory)
        compose = (source / 'deploy/self-host/compose.yaml').read_text()
        assert compose.count('- data:/data') == 1
        assert '- caddy_data:/data' in compose
        compose = compose.replace('context: ../..', 'context: ' + json.dumps(str(source)))
        compose = compose.replace('context: .\n', 'context: ' + json.dumps(str(source / 'deploy/self-host')) + '\n')
        compose = compose.replace('"80:8080"', f'"127.0.0.1:{port}:8443"')
        compose = compose.replace('      - "443:8443"\n', '')
        compose = compose.replace('./Caddyfile:/etc/caddy/Caddyfile:ro',
                                  str(temp / 'Caddyfile') + ':/etc/caddy/Caddyfile:ro')
        (temp / 'compose.yaml').write_text(compose)
        (temp / 'Caddyfile').write_text('''{
    auto_https disable_redirects
    skip_install_trust
    persist_config off
}
https://fetchira.test:8443 {
    tls internal
    reverse_proxy fetchira:7879 {
        flush_interval -1
    }
}
''')
        env = dict(os.environ, FETCHIRA_DOMAIN=f'{hostname}:{port}',
                   ACME_EMAIL='test@example.com', FETCHIRA_MASTER_KEY=secrets.token_urlsafe(32),
                   FETCHIRA_ADMIN_PASSWORD='')
        if args.image:
            env['FETCHIRA_IMAGE'] = args.image
        command = ['docker', 'compose', '-p', project, '-f', str(temp / 'compose.yaml')]

        def dc(*args):
            try:
                return run(*command, *args, env=env)
            except subprocess.CalledProcessError as error:
                print(error.stderr, file=sys.stderr)
                raise

        def client(context):
            return build_opener(ProxyHandler({}), HTTPSHandler(context=context),
                                HTTPCookieProcessor(http.cookiejar.CookieJar()), NoRedirect())

        opener = client(ssl._create_unverified_context())

        def request(path, body=None, form=False, headers=None):
            headers = dict(headers or {})
            if body is not None:
                headers['Content-Type'] = ('application/x-www-form-urlencoded' if form
                                           else 'application/json')
                body = (urlencode(body) if form else json.dumps(body)).encode()
            return opener.open(Request(origin + path, body, headers), timeout=60)

        def api(path, body=None, **kwargs):
            with request(path, body, **kwargs) as response:
                return json.load(response)

        def ready():
            deadline = time.monotonic() + 90
            while True:
                try:
                    with request('/readyz') as response:
                        assert response.status == 200
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise RuntimeError('HTTPS stack did not become ready within 90 seconds')
                    time.sleep(0.5)

        def mcp(number, method, params):
            with request('/mcp', dict(jsonrpc='2.0', id=number, method=method, params=params),
                         headers=headers) as response:
                assert not response.headers.get('Mcp-Session-Id')
                body = response.read().decode()
            payload = json.loads(next((line[6:] for line in body.splitlines()
                                       if line.startswith('data: ')), body))
            assert payload['id'] == number and 'error' not in payload, payload
            return payload['result']

        try:
            dc('config', '--quiet')
            if args.image:
                dc('build', 'caddy')
            dc('up', '-d', *(['--no-build'] if args.image else ['--build']))
            ready()
            dc('cp', 'caddy:/data/caddy/caddy/pki/authorities/local/root.crt', str(temp / 'root.crt'))
            opener = client(ssl.create_default_context(cafile=str(temp / 'root.crt')))
            assert api('/.well-known/oauth-protected-resource')['authorization_servers'] == [origin]
            assert api('/.well-known/oauth-protected-resource/mcp')['resource'] == origin + '/mcp'
            metadata = api('/.well-known/oauth-authorization-server')
            assert metadata['issuer'] == origin
            assert metadata['code_challenge_methods_supported'] == ['S256']
            print('PASS trusted HTTPS readiness and RFC 9728 / RFC 8414 discovery')
            password = secrets.token_urlsafe(24)
            try:
                request('/admin/setup', {'password': password})
                raise AssertionError('bootstrap accepted without token')
            except HTTPError as error:
                assert error.code == 403, error.code
            logs = dc('logs', '--no-color', 'fetchira')
            token = re.search(r'Fetchira one-time setup token: ([\w-]+)', logs)
            assert token, 'bootstrap token missing from startup logs'
            assert api('/admin/setup', {'password': password},
                       headers={'X-Fetchira-Setup-Token': token[1]})['ok']
            cookies = next(handler.cookiejar for handler in opener.handlers
                           if isinstance(handler, HTTPCookieProcessor))
            admin_headers = {'Origin': origin, 'X-CSRF-Token': next(
                cookie.value for cookie in cookies if cookie.name == 'fetchira_csrf')}
            assert api('/admin/providers/key', {'provider': 'keenable',
                       'label': 'compose-keenable'}, headers=admin_headers)['ok']
            credential = 'offline-restore-fixture-' + secrets.token_urlsafe(24)
            assert api('/admin/providers/key', {'provider': 'exa', 'label': 'compose-secret',
                       'key': credential}, headers=admin_headers)['ok']
            saved_config = dc('exec', '-T', 'fetchira', 'cat', '/data/fetchira.toml')
            assert credential not in saved_config and 'enc:' in saved_config
            opener = client(ssl.create_default_context(cafile=str(temp / 'root.crt')))
            redirect = 'http://127.0.0.1:12345/callback'
            registered = api('/oauth/register', {
                'client_name': 'Compose test', 'redirect_uris': [redirect],
                'token_endpoint_auth_method': 'none',
                'grant_types': ['authorization_code'], 'response_types': ['code'],
            })
            verifier = secrets.token_urlsafe(48)
            challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip('=')
            query = dict(client_id=registered['client_id'], redirect_uri=redirect,
                         response_type='code', scope='mcp', state=secrets.token_urlsafe(24),
                         code_challenge=challenge, code_challenge_method='S256', resource=origin + '/mcp')
            with request('/oauth/authorize?' + urlencode(query)) as response:
                fields = Form(response.read().decode()).fields
            with request('/oauth/authorize', dict(fields, action='login', password=password), form=True) as response:
                fields = Form(response.read().decode()).fields
            try:
                request('/oauth/authorize', dict(fields, action='approve'), form=True)
                raise AssertionError('consent did not redirect')
            except HTTPError as error:
                assert error.code == 303, error.code
                location = urlsplit(error.headers['Location'])
                assert location._replace(query='').geturl() == redirect
                result = parse_qs(location.query)
            assert result['state'] == [query['state']]
            assert result['iss'] == [origin]
            token = api('/oauth/token', dict(grant_type='authorization_code',
                        client_id=registered['client_id'], code=result['code'][0],
                        redirect_uri=redirect, code_verifier=verifier, resource=origin + '/mcp'), form=True)
            print('PASS protected bootstrap, DCR, password login, consent and PKCE code exchange')
            headers = {'Authorization': 'Bearer ' + token['access_token'],
                       'Accept': 'application/json, text/event-stream',
                       'MCP-Protocol-Version': '2025-03-26'}
            for number, method, params in [
                (1, 'initialize', {'protocolVersion': '2025-03-26', 'capabilities': {},
                                   'clientInfo': {'name': 'compose-test', 'version': '1'}}),
                (2, 'tools/list', {}),
            ]:
                result = mcp(number, method, params)
                if method == 'tools/list':
                    assert result['tools']
            print('PASS authenticated MCP initialize and tools/list through Caddy')

            dc('stop', 'fetchira')
            dc('up', '-d', '--no-build', '--force-recreate', 'fetchira')
            ready()
            assert dc('exec', '-T', 'fetchira', 'cat', '/data/fetchira.toml') == saved_config
            assert mcp(4, 'tools/list', {})['tools']
            print('PASS image replacement preserves encrypted provider settings and OAuth grant')

            dc('stop')
            image = args.image or 'fetchira-api:self-host'
            for volume in ['data', 'caddy_data']:
                with (temp / (volume + '.tgz')).open('wb') as archive:
                    subprocess.run(['docker', 'run', '--rm', '--user', '10001:10001',
                                    '-v', project + '_' + volume + ':/data:ro',
                                    '--entrypoint', 'tar', image, 'czf', '-', '-C', '/data', '.'],
                                   check=True, stdout=archive, stderr=subprocess.PIPE, env=env)
            dc('down')
            restored = project + '-restored'
            projects.append(restored)
            command = ['docker', 'compose', '-p', restored, '-f', str(temp / 'compose.yaml')]
            dc('create', '--no-build')
            for volume in ['data', 'caddy_data']:
                with (temp / (volume + '.tgz')).open('rb') as archive:
                    subprocess.run(['docker', 'run', '--rm', '-i', '--user', '10001:10001',
                                    '-v', restored + '_' + volume + ':/data',
                                    '--entrypoint', 'tar', image, 'xzf', '-', '-C', '/data'],
                                   check=True, stdin=archive, stderr=subprocess.PIPE, env=env)
            dc('up', '-d', '--no-build')
            ready()
            assert dc('exec', '-T', 'fetchira', 'cat', '/data/fetchira.toml') == saved_config
            dc('cp', 'caddy:/data/caddy/caddy/pki/authorities/local/root.crt', str(temp / 'restored.crt'))
            assert (temp / 'restored.crt').read_bytes() == (temp / 'root.crt').read_bytes()
            assert mcp(5, 'tools/list', {})['tools']
            assert api('/admin/login', {'password': password})['ok']
            assert any(account['label'] == 'compose-secret' and account['provider'] == 'exa'
                       for account in api('/admin/state')['accounts']), 'restored key was not decrypted'
            print('PASS fresh-volume restore of both volumes, original master key, TLS CA and login')

            if args.live_search:
                result = mcp(3, 'tools/call', {'name': 'search', 'arguments': {
                    'query': 'Model Context Protocol specification',
                    'provider': 'keenable', 'max_results': 2}})
                assert not result.get('isError'), result
                assert any('https://' in item.get('text', '') for item in result['content']), result
                print('PASS real keyless search after restore over authenticated HTTPS MCP (keenable)')

            with request('/oauth/revoke', {'token': token['access_token'],
                         'client_id': registered['client_id']}, form=True) as response:
                assert response.status == 200
            try:
                mcp(6, 'tools/list', {})
                raise AssertionError('revoked OAuth token accepted')
            except HTTPError as error:
                assert error.code == 401, error.code
                assert 'WWW-Authenticate' in error.headers
            print('PASS revoked OAuth token rejected with a fresh authentication challenge')
        except subprocess.CalledProcessError as error:
            if error.stderr:
                print(error.stderr.decode() if isinstance(error.stderr, bytes) else error.stderr,
                      file=sys.stderr)
            raise
        finally:
            socket.getaddrinfo = resolve
            for name in projects:
                command = ['docker', 'compose', '-p', name, '-f', str(temp / 'compose.yaml')]
                dc('down', '--volumes', '--remove-orphans')


if __name__ == '__main__':
    main()
