#!/bin/bash
# Debian packages: podman crun netavark nftables e2fsprogs util-linux python3 curl passwd coreutils iproute2 gcc libc6-dev.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
[[ $EUID == 0 ]] || { echo 'FAIL root required'; exit 1; }
for tool in podman crun nft mkfs.ext4 mount umount losetup findmnt python3 curl useradd userdel runuser fallocate nsenter ip timeout gcc; do
    command -v "$tool" >/dev/null || { echo "FAIL missing $tool; install the Debian packages listed at the top of this script"; exit 1; }
done
: "${IMAGE:?Set IMAGE to an API image digest or an image archive path}"
: "${FETCHIRA_BIN:?Set FETCHIRA_BIN to the Linux fetchira binary built from this commit}"
FETCHIRA_BIN=$(readlink -f "$FETCHIRA_BIN")
[[ -x $FETCHIRA_BIN ]] || { echo 'FAIL FETCHIRA_BIN is not executable'; exit 1; }
base=${BASE:-/data/fetchira-node-test}
[[ $base == /* && ! -e $base ]] || { echo 'FAIL BASE must be a new absolute directory'; exit 1; }
if nft list table inet fetchira_tenants >/dev/null 2>&1; then
    echo 'FAIL existing fetchira firewall; use a dedicated test VM'
    exit 1
fi
mkdir -p "$(dirname "$base")"
mkdir -m 700 "$base"
keydir=$(mktemp -d /run/fetchira-sandbox.XXXXXX)
gateway=fsbox$RANDOM
loop=
listener_pid=
host_listener_pid=
mounted=false
user_created=false
runtime_created=false
p() { env HOME="$base/home" podman --remote=false --network-config-dir "$base/store/networks" --root "$base/store" --runroot "$base/runstore" "$@"; }
cleanup() {
    set +e
    if [[ -n $listener_pid ]]; then kill "$listener_pid" 2>/dev/null; wait "$listener_pid" 2>/dev/null; fi
    if [[ -n $host_listener_pid ]]; then kill "$host_listener_pid" 2>/dev/null; wait "$host_listener_pid" 2>/dev/null; fi
    p rm -f fetchira-personal fetchira-team >/dev/null 2>&1
    p network rm fetchira-net-0 fetchira-net-1 >/dev/null 2>&1
    p system reset --force >/dev/null 2>&1
    nft delete table inet fetchira_tenants >/dev/null 2>&1
    if [[ $mounted == true ]]; then umount "$base/data"; fi
    if [[ -n $loop ]]; then losetup -d "$loop"; fi
    if [[ $user_created == true ]]; then userdel "$gateway"; fi
    if [[ $runtime_created == true ]]; then userdel fetchira-node; fi
    rm -rf -- "$keydir" "$base"
}
trap cleanup EXIT
mkdir -m 700 "$base/store" "$base/runstore" "$base/data" "$base/home" "$base/fetchira-home" "$base/sockets"
if [[ -f $IMAGE ]]; then
    p load -i "$IMAGE"
    IMAGE=$(p images --format '{{.Repository}}@{{.Digest}}' | awk '/@sha256:/ {print; exit}')
fi
[[ $IMAGE =~ ^[^@]+@sha256:[a-f0-9]{64}$ ]] || { echo 'FAIL image must have a digest'; exit 1; }
p image inspect "$IMAGE" >/dev/null || { echo "FAIL image unavailable in $base/store; use IMAGE=/path/api.tar on first run"; exit 1; }
truncate -s 7G "$base/disk.img"
loop=$(losetup --find --show "$base/disk.img")
mkfs.ext4 -q -O quota,project -E quotatype=prjquota "$loop"
mount -o nodev,nosuid,noexec,prjquota,discard "$loop" "$base/data"
mounted=true
mkdir -m 700 "$base/data/tenants"
useradd --system --no-create-home --shell /usr/sbin/nologin "$gateway"
user_created=true
gateway_uid=$(id -u "$gateway")
if getent passwd fetchira-node >/dev/null || grep -q '^fetchira-node:' /etc/subuid /etc/subgid; then
    echo 'FAIL existing fetchira-node reservation; use a dedicated test VM'
    exit 1
fi
useradd --system --no-create-home --shell /usr/sbin/nologin fetchira-node
runtime_created=true
subuid=$(python3 - <<'PY'
used=[]
for path in ['/etc/subuid','/etc/subgid']:
    with open(path) as f:
        for line in f:
            parts=line.strip().split(':')
            if len(parts)==3: used.append((int(parts[1]),int(parts[1])+int(parts[2])))
for path in ['/etc/passwd','/etc/group']:
    with open(path) as f:
        for line in f:
            value=int(line.split(':')[2]);used.append((value,value+1))
start=1000000
while any(start < end and start+131072 > begin for begin,end in used): start+=131072
print(start)
PY
)
printf 'fetchira-node:%s:131072\n' "$subuid" >> /etc/subuid
printf 'fetchira-node:%s:131072\n' "$subuid" >> /etc/subgid
python3 - "$base" "$keydir" "$IMAGE" "$gateway_uid" "$subuid" <<'PY'
import json,os,secrets,sys
base,keys,image,uid,subuid=sys.argv[1:]
for tenant in ['personal','team']:
    with open(keys+'/'+tenant,'x') as f: f.write(secrets.token_hex(32))
    os.chmod(keys+'/'+tenant,0o400)
settings=dict(data_root=base+'/data/tenants',socket_root=base+'/sockets',key_root=keys,image=image,resolver='1.1.1.1',denylist=['8.8.4.4'],gateway_uid=int(uid),subuid_start=int(subuid),slots=2,public_url='https://mcp.fetchira.dev',podman_root=base+'/store',podman_runroot=base+'/runstore')
with open(base+'/runtime.json','x') as f: json.dump(settings,f)
os.chmod(base+'/runtime.json',0o600)
PY
node() { env HOME="$base/home" FETCHIRA_HOME="$base/fetchira-home" "$FETCHIRA_BIN" node-tenant "$base/runtime.json" "$@"; }
failures=0
check() {
    local label=$1
    shift
    if "$@"; then echo "PASS $label"; else echo "FAIL $label"; failures=$((failures+1)); fi
    sync
}
reservation_rejected() {
    python3 - "$FETCHIRA_BIN" "$base" "$1" <<'PYCODE'
import json,os,subprocess,sys
binary,base,case=sys.argv[1:]
config=base+'/runtime.json'
original=open(config).read()
settings=json.loads(original)
paths=['/etc/subuid','/etc/subgid']
reservations={path:open(path).read() for path in paths}
try:
    if case=='changed':
        settings['subuid_start']+=1
        settings['slots']=1
        with open(config,'w') as f: json.dump(settings,f)
    for path in paths:
        lines=[line for line in reservations[path].splitlines() if not line.startswith('fetchira-node:')]
        if case!='missing':
            lines.append(f"fetchira-node:{settings['subuid_start']}:{settings['slots']*65536}")
        if case=='overlap': lines.append(f"fetchira-node:{settings['subuid_start']+1}:1")
        with open(path,'w') as f: f.write('\n'.join(lines)+'\n')
    env=dict(os.environ,HOME=base+'/home',FETCHIRA_HOME=base+'/fetchira-home')
    result=subprocess.run([binary,'node-tenant',config,'create','validation-probe'],env=env,capture_output=True,text=True)
    expected={'missing':'missing fetchira-node subordinate ID reservation','overlap':'overlaps another subordinate ID reservation','changed':'tenant allocation parameters changed'}[case]
    assert result.returncode!=0 and expected in result.stderr,result.stderr
    assert not os.path.exists(settings['data_root']+'/validation-probe')
finally:
    with open(config,'w') as f: f.write(original)
    for path,text in reservations.items():
        with open(path,'w') as f: f.write(text)
PYCODE
}
check 'load rejects missing reservation' reservation_rejected missing
check 'load rejects overlapping reservation' reservation_rejected overlap
node create personal --plan personal
node create team --plan team
check 'load rejects changed subuid start with tenant records' reservation_rejected changed
start=$(date +%s%N)
node start personal
socket=$base/sockets/personal/worker.sock
# Gateway traversal is granted only through the fixture ancestors.
chmod 711 "$base" "$base/sockets"
ready() { runuser -u "$gateway" -- curl -fsS --max-time 1 --unix-socket "$socket" http://worker/healthz >/dev/null; }
for ((i=0;i<100;i++)); do if ready 2>/dev/null; then break; fi; sleep 0.1; done
check 'gateway healthz' ready
printf 'cold-start to healthz: %s ms\n' "$((($(date +%s%N)-start)/1000000))"
pid_a=$(p inspect --format '{{.State.Pid}}' fetchira-personal)
nsenter -t "$pid_a" -n python3 - <<'PYCODE'
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as stream:
    for _ in range(200): stream.sendto(b'fixture', ('1.1.1.1', 53))
PYCODE
nft -a list set inet fetchira_tenants tenant_flows > "$base/meter-before"
grep -q '10.200.0.2' "$base/meter-before"
meter_handle=$(head -n 2 "$base/meter-before" | tail -n 1)
node start team
nft -a list set inet fetchira_tenants tenant_flows > "$base/meter-after"
check 'another start preserves exhausted flow meter' test "$meter_handle" = "$(head -n 2 "$base/meter-after" | tail -n 1)"
check 'another start preserves tenant flow bucket' grep -q '10.200.0.2' "$base/meter-after"
python3 - "$base/runtime.json" <<'PYDENY'
import json,sys
path=sys.argv[1];cfg=json.load(open(path));cfg['denylist'].append('9.9.9.9')
with open(path,'w') as f: json.dump(cfg,f)
PYDENY
node start team
denylist_applied() { nft list set inet fetchira_tenants control4 | grep -q '9.9.9.9'; }
check 'changed denylist replaces firewall table' denylist_applied
refused() { ! runuser -u nobody -- curl -fsS --max-time 2 --unix-socket "$socket" http://worker/healthz >/dev/null 2>&1; }
check 'other host user denied' refused
unmapped_refused() { ! curl -fsS --max-time 2 --unix-socket "$socket" http://worker/healthz >/dev/null 2>&1; }
check 'unmapped root peer rejected' unmapped_refused
pid_a=$(p inspect --format '{{.State.Pid}}' fetchira-personal)
pid_b=$(p inspect --format '{{.State.Pid}}' fetchira-team)
cat > "$base/probe.c" <<'C'
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

static int allocate(const char *path, off_t bytes) {
    int fd = open(path, O_CREAT | O_EXCL | O_NOFOLLOW | O_WRONLY, 0600);
    if (fd < 0) return errno;
    int result = posix_fallocate(fd, 0, bytes);
    close(fd);
    return result;
}

int main(int argc, char **argv) {
    if (argc < 2 || getuid() != 10001) return 1;
    if (!strcmp(argv[1], "symlink")) {
        if (symlink(argv[2], "/data/overflow")) return 1;
        int result = allocate("/data/overflow", 4096);
        unlink("/data/overflow");
        return result == EEXIST ? 0 : 1;
    }
    if (!strcmp(argv[1], "adversarial")) {
        if (allocate("/data/source", 4096)) return 1;
        int fd = open("/data/source", O_RDONLY | O_NOFOLLOW);
        struct fsxattr original, changed;
        if (fd < 0 || ioctl(fd, FS_IOC_FSGETXATTR, &original)) return 1;
        changed = original;
        changed.fsx_projid++;
        if (!ioctl(fd, FS_IOC_FSSETXATTR, &changed)) return 1;
        close(fd);
        fd = open("/data", O_RDONLY | O_DIRECTORY | O_NOFOLLOW);
        if (fd < 0 || ioctl(fd, FS_IOC_FSGETXATTR, &original)) return 1;
        if (!(original.fsx_xflags & FS_XFLAG_PROJINHERIT)) return 1;
        changed = original;
        changed.fsx_xflags &= ~FS_XFLAG_PROJINHERIT;
        if (!ioctl(fd, FS_IOC_FSSETXATTR, &changed)) return 1;
        close(fd);
        int linked = link("/data/source", "/work/linked");
        int link_error = errno;
        int moved = rename("/data/source", "/work/moved");
        int move_error = errno;
        unlink("/data/source");
        return linked == -1 && moved == -1 && link_error == EXDEV && move_error == EXDEV ? 0 : 1;
    }
    if (argc != 3) return 1;
    off_t limit = strtoll(argv[2], NULL, 10);
    if (!strcmp(argv[1], "hold")) return allocate("/data/held", limit - 8*1024*1024);
    int result = allocate("/data/fill", limit - 8*1024*1024);
    if (!result) result = allocate("/data/overflow", 16*1024*1024) == EDQUOT ? 0 : 1;
    unlink("/data/fill");
    unlink("/data/overflow");
    return result;
}
C
gcc -static -Wall -Wextra -Werror -O2 -o "$base/probe" "$base/probe.c"
tenant_probe() { p exec --user 10001:10001 --preserve-fds=1 "fetchira-$1" /proc/self/fd/3 "${@:2}" 3< "$base/probe"; }
quota_check() {
    python3 - "$base/data/tenants/$1/working" "$2" <<'PYCODE'
import errno,os,sys
path,limit=sys.argv[1],int(sys.argv[2])
directory=os.open(path,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW)
uid=os.fstat(directory).st_uid
os.setgroups([]); os.setgid(uid); os.setuid(uid)
files=[]
try:
    for name,size in [('fill',limit-8*1024*1024),('overflow',16*1024*1024)]:
        fd=os.open(name,os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW|os.O_WRONLY,0o600,dir_fd=directory)
        files.append(name)
        try:
            try: os.posix_fallocate(fd,0,size)
            except OSError as e:
                assert name=='overflow' and e.errno==errno.EDQUOT,e
            else: assert name=='fill','quota did not enforce EDQUOT'
        finally: os.close(fd)
finally:
    for name in files: os.unlink(name,dir_fd=directory)
PYCODE
}
for tenant in personal team; do
    limit=536870912
    if [[ $tenant == team ]]; then limit=2147483648; fi
    check "$tenant live EDQUOT" tenant_probe "$tenant" quota "$limit"
    check "$tenant working EDQUOT" quota_check "$tenant" "$limit"
    check "$tenant project attributes and working isolation" tenant_probe "$tenant" adversarial
done
independent() {
    local tenant=$1 limit=$2 result=0
    tenant_probe "$tenant" hold "$limit" || return 1
    python3 - "$base/data/tenants/$tenant/working" <<'PYCODE' || result=1
import os,sys
directory=os.open(sys.argv[1],os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW)
uid=os.fstat(directory).st_uid
os.setgroups([]); os.setgid(uid); os.setuid(uid)
fd=os.open('independent',os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW|os.O_WRONLY,0o600,dir_fd=directory)
try: os.posix_fallocate(fd,0,64*1024*1024)
finally:
    os.close(fd)
    os.unlink('independent',dir_fd=directory)
PYCODE
    p exec "fetchira-$tenant" /bin/rm /data/held || result=1
    return "$result"
}
check 'personal working quota independent of full live' independent personal 536870912
check 'team working quota independent of full live' independent team 2147483648
printf 'host sentinel unchanged\n' > "$base/sentinel"
check 'tenant symlink rejected without changing host sentinel' tenant_probe personal symlink "$base/sentinel"
check 'host sentinel unchanged' python3 - "$base/sentinel" <<'PYCODE'
import os,sys
assert open(sys.argv[1]).read()=='host sentinel unchanged\n'
assert os.stat(sys.argv[1]).st_size==24
PYCODE
check 'live and working use distinct projects' python3 - "$base/data/tenants" <<'PY'
import fcntl,os,struct,sys
ids=[]
for tenant in ['personal','team']:
    for area in ['live','working']:
        fd=os.open(f'{sys.argv[1]}/{tenant}/{area}',os.O_RDONLY)
        attrs=fcntl.ioctl(fd,0x801c581f,bytes(28))
        ids.append(struct.unpack('IIIII8s',attrs)[3]);os.close(fd)
assert len(set(ids))==4
PY
check 'sibling files and socket absent' p exec fetchira-personal /bin/sh -c 'test ! -e /data/../team/live && test ! -e /run/sockets/team/worker.sock && test ! -e /run/secrets/team'
check 'separate PID namespaces' python3 - "$pid_a" "$pid_b" <<'PY'
import os,sys
assert os.readlink('/proc/'+sys.argv[1]+'/ns/pid') != os.readlink('/proc/'+sys.argv[2]+'/ns/pid')
PY
check 'immutable executable and root filesystem' p exec fetchira-personal /bin/sh -c '! echo x >> /usr/local/bin/fetchira && ! touch /rootfs-write && cp /usr/bin/true /data/probe && ! /data/probe && rm /data/probe'
check 'nested user namespace denied' p exec fetchira-personal /bin/sh -c 'command -v unshare && ! unshare -U true'
check 'nested user and network namespaces denied' p exec fetchira-personal /bin/sh -c 'command -v unshare && ! unshare -Un true'
check 'security and resource limits' python3 - "$pid_a" <<'PY'
import os,sys
pid=sys.argv[1]
status=dict(line.split(':',1) for line in open('/proc/'+pid+'/status') if ':' in line)
assert int(status['CapEff'],16)==0
assert int(status['NoNewPrivs'])==1
assert int(status['Seccomp'])==2
limits=open('/proc/'+pid+'/limits').read()
assert any('Max open files' in l and '1024' in l for l in limits.splitlines())
assert any('Max core file size' in l and '0' in l for l in limits.splitlines())
group=open('/proc/'+pid+'/cgroup').read().strip().split('::')[1]
root='/sys/fs/cgroup'+group
for name,value in [('pids.max','64'),('memory.max','268435456'),('memory.swap.max','0'),('memory.low','134217728')]:
    assert open(root+'/'+name).read().strip()==value,name
quota,period=map(int,open(root+'/cpu.max').read().split()); assert quota==period
mounts=open('/proc/'+pid+'/mountinfo').read().splitlines()
assert any(l.split()[4]=='/' and 'ro' in l.split()[5].split(',') for l in mounts)
assert any(' /tmp ' in l and 'size=32768k' in l and all(v in l for v in ['nosuid','nodev','noexec']) for l in mounts)
assert any(' /work ' in l and all(v in l for v in ['nosuid','nodev','noexec']) for l in mounts)
assert any(' /data ' in l and all(v in l for v in ['nosuid','nodev','noexec']) for l in mounts)
PY
sibling=$(p inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' fetchira-team)
nsenter -t "$pid_b" -n python3 -c 'import socket; s=socket.socket(); s.bind(("0.0.0.0",80)); s.listen(); exec("while True:\n c,a=s.accept(); c.close()")' &
listener_pid=$!
check 'sibling listener reachable in its namespace' nsenter -t "$pid_b" -n python3 - "$sibling" <<'PYCODE'
import socket,sys,time
for attempt in range(50):
    try:
        with socket.create_connection((sys.argv[1],80),0.2): break
    except OSError: time.sleep(0.1)
else: raise AssertionError('sibling control listener unavailable')
PYCODE
python3 -c 'import socket; s=socket.socket(); s.bind(("10.200.0.1",80)); s.listen(); exec("while True:\n c,a=s.accept(); c.close()")' &
host_listener_pid=$!
check 'host listener reachable from host control' python3 - <<'PYCODE'
import socket,time
for attempt in range(50):
    try:
        with socket.create_connection(('10.200.0.1',80),0.2): break
    except OSError: time.sleep(0.1)
else: raise AssertionError('host control listener unavailable')
PYCODE
if python3 -c "import socket; socket.create_connection(('169.254.169.254',80),2).close()" 2>/dev/null; then
check 'metadata service reachable from host control' python3 - <<'PYCODE'
import socket
with socket.create_connection(('169.254.169.254',80),2): pass
PYCODE
private_dns=$(python3 - <<'PYCODE'
import ipaddress,json,subprocess,urllib.request
route=json.loads(subprocess.check_output(['ip','-j','-4','route','get','169.254.169.254']))[0]
mac=open('/sys/class/net/'+route['dev']+'/address').read().strip()
http=urllib.request.build_opener(urllib.request.ProxyHandler({}))
root='http://169.254.169.254/latest/'
request=urllib.request.Request(root+'api/token',method='PUT',headers={'X-aws-ec2-metadata-token-ttl-seconds':'60'})
with http.open(request,timeout=3) as response: token=response.read().decode()
request=urllib.request.Request(root+'meta-data/network/interfaces/macs/'+mac+'/vpc-ipv4-cidr-block',headers={'X-aws-ec2-metadata-token':token})
with http.open(request,timeout=3) as response: network=ipaddress.ip_network(response.read().decode())
assert ipaddress.ip_address(route['prefsrc']) in network
print(network.network_address+2)
PYCODE
)
check 'private VPC resolver reachable from host control' python3 - "$private_dns" <<'PYCODE'
import socket,sys
with socket.create_connection((sys.argv[1],53),2): pass
PYCODE
check 'private VPC resolver blocked for tenant' nsenter -t "$pid_a" -n python3 - "$private_dns" <<'PYCODE'
import socket,sys
try:
    socket.create_connection((sys.argv[1],53),2).close()
except OSError: pass
else: raise AssertionError('private resolver reachable')
PYCODE
else
    echo 'SKIP metadata and VPC resolver controls: no metadata service on this host'
fi
if ip -6 route get 2606:4700:4700::1111 >/dev/null 2>&1; then
check 'host has global IPv6 route control' python3 - <<'PYCODE'
import ipaddress,json,subprocess
addresses=json.loads(subprocess.check_output(['ip','-j','-6','addr','show','scope','global']))
assert any(ipaddress.ip_address(a['local']).is_global for interface in addresses for a in interface.get('addr_info',[]))
subprocess.run(['ip','-6','route','get','2606:4700:4700::1111'],check=True,stdout=subprocess.DEVNULL)
PYCODE
else
    echo 'SKIP host IPv6 control: no global IPv6 route'
fi
for pid in "$pid_a" "$pid_b"; do
    check 'tenant has no IPv6 addresses or routes' nsenter -t "$pid" -n python3 - <<'PYCODE'
import json,subprocess
addresses=json.loads(subprocess.check_output(['ip','-j','-6','addr','show']))
assert not any(interface.get('addr_info') for interface in addresses)
assert not json.loads(subprocess.check_output(['ip','-j','-6','route','show','table','all']))
PYCODE
done
check 'public HTTPS and destination policy' nsenter -t "$pid_a" -n python3 - "$sibling" <<'PY'
import socket,ssl,sys
with socket.create_connection(('1.1.1.1',443),5) as s:
    with ssl.create_default_context().wrap_socket(s,server_hostname='one.one.one.one') as tls:
        tls.sendall(b'GET / HTTP/1.0\r\nHost: one.one.one.one\r\n\r\n'); assert tls.recv(16).startswith(b'HTTP/')
blocked=['10.0.0.1','172.16.0.1','192.168.0.1','100.64.0.1','127.0.0.1','169.254.1.1','169.254.169.254','168.63.129.16','::1','fe80::1','fc00::1','fd00:ec2::254','2606:4700:4700::1111','8.8.4.4',sys.argv[1],'10.200.0.1']
for host in blocked:
    try:
        with socket.create_connection((host,80),0.3): pass
    except OSError: continue
    raise AssertionError('reachable blocked address '+host)
PY
check 'DNS restricted to fixed resolver' nsenter -t "$pid_a" -n python3 - <<'PY'
import socket
query=bytes.fromhex('123401000001000000000000076578616d706c6503636f6d0000010001')
for address,allowed in [('1.1.1.1',True),('8.8.8.8',False)]:
    s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.settimeout(2);s.sendto(query,(address,53))
    try: data=s.recv(4096);assert allowed and data[:2]==query[:2]
    except TimeoutError: assert not allowed
    finally:s.close()
PY
# shellcheck disable=SC2016
timeout 15 env HOME="$base/home" podman --remote=false --network-config-dir "$base/store/networks" --root "$base/store" --runroot "$base/runstore" exec fetchira-personal /bin/sh -c 'i=0; while [ "$i" -lt 100 ]; do /bin/sleep 3 & i=$((i+1)); done; wait' >/dev/null 2>&1 || true
check 'PID exhaustion bounded' python3 - "$pid_a" <<'PYCODE'
import sys
pid=sys.argv[1]
group=open('/proc/'+pid+'/cgroup').read().strip().split('::')[1]
root='/sys/fs/cgroup'+group
assert int(open(root+'/pids.current').read())<=64
assert int(open(root+'/pids.events').read().split()[1])>0
PYCODE
check 'host and sibling responsive after PID exhaustion' p exec fetchira-team /bin/true
kill "$host_listener_pid"
wait "$host_listener_pid" 2>/dev/null || true
host_listener_pid=
node stop personal
node start personal
for ((i=0;i<100;i++)); do if ready 2>/dev/null; then break; fi; sleep 0.1; done
check 'stable ownership after restart' ready
kill "$listener_pid"
wait "$listener_pid" 2>/dev/null || true
listener_pid=
node delete personal
node delete team
[[ $failures == 0 ]]
