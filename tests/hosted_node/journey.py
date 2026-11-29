import json
import os
import re
import socket
import subprocess
import sys
import time
import urllib.parse

from client import Browser, Control


def passed(message):
    print('PASS ' + message, flush=True)


def main():
    base, keys, port, control_port, binary, gateway_uid = sys.argv[1:]
    origin = 'http://localhost:' + port
    control = Control(base, control_port)
    personal, team, unclaimed = 'a' * 32, 'b' * 32, 'c' * 32
    env = dict(os.environ, HOME=base + '/home', FETCHIRA_HOME=base + '/fetchira-home')

    def node_status(tenant):
        return subprocess.check_output([binary, 'node-tenant', base + '/runtime.json',
                                        'status', tenant], env=env, text=True).strip()

    def container(tenant, field):
        return subprocess.check_output(['podman', '--remote=false', '--network-config-dir',
                                        base + '/store/networks', '--root', base + '/store',
                                        '--runroot', base + '/runstore', 'inspect', '--format',
                                        field, 'fetchira-' + tenant], env=env, text=True).strip()

    first, request = control.operation('create', personal, 1)
    assert first['readiness'] == 'unclaimed' and first['claim_link']
    assert control.operation('create', personal, 1, request=request)[0] == first
    passed('1/8 create and identical operation replay')
    owner = Browser(origin)
    owner.enroll(first['claim_link'])
    owner.login()
    token = owner.oauth()
    begin = time.monotonic()
    owner.connect(token)
    print('first connect latency=%.0fms' % ((time.monotonic() - begin) * 1000), flush=True)
    assert node_status(personal) == 'running'
    link = owner.settings_link(token)
    csrf = owner.exchange(link, personal)
    owner.request('POST', '/t/' + personal + '/settings/exchange',
                  dict(token=urllib.parse.urlsplit(link).fragment), expected=(403,))
    assert owner.post('/t/' + personal + '/settings/key', dict(provider='exa',
                      key='fixture-dummy-key', label='fixture'), csrf=csrf)['ok']
    owner.request('POST', '/t/' + personal + '/settings/key', dict(provider='exa',
                  key='fixture-dummy-key', label='fixture'), csrf=csrf, expected=(403,))
    usage = owner.rpc(token, 'tools/call', dict(name='usage', arguments={'provider':'exa'}))
    assert 'fixture' in json.dumps(usage), 'configured account absent from usage'
    passed('2/8 passkey claim, PKCE, MCP, provider account and single-use settings')

    reply, _ = control.operation('create', team, 1, plan='team')
    team_owner, member = Browser(origin), Browser(origin)
    team_owner.enroll(reply['claim_link'])
    team_token = team_owner.oauth()
    invitation = team_owner.post('/identity/team/action', dict(action='invite', value='Member'))
    member.enroll(invitation['link'])
    team_owner.post('/identity/team/action', dict(action='approve', value=member.subject))
    member.login()
    member_token = member.oauth(owner=False)
    member.connect(member_token)
    member.request('POST', '/t/' + team + '/settings/export', dict(csrf='invalid'),
                   form=True, expected=(403,))
    team_owner.login()
    csrf = team_owner.exchange(team_owner.settings_link(team_token), team)
    team_owner.export(team, csrf)
    team_owner.post('/identity/team/action', dict(action='remove', value=member.subject))
    assert member.rpc(member_token, 'tools/list', expected=(401, 403)) in (401, 403)
    passed('3/8 team enrollment, approval, owner export and immediate member revocation')

    link = owner.settings_link(token)
    team_owner.request('POST', '/t/' + team + '/settings/exchange',
                       dict(token=urllib.parse.urlsplit(link).fragment), expected=(403,))
    owner.request('GET', '/t/' + team + '/settings', expected=(403,))
    owner.request('POST', '/t/' + team + '/settings/exchange',
                  dict(token=urllib.parse.urlsplit(link).fragment), token=token, expected=(401, 403))
    child = os.fork()
    if child == 0:
        os.setgid(65534)
        os.setuid(65534)
        try:
            sock = socket.socket(socket.AF_UNIX)
            sock.settimeout(2)
            sock.connect(base + '/sockets/' + personal + '/worker.sock')
            sock.sendall(b'GET /healthz HTTP/1.1\r\nHost: worker\r\nConnection: close\r\n\r\n')
            response = sock.recv(1024)
            os._exit(1 if b'200' in response.split(b'\r\n')[0] else 0)
        except OSError:
            os._exit(0)
    assert os.waitpid(child, 0)[1] == 0, 'non-gateway socket access succeeded'
    passed('4/8 cross-tenant tokens, cookies, links and non-gateway socket access denied')

    reply, _ = control.operation('suspend', personal, 2)
    assert reply['readiness'] == 'export_only'
    assert node_status(personal) != 'running'
    owner.rpc(token, 'tools/list', expected=(403,))
    owner.login()
    owner.export(personal)
    assert container(personal, '{{ index .Config.Labels "fetchira.export" }}') == 'true'
    owner.rpc(token, 'tools/list', expected=(403,))
    assert container(personal, '{{ index .Config.Labels "fetchira.export" }}') == 'true'
    reply, resume = control.operation('resume', personal, 3)
    assert reply['readiness'] == 'ready'
    owner.connect(token)
    assert container(personal, '{{ index .Config.Labels "fetchira.export" }}') == 'false'
    assert control.operation('resume', personal, 3, request=resume)[0] == reply
    stale, _ = control.operation('suspend', personal, 2, expected=409)
    assert stale['error'] == 'stale_generation'
    notice, _ = control.operation('export-trigger', personal, 3)
    assert set(notice) == {'operation_id', 'entitlement_generation', 'readiness', 'error'}
    passed('5/8 suspension, export-only worker, resume, replay, stale generation and notification')

    old, _ = control.operation('create', unclaimed, 1)
    new, _ = control.operation('reissue-claim', unclaimed, 1)
    assert new['claim_link'] != old['claim_link']
    claimant = Browser(origin)
    claimant.request('GET', '/claim')
    claimant.request('POST', '/identity/register/start',
                     dict(voucher=urllib.parse.urlsplit(old['claim_link']).fragment), expected=(400,))
    claimant.enroll(new['claim_link'])
    passed('6/8 reissued claim invalidates old voucher and fresh voucher enrolls')

    reply, deletion = control.operation('delete', personal, 4)
    assert reply['readiness'] == 'deleted'
    assert not os.path.exists(base + '/data/tenants/' + personal)
    assert not os.path.exists(keys + '/' + personal)
    assert not os.path.exists(base + '/sockets/' + personal + '/worker.sock')
    assert not os.path.exists(base + '/repositories/' + personal)
    assert control.operation('delete', personal, 4, request=deletion)[0] == reply
    assert control.operation('delete', personal, 5)[0]['readiness'] == 'deleted'
    for action in ('create', 'resume'):
        tombstone, _ = control.operation(action, personal, 5, expected=409)
        assert tombstone['error'] == 'tombstoned'
    status = control.call('/v1/tenants/' + personal + '/status')
    assert status['readiness'] == 'deleted'
    assert set(status) == {'operation_id', 'entitlement_generation', 'readiness', 'error'}
    owner.rpc(token, 'tools/list', expected=(401, 403))
    passed('7/8 deletion removes data, sockets, keys and access; permanent tombstone and safe status')

    begin = time.monotonic()
    deadline = begin + 350
    while node_status(team) == 'running':
        assert time.monotonic() < deadline, 'idle stop deadline exceeded'
        time.sleep(1)
    print('idle-stop latency=%.1fs' % (time.monotonic() - begin), flush=True)
    team_owner.connect(team_token)
    assert node_status(team) == 'running'
    passed('8/8 five-minute idle timeout stops worker and next use wakes it')


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print('FAIL hosted journey: ' + str(error), flush=True)
        raise
