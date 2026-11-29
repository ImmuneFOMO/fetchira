import base64
import hashlib
import http.client
import io
import json
import re
import secrets
import struct
import subprocess
import tarfile
import time
import urllib.parse
from http.cookies import SimpleCookie

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec


def b64(raw):
    return base64.urlsafe_b64encode(raw).decode().rstrip('=')


def un64(raw):
    return base64.urlsafe_b64decode(raw + '===')


def cbor(value):
    def head(kind, size):
        if size < 24:
            return bytes([kind * 32 + size])
        if size < 256:
            return bytes([kind * 32 + 24, size])
        return bytes([kind * 32 + 25]) + struct.pack('>H', size)
    if isinstance(value, int):
        return head(0, value) if value >= 0 else head(1, -1 - value)
    if isinstance(value, bytes):
        return head(2, len(value)) + value
    if isinstance(value, str):
        raw = value.encode()
        return head(3, len(raw)) + raw
    if isinstance(value, dict):
        return head(5, len(value)) + b''.join(cbor(k) + cbor(v) for k, v in value.items())
    raise TypeError(type(value))


class Authenticator:
    def __init__(self):
        self.key = ec.generate_private_key(ec.SECP256R1())
        self.credential = secrets.token_bytes(32)
        self.counter = 0

    def respond(self, options, origin, register=False):
        options = options['publicKey']
        rp = options['rp']['id'] if register else options['rpId']
        assert rp == urllib.parse.urlsplit(origin).hostname
        client = json.dumps(dict(type='webauthn.create' if register else 'webauthn.get',
                                 challenge=options['challenge'], origin=origin,
                                 crossOrigin=False), separators=(',', ':')).encode()
        self.counter += 1
        auth = hashlib.sha256(rp.encode()).digest() + bytes([0x45 if register else 0x05])
        auth += struct.pack('>I', self.counter)
        if register:
            public = self.key.public_key().public_numbers()
            cose = {1: 2, 3: -7, -1: 1, -2: public.x.to_bytes(32, 'big'),
                    -3: public.y.to_bytes(32, 'big')}
            auth += bytes(16) + struct.pack('>H', len(self.credential)) + self.credential + cbor(cose)
            response = dict(attestationObject=b64(cbor(dict(fmt='none', attStmt={}, authData=auth))),
                            clientDataJSON=b64(client), transports=['internal'])
        else:
            signature = self.key.sign(auth + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256()))
            response = dict(authenticatorData=b64(auth), clientDataJSON=b64(client),
                            signature=b64(signature), userHandle=None)
        return dict(id=b64(self.credential), rawId=b64(self.credential), type='public-key',
                    response=response, extensions={})


class Browser:
    def __init__(self, origin):
        self.origin = origin
        self.cookies = {}
        self.authenticator = Authenticator()
        self.subject = None

    def request(self, method, path, data=None, form=False, token=None, expected=(200,), csrf=None):
        deadline = time.monotonic() + 30
        while True:
            result = self._request(method, path, data, form, token, (*expected, 429), csrf)
            if result[2] != 429 or 429 in expected:
                return result
            assert time.monotonic() < deadline, 'HTTP quota retry deadline'
            time.sleep(.25)

    def _request(self, method, path, data=None, form=False, token=None, expected=(200,), csrf=None):
        url = urllib.parse.urlsplit(self.origin)
        headers = {'Origin': self.origin}
        if token:
            headers['Authorization'] = 'Bearer ' + token
        elif self.cookies:
            headers['Cookie'] = '; '.join(k + '=' + v for k, v in self.cookies.items())
        csrf = csrf or self.cookies.get('__Host-fetchira_csrf')
        if csrf and not form:
            headers['X-CSRF-Token'] = csrf
        if data is not None:
            data = urllib.parse.urlencode(data) if form else json.dumps(data)
            headers['Content-Type'] = 'application/x-www-form-urlencoded' if form else 'application/json'
        headers['Accept'] = 'application/json, text/event-stream'
        client = http.client.HTTPConnection(url.hostname, url.port, timeout=60)
        client.request(method, path, data, headers)
        response = client.getresponse()
        body = response.read()
        status, response_headers = response.status, dict(response.getheaders())
        for key, value in response.getheaders():
            if key.lower() == 'set-cookie':
                cookie = SimpleCookie(value)
                self.cookies.update({k: v.value for k, v in cookie.items()})
        client.close()
        assert status in expected, f'{method} {path.split("?")[0]}: HTTP {status}, expected {expected}'
        return body, response_headers, status

    def post(self, path, data, **kwargs):
        body, _, _ = self.request('POST', path, data, **kwargs)
        return json.loads(body)

    def enroll(self, link):
        self.request('GET', '/claim')
        voucher = urllib.parse.urlsplit(link).fragment
        start = self.post('/identity/register/start', dict(voucher=voucher))
        result = self.post('/identity/register/finish', dict(id=start['id'], voucher=voucher,
                           credential=self.authenticator.respond(start['options'], self.origin, True)))
        self.subject = result['subject']

    def login(self):
        self.request('GET', '/identity/login')
        start = self.post('/identity/login/start', dict(subject=self.subject))
        self.post('/identity/login/finish', dict(id=start['id'],
                  credential=self.authenticator.respond(start['options'], self.origin)))

    def oauth(self, owner=True):
        callback = 'http://127.0.0.1:49152/callback'
        client = self.post('/oauth/register', dict(client_name='Fixture', redirect_uris=[callback],
                           token_endpoint_auth_method='none'), expected=(201,))
        verifier = b64(secrets.token_bytes(32))
        query = dict(client_id=client['client_id'], redirect_uri=callback, response_type='code',
                     code_challenge=b64(hashlib.sha256(verifier.encode()).digest()),
                     code_challenge_method='S256', scope='mcp accounts:manage' if owner else 'mcp',
                     resource=self.origin + '/mcp', state='fixture')
        body, _, _ = self.request('GET', '/oauth/authorize?' + urllib.parse.urlencode(query))
        fields = {name: re.search(r'name="' + name + r'" value="([^"]+)"', body.decode())[1]
                  for name in ('ticket', 'csrf')}
        _, headers, _ = self.request('POST', '/oauth/authorize', dict(fields, action='approve'),
                                     form=True, expected=(302, 303))
        params = urllib.parse.parse_qs(urllib.parse.urlsplit(headers['location']).query)
        assert params['state'] == ['fixture']
        return self.post('/oauth/token', dict(grant_type='authorization_code', code=params['code'][0],
                         client_id=client['client_id'], redirect_uri=callback, code_verifier=verifier,
                         resource=self.origin + '/mcp'), form=True)['access_token']

    def rpc(self, token, method, params=None, expected=(200,)):
        end = time.monotonic() + 30
        while True:
            body, _, status = self.request('POST', '/mcp', dict(jsonrpc='2.0', id=1, method=method,
                                           params=params or {}), token=token, expected=(*expected, 429))
            if status != 429:
                break
            assert time.monotonic() < end, 'MCP quota retry deadline'
            time.sleep(.25)
        if status != 200:
            return status
        if body.startswith(b'data:') or b'\ndata:' in body:
            messages = [json.loads(line[5:]) for line in body.splitlines() if line.startswith(b'data:')]
            result = next(message for message in messages if message.get('id') == 1)
        else:
            result = json.loads(body)
        assert 'error' not in result, f'{method}: protocol error'
        return result['result']

    def connect(self, token):
        result = self.rpc(token, 'initialize', dict(protocolVersion='2025-03-26', capabilities={},
                         clientInfo=dict(name='fixture', version='1')))
        assert result['serverInfo']['name']
        tools = self.rpc(token, 'tools/list')['tools']
        assert any(tool['name'] == 'search' for tool in tools)

    def settings_link(self, token):
        result = self.rpc(token, 'tools/call', dict(name='setup', arguments={}))
        assert not result.get('isError'), 'setup failed'
        return re.search(r'http://[^\s]+/settings#[A-Za-z0-9_-]+', result['content'][0]['text'])[0]

    def exchange(self, link, tenant):
        return self.post('/t/' + tenant + '/settings/exchange',
                         dict(token=urllib.parse.urlsplit(link).fragment))['csrf']

    def export(self, tenant, csrf=None):
        if csrf is None:
            page, _, _ = self.request('GET', '/identity/export')
            csrf = re.search(r'name="csrf" value="([^"]+)"', page.decode())[1]
        body, headers, _ = self.request('POST', '/t/' + tenant + '/settings/export',
                                       dict(csrf=csrf, include_credentials='false'), form=True)
        assert 'attachment' in headers['content-disposition']
        with tarfile.open(fileobj=io.BytesIO(body)) as archive:
            names = {name.removeprefix('./') for name in archive.getnames()}
            assert {'fetchira.toml', 'usage.db'} <= names
            assert b'fixture-dummy-key' not in archive.extractfile('fetchira.toml').read()


class Control:
    def __init__(self, base, port):
        self.base, self.port = base, port
        self.now = int(time.time())

    def operation(self, action, tenant, generation, plan='personal', request=None, expected=200):
        request = request or dict(tenant_id=tenant, plan_id=plan, operation_id=secrets.token_hex(16),
                                  entitlement_generation=generation, effective_at=self.now,
                                  service_until=None, delete_at=None, backup_deadline=None, trial_ends_at=None)
        body = self.call('/v1/operations/' + action, request, expected)
        return body, request

    def call(self, path, data=None, expected=200):
        command = ['curl', '--silent', '--show-error', '--max-time', '60', '--noproxy', '*',
                   '--cacert', self.base + '/tls/ca.pem', '--cert', self.base + '/tls/client.pem',
                   '--key', self.base + '/tls/client.key', '--write-out', '\n%{http_code}',
                   'https://localhost:' + self.port + path]
        if data is not None:
            command += ['-H', 'Content-Type: application/json', '--data-binary', json.dumps(data)]
        output = subprocess.check_output(command).decode()
        body, status = output.rsplit('\n', 1)
        assert int(status) == expected, f'control {path}: HTTP {status}, expected {expected}'
        return json.loads(body)
