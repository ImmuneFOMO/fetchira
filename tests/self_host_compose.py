#!/usr/bin/env python3
"""Run isolated HTTPS OAuth + MCP checks: python3 tests/self_host_compose.py [IMAGE]."""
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
    source = Path(__file__).resolve().parents[1]
    project = 'fetchira-self-test-' + secrets.token_hex(6)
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
        if len(sys.argv) > 1:
            env['FETCHIRA_IMAGE'] = sys.argv[1]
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
            return opener.open(Request(origin + path, body, headers), timeout=15)

        def api(path, body=None, **kwargs):
            with request(path, body, **kwargs) as response:
                return json.load(response)

        try:
            dc('config', '--quiet')
            if len(sys.argv) > 1:
                dc('build', 'caddy')
            dc('up', '-d', *(['--no-build'] if len(sys.argv) > 1 else ['--build']))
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
                with request('/mcp', dict(jsonrpc='2.0', id=number, method=method, params=params),
                             headers=headers) as response:
                    session = response.headers.get('Mcp-Session-Id')
                    if session:
                        headers['Mcp-Session-Id'] = session
                    body = response.read().decode()
                payload = json.loads(next((line[6:] for line in body.splitlines()
                                           if line.startswith('data: ')), body))
                assert payload['id'] == number and 'error' not in payload, payload
                if method == 'tools/list':
                    assert payload['result']['tools']
            print('PASS authenticated MCP initialize and tools/list through Caddy')
        finally:
            socket.getaddrinfo = resolve
            dc('down', '--volumes', '--remove-orphans')


if __name__ == '__main__':
    main()
