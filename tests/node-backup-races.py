import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess
import sys

binary, base, image, subuid = sys.argv[1:]
root = Path(base)
wrapper = root / 'barrier-bin'
wrapper.mkdir()
podman = shutil.which('podman')
(wrapper / 'podman').write_text('''#!/usr/bin/python3
import os,sys
mode=os.environ.get('BACKUP_BARRIER_MODE')
args=sys.argv[1:]
if (mode=='start' and 'network' in args and 'inspect' in args) or (mode=='snapshot' and args[-3:]==['node-backup','worker','snapshot']):
    with open(os.environ['BACKUP_BARRIER_READY'],'w') as f: f.write(str(os.getpid())+'\\n')
    with open(os.environ['BACKUP_BARRIER_RELEASE']) as f: f.read(1)
os.execv(os.environ['BACKUP_REAL_PODMAN'],['podman']+args)
''')
(wrapper / 'podman').chmod(0o700)
node = [binary, 'node-tenant', str(root / 'runtime.json')]
backup = [binary, 'node-backup', str(root / 'runtime.json'), str(root / 'backup.json')]
env = dict(os.environ, PATH=str(wrapper)+':'+os.environ['PATH'], BACKUP_REAL_PODMAN=podman)
children = []


def launch(args, gate=None):
    process = subprocess.Popen(args, env=gate.env if gate else env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    children.append(process)
    return process


def finish(process, success=True):
    out, err = process.communicate(timeout=120)
    assert (process.returncode == 0) == success, (process.args, process.returncode, out, err)
    return out.decode().strip()


class Gate:
    def __init__(self, name, mode):
        self.ready = root / (name+'-ready')
        self.release = root / (name+'-release')
        os.mkfifo(self.ready)
        os.mkfifo(self.release)
        self.fd = os.open(self.ready, os.O_RDWR | os.O_NONBLOCK)
        self.env = dict(env, BACKUP_BARRIER_MODE=mode, BACKUP_BARRIER_READY=str(self.ready), BACKUP_BARRIER_RELEASE=str(self.release))

    def wait(self):
        assert select.select([self.fd], [], [], 120)[0], 'barrier timed out'
        self.pid = int(os.read(self.fd, 128))

    def resume(self):
        with open(self.release, 'w') as stream:
            stream.write('x')
        os.close(self.fd)


try:
    start = Gate('start-first', 'start')
    waking = launch(node+['start', 'personal'], start)
    start.wait()
    snapshot = Gate('snapshot-after-start', 'snapshot')
    copying = launch(backup+['run', 'personal'], snapshot)
    start.resume()
    finish(waking)
    snapshot.wait()
    assert finish(launch(node+['status', 'personal'])) != 'running'
    finish(launch(node+['start', 'personal']), False)
    finish(launch(node+['stop', 'personal']))
    snapshot.resume()
    finish(copying)
    print('PASS start before fence and concurrent stop')

    snapshot = Gate('fence-first', 'snapshot')
    copying = launch(backup+['run', 'personal'], snapshot)
    snapshot.wait()
    finish(launch(node+['start', 'personal']), False)
    finish(launch(node+['stop', 'personal']))
    snapshot.resume()
    finish(copying)
    print('PASS fence before start and concurrent stop')

    snapshot = Gate('killed-backup', 'snapshot')
    copying = launch(backup+['run', 'personal'], snapshot)
    snapshot.wait()
    os.killpg(copying.pid, signal.SIGKILL)
    finish(copying, False)
    os.close(snapshot.fd)
    fence = root / 'data/tenants/.backup-fenced-personal'
    assert fence.exists()
    command = [podman, '--remote=false', '--network-config-dir', str(root/'store/networks'), '--root', str(root/'store'), '--runroot', str(root/'runstore')]
    subprocess.run(command+['run', '-d', '--name=fetchira.backup-personal', '--label=fetchira.backup=personal', '--pull=never', '--network=none', '--runtime=crun', '--uidmap=0:'+subuid+':65536', '--gidmap=0:'+subuid+':65536', '--user=10001:10001', '--entrypoint=sleep', image, '300'], check=True, stdout=subprocess.DEVNULL)
    finish(launch(backup+['run', 'personal']))
    assert not fence.exists()
    assert not (root/'data/tenants/personal/backup-stage').exists()
    assert subprocess.run(command+['container', 'exists', 'fetchira.backup-personal']).returncode == 1
    print('PASS killed backup removes surviving helper and recovers on next run')

    for name, label in [('fetchira-backup-personal', 'personal'), ('fetchira.recovery', 'recovery'), ('fetchira.backup-personal', 'wrong')]:
        subprocess.run(command+['run', '-d', '--name='+name, '--label=fetchira.backup='+label, '--pull=never', '--network=none', '--runtime=crun', '--uidmap=0:'+subuid+':65536', '--gidmap=0:'+subuid+':65536', '--user=10001:10001', '--entrypoint=sleep', image, '300'], check=True, stdout=subprocess.DEVNULL)
        finish(launch(backup+['unfence', 'personal']), name != 'fetchira.backup-personal')
        assert subprocess.run(command+['container', 'exists', name]).returncode == 0
        subprocess.run(command+['rm', '--force', name], check=True, stdout=subprocess.DEVNULL)
    print('PASS tenant reconciliation preserves worker names, recovery helpers and unexpected labels')

    restore = root / 'data/tenants/.fenced-personal'
    restore.write_text('reconciliation required\n')
    fence.write_text('reconciliation required\n')
    finish(launch(backup+['run', 'personal']), False)
    assert restore.exists()
    assert not fence.exists()
    fence.write_text('reconciliation required\n')
    finish(launch(backup+['unfence', 'personal']))
    assert not restore.exists()
    assert not fence.exists()
    status = json.loads(finish(launch(backup+['status', 'personal'])))
    assert status['recovery_warning'] is False
    success = root/'recovery/.last-success.json'
    saved = success.read_text()
    success.write_text('1')
    assert json.loads(finish(launch(backup+['status', 'personal'])))['recovery_warning'] is True
    success.write_text(saved)
    print('PASS restore fence preserved and recovery warning reported')
finally:
    for process in children:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.communicate(timeout=10)
