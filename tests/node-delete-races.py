import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import time

binary, base, gateway = sys.argv[1:]
root = Path(base)
settings = json.loads((root / 'runtime.json').read_text())
wrapper = root / 'delete-bin'
wrapper.mkdir()
podman = shutil.which('podman')
(wrapper / 'podman').write_text('''#!/usr/bin/python3
import json,os,subprocess,sys,time
from pathlib import Path
args=sys.argv[1:]
real=[os.environ['DELETE_REAL_PODMAN']]+args
root=Path(os.environ['DELETE_ROOT'])
if '--b2-hard-delete' in args:
    network=next(a.split('=',1)[1] for a in args if a.startswith('--network='))
    prefix=args[:args.index('run')]
    subprocess.run([real[0]]+prefix+['network','exists',network],check=True)
    with (root/'remote-calls').open('a') as f: f.write('purge\\n')
    if 'size' in args: print(json.dumps({'count':0}))
    sys.exit(0)
mode=os.environ['DELETE_PHASE']
if (mode=='container' and 'rm' in args and '--force' in args) or (mode in ('network','queued') and 'network' in args and 'rm' in args):
    subprocess.run(real,check=True)
    (root/'delete-ready').write_text(str(os.getpid()))
    while (root/'delete-ready').exists(): time.sleep(0.02)
    sys.exit(0)
os.execv(real[0],real)
''')
(wrapper / 'podman').chmod(0o700)
config = json.loads((root / 'backup.json').read_text())
remote = root / 'delete-remote.conf'
remote.write_text('fixture')
remote.chmod(0o600)
sock = root / 'delete.sock'
node = [binary, 'node-tenant', str(root / 'runtime.json')]
base_env = dict(os.environ, HOME=str(root / 'home'), FETCHIRA_HOME=str(root / 'fetchira-home'))
children = []


def supervisor(phase):
    env = dict(base_env, PATH=str(wrapper)+':'+os.environ['PATH'], DELETE_REAL_PODMAN=podman,
               DELETE_ROOT=str(root), DELETE_PHASE=phase, FETCHIRA_NODE_BACKUP_CONFIG=str(root / 'delete-backup.json'),
               FETCHIRA_SUPERVISOR_SOCKET=str(sock), FETCHIRA_ACTIVE_CAP="1")
    process = subprocess.Popen([binary, 'node-supervise', str(root / 'runtime.json')], env=env,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    children.append(process)
    deadline = time.monotonic()+30
    while True:
        assert process.poll() is None, process.communicate()
        try:
            with socket.socket(socket.AF_UNIX) as stream:
                stream.connect(str(sock))
            return process
        except OSError:
            assert time.monotonic() < deadline, 'supervisor did not start'
            time.sleep(0.02)


def control(tenant, action="delete"):
    code = "import socket,sys;s=socket.socket(socket.AF_UNIX);s.connect(sys.argv[1]);s.sendall((sys.argv[3]+' '+sys.argv[2]+'\\n').encode());print(s.recv(128).decode().strip())"
    process = subprocess.Popen(['runuser', '-u', gateway, '--', 'python3', '-c', code, str(sock), tenant, action],
                               env=base_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    children.append(process)
    return process


def stop(process):
    os.killpg(process.pid, signal.SIGKILL)
    process.communicate(timeout=10)
    sock.unlink(missing_ok=True)


try:
    for index, phase in enumerate(['container', 'network', 'queued']):
        tenant = str(index+1)*32
        subprocess.run(node+['create', tenant], env=base_env, check=True)
        record = json.loads((root / 'data/tenants' / tenant / 'tenant.json').read_text())
        command = [podman, '--remote=false', '--network-config-dir', str(root/'store/networks'),
                   '--root', str(root/'store'), '--runroot', str(root/'runstore')]
        subprocess.run(command+['run', '-d', '--name=fetchira-'+tenant, '--network=fetchira-net-'+str(record['slot']),
                                '--entrypoint=/bin/sleep', settings['image'], '300'], env=base_env, check=True)
        config['remotes'] = {tenant: dict(config=str(remote), destination='b2:fixture/'+tenant)}
        (root / 'delete-backup.json').write_text(json.dumps(config))
        (root / 'delete-backup.json').chmod(0o600)
        server = supervisor(phase)
        out, err = control(tenant, "resume-personal").communicate(timeout=120)
        assert out.strip() == b'provisioned', (out, err)
        assert (Path(settings['key_root']) / tenant).exists()
        assert tenant in json.loads(Path(config['registry']).read_text())['tenants']
        request = control(tenant)
        ready = root / 'delete-ready'
        deadline = time.monotonic()+120
        while not ready.exists():
            assert request.poll() is None, request.communicate()
            assert time.monotonic() < deadline, 'delete barrier timed out'
            time.sleep(0.02)
        assert (root / ('data/tenants/.delete-purged-'+tenant)).read_text() == 'purged\n'
        assert (root / 'data/tenants' / tenant / 'tenant.json').exists()
        before = (root / 'remote-calls').read_text()
        assert len(before.splitlines()) == (index+1)*4
        if phase == 'queued':
            queued = control(tenant, "start")
            time.sleep(0.5)
            assert queued.poll() is None
            ready.unlink()
            out, err = request.communicate(timeout=120)
            assert out.strip() == b'deleted', (out, err)
            out, err = queued.communicate(timeout=120)
            assert out.strip() == b'error', (out, err)
            survivor = '5'*32
            out, err = control(survivor, "create-personal").communicate(timeout=120)
            assert out.strip() == b'provisioned', (out, err)
            out, err = control(survivor, "start-export").communicate(timeout=120)
            assert out.strip() == b'running', (out, err)
            subprocess.run(node+['delete', survivor], env=base_env, check=True)
            successor = '6'*32
            out, err = control(successor, "create-personal").communicate(timeout=120)
            assert out.strip() == b'provisioned', (out, err)
            deadline = time.monotonic()+30
            while True:
                out, err = control(successor, "start-export").communicate(timeout=120)
                if out.strip() == b'running': break
                assert out.strip() == b'capacity' and time.monotonic() < deadline, (out, err)
                time.sleep(0.1)
            subprocess.run(node+['delete', successor], env=base_env, check=True)
            stop(server)
            print('PASS queued start after delete and direct deletion release active capacity')
            continue
        stop(server)
        os.kill(int(ready.read_text()), signal.SIGKILL)
        request.communicate(timeout=10)
        ready.unlink()
        server = supervisor('retry')
        out, err = control(tenant).communicate(timeout=120)
        assert out.strip() == b'deleted', (out, err)
        assert (root / 'remote-calls').read_text() == before
        assert not (root / 'data/tenants' / tenant).exists()
        assert not (Path(settings['key_root']) / tenant).exists()
        assert tenant not in json.loads(Path(config['registry']).read_text())['tenants']
        stop(server)
        print('PASS deletion resumes after '+phase+' removal without repeating remote purge')

    tenant = '7'*32
    directory = root / 'data/tenants' / tenant
    directory.mkdir()
    server = supervisor('retry')
    out, err = control(tenant).communicate(timeout=120)
    assert out.strip() == b'deleted', (out, err)
    assert not directory.exists()
    stop(server)
    directory.mkdir()
    subprocess.run(node+['delete', tenant], env=base_env, check=True)
    assert not directory.exists()
    directory.mkdir()
    subprocess.run(node+['create', '4'*32], env=base_env, check=True)
    assert not directory.exists()
    subprocess.run(node+['delete', '4'*32], env=base_env, check=True)
    print('PASS API retry, CLI retry and new allocation recover empty directories')
finally:
    ready = root / 'delete-ready'
    if ready.exists():
        try:
            os.kill(int(ready.read_text()), signal.SIGKILL)
        except ProcessLookupError:
            pass
    for process in children:
        if process.poll() is None:
            os.kill(process.pid, signal.SIGKILL)
        process.communicate(timeout=10)
