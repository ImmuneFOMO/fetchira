#!/bin/bash
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
[[ $EUID == 0 ]] || { echo 'FAIL root required'; exit 1; }
for tool in pkill podman crun nft mkfs.ext4 mount umount losetup findmnt python3 curl useradd userdel runuser fallocate nsenter ip timeout; do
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
supervisor_pid=
gateway_pid=
listener_pid=
host_listener_pid=
mounted=false
user_created=false
runtime_created=false
p() { env HOME="$base/home" podman --remote=false --network-config-dir "$base/store/networks" --root "$base/store" --runroot "$base/runstore" "$@"; }
cleanup() {
    set +e
    if [[ -n $gateway_pid ]]; then kill "$gateway_pid" 2>/dev/null; wait "$gateway_pid" 2>/dev/null; pkill -u "$gateway" 2>/dev/null; fi
    if [[ -n $supervisor_pid ]]; then kill "$supervisor_pid" 2>/dev/null; wait "$supervisor_pid" 2>/dev/null; fi
    if [[ -n $listener_pid ]]; then kill "$listener_pid" 2>/dev/null; wait "$listener_pid" 2>/dev/null; fi
    if [[ -n $host_listener_pid ]]; then kill "$host_listener_pid" 2>/dev/null; wait "$host_listener_pid" 2>/dev/null; fi
    p rm -f fetchira-personal fetchira-team fetchira-third >/dev/null 2>&1
    p network rm fetchira-net-0 fetchira-net-1 fetchira-net-2 >/dev/null 2>&1
    p system reset --force >/dev/null 2>&1
    nft delete table inet fetchira_tenants >/dev/null 2>&1
    if [[ $mounted == true ]]; then umount "$base/data"; fi
    if [[ -n $loop ]]; then losetup -d "$loop"; fi
    if [[ $user_created == true ]]; then userdel "$gateway"; fi
    if [[ $runtime_created == true ]]; then userdel fetchira-node; fi
    rm -rf -- "$keydir" "$base"
}
trap cleanup EXIT
chmod 755 "$base"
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
mount -o nodev,nosuid,noexec,prjquota "$loop" "$base/data"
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
while any(start < end and start+196608 > begin for begin,end in used): start+=196608
print(start)
PY
)
printf 'fetchira-node:%s:196608\n' "$subuid" >> /etc/subuid
printf 'fetchira-node:%s:196608\n' "$subuid" >> /etc/subgid
python3 - "$base" "$keydir" "$IMAGE" "$gateway_uid" "$subuid" <<'PY'
import json,os,secrets,sys
base,keys,image,uid,subuid=sys.argv[1:]
for tenant in ['personal','team','third']:
    with open(keys+'/'+tenant,'x') as f: f.write(secrets.token_hex(32))
    os.chmod(keys+'/'+tenant,0o400)
settings=dict(data_root=base+'/data/tenants',socket_root=base+'/sockets',key_root=keys,image=image,resolver='1.1.1.1',denylist=['8.8.4.4'],gateway_uid=int(uid),subuid_start=int(subuid),slots=3,public_url='https://mcp.fetchira.dev',podman_root=base+'/store',podman_runroot=base+'/runstore')
with open(base+'/runtime.json','x') as f: json.dump(settings,f)
os.chmod(base+'/runtime.json',0o600)
PY
node() { env HOME="$base/home" FETCHIRA_HOME="$base/fetchira-home" "$FETCHIRA_BIN" node-tenant "$base/runtime.json" "$@"; }

node create personal --plan personal
node create team --plan team
node create third --plan personal
chmod 755 "$base/sockets"
mkdir -m 755 "$base/control"
export FETCHIRA_SUPERVISOR_SOCKET="$base/control/control.sock"
export FETCHIRA_ACTIVE_CAP=2
mkdir -m 700 "$base/bin"
cat > "$base/bin/podman" <<'SH'
#!/bin/sh
if [ -f "$FETCHIRA_TEST_ROOT/stall" ]; then
    run=false
    personal=false
    for argument in "$@"; do
        if [ "$argument" = run ]; then run=true; fi
        if [ "$argument" = fetchira-personal ]; then personal=true; fi
    done
    if [ "$run" = true ] && [ "$personal" = true ]; then
        if [ -f "$FETCHIRA_TEST_ROOT/fail-start" ]; then exit 1; fi
        "$FETCHIRA_TEST_PODMAN" "$@" || exit $?
        touch "$FETCHIRA_TEST_ROOT/entered"
        exec sleep 120
    fi
fi
if [ -f "$FETCHIRA_TEST_ROOT/stall-probe" ]; then
    inspect=false
    team=false
    for argument in "$@"; do
        if [ "$argument" = inspect ]; then inspect=true; fi
        if [ "$argument" = fetchira-team ]; then team=true; fi
    done
    if [ "$inspect" = true ] && [ "$team" = true ]; then
        touch "$FETCHIRA_TEST_ROOT/probe-entered"
        exec sleep 120
    fi
fi
exec "$FETCHIRA_TEST_PODMAN" "$@"
SH
chmod 700 "$base/bin/podman"
export FETCHIRA_TEST_ROOT="$base"
FETCHIRA_TEST_PODMAN=$(command -v podman)
export FETCHIRA_TEST_PODMAN
start_supervisor() {
    env PATH="$base/bin:$PATH" HOME="$base/home" FETCHIRA_HOME="$base/fetchira-home" "$FETCHIRA_BIN" node-supervise "$base/runtime.json" >"$base/supervisor.log" 2>&1 &
    supervisor_pid=$!
    for _ in $(seq 1 100); do
        if [[ -S $FETCHIRA_SUPERVISOR_SOCKET ]]; then return; fi
        sleep 0.1
    done
    cat "$base/supervisor.log"
    exit 1
}
start_supervisor
python3 - "$FETCHIRA_SUPERVISOR_SOCKET" "$gateway_uid" "$base/sockets" <<'PYTEST'
import concurrent.futures,json,os,socket,sys,time
control,uid,root=sys.argv[1:]
uid=int(uid)
def command(text,authorized=True):
    pid=os.fork()
    if pid==0:
        if authorized: os.setuid(uid)
        try:
            s=socket.socket(socket.AF_UNIX);s.settimeout(45);s.connect(control)
            s.sendall((text+'\n').encode());reply=s.recv(128).decode().strip()
            os._exit(0 if reply=='running' else 2)
        except (OSError,ConnectionError): os._exit(3)
    return os.waitpid(pid,0)[1]>>8
def exchange(text):
    r,w=os.pipe();pid=os.fork()
    if pid==0:
        os.close(r);os.setuid(uid)
        s=socket.socket(socket.AF_UNIX);s.settimeout(45);s.connect(control)
        s.sendall((text+'\n').encode());os.write(w,s.recv(128));os._exit(0)
    os.close(w);reply=os.read(r,128).decode().strip();os.close(r)
    assert os.waitpid(pid,0)[1]==0
    return reply
def health(tenant):
    pid=os.fork()
    if pid==0:
        os.setuid(uid)
        try:
            s=socket.socket(socket.AF_UNIX);s.settimeout(1);s.connect(root+'/'+tenant+'/worker.sock')
            s.sendall(b'GET /healthz HTTP/1.1\r\nHost: worker\r\nConnection: close\r\n\r\n')
            os._exit(0 if b'200' in s.recv(128).split(b'\r\n')[0] else 1)
        except OSError: os._exit(1)
    return os.waitpid(pid,0)[1]==0
def ready(tenant):
    deadline=time.monotonic()+10
    while time.monotonic()<deadline:
        if health(tenant): return
        time.sleep(.05)
    raise AssertionError('readiness timeout: '+tenant)
assert command('start personal',False) in (2,3)
print('PASS root peer rejected',flush=True)
with concurrent.futures.ThreadPoolExecutor() as pool:
    results=list(pool.map(exchange,['start personal','start team','start third']))
assert results.count('running')==2 and results.count('capacity')==1,results
print('PASS simultaneous starts and capacity',flush=True)
for tenant,result in zip(['personal','team','third'],results):
    if result=='running': ready(tenant);assert exchange('stop '+tenant)=='stopped'
never_started=['personal','team','third'][results.index('capacity')]
assert exchange('stop '+never_started)=='stopped'
assert exchange('start '+never_started)=='running';ready(never_started)
assert exchange('stop '+never_started)=='stopped'
print('PASS never-started tenant stops and wakes',flush=True)
for invalid in ['start ../bad','delete personal','start personal extra','start  personal']:
    assert exchange(invalid)=='error'
print('PASS narrow protocol',flush=True)
assert exchange('stop personal')=='stopped'
assert exchange('stop personal')=='stopped'
print('PASS absent or stopped container stop is idempotent',flush=True)
base=os.environ['FETCHIRA_TEST_ROOT']
open(base+'/stall','x').close()
open(base+'/fail-start','x').close()
assert exchange('start personal')=='error'
assert not os.path.exists(root+'/personal/worker.sock')
os.unlink(base+'/fail-start')
print('PASS failure before launch cleans socket',flush=True)
assert exchange('start team')=='running';ready('team')
with concurrent.futures.ThreadPoolExecutor() as pool:
    stalled=pool.submit(exchange,'start personal')
    deadline=time.monotonic()+10
    while not os.path.exists(base+'/entered'):
        assert time.monotonic()<deadline,'stalled command was not reached'
        time.sleep(.05)
    ready('personal')
    begin=time.monotonic()
    assert exchange('stop team')=='stopped'
    assert time.monotonic()-begin<10,'stop blocked behind another tenant start'
    assert exchange('start third')=='running';ready('third')
    assert stalled.result()=='error'
    assert health('personal')
    assert exchange('start team')=='capacity'
    assert exchange('stop personal')=='stopped'
    assert exchange('stop third')=='stopped'
os.unlink(base+'/stall');os.unlink(base+'/entered')
print('PASS post-launch timeout retains capacity and live socket',flush=True)
assert exchange('start team')=='running';ready('team')
open(base+'/stall-probe','x').close()
deadline=time.monotonic()+10
while not os.path.exists(base+'/probe-entered'):
    assert time.monotonic()<deadline,'background probe was not reached'
    time.sleep(.05)
begin=time.monotonic()
assert exchange('start personal')=='running';ready('personal')
assert time.monotonic()-begin<10,'start blocked behind unrelated probe'
os.unlink(base+'/stall-probe');os.unlink(base+'/probe-entered')
assert exchange('stop team')=='stopped'
assert exchange('stop personal')=='stopped'
print('PASS independent start completes during stalled probe',flush=True)
latencies=[]
for _ in range(7):
    begin=time.monotonic();assert exchange('start personal')=='running';ready('personal')
    latencies.append((time.monotonic()-begin)*1000)
    assert exchange('stop personal')=='stopped'
latencies.sort()
print('cold-start p50=%.0fms p95=%.0fms'%(latencies[len(latencies)//2],latencies[-1]),flush=True)
assert exchange('start personal')=='running';ready('personal')
print('PASS tenant left running for restart test',flush=True)
PYTEST
kill "$supervisor_pid"
wait "$supervisor_pid" || true
supervisor_pid=
rm -f "$FETCHIRA_SUPERVISOR_SOCKET"
start_supervisor
for _ in $(seq 1 100); do
    if [[ $(node status personal) != running ]]; then break; fi
    sleep .1
done
[[ $(node status personal) != running ]]
echo 'PASS restart stops strays'
mkdir -m 700 "$base/gateway-home"
chown "$gateway" "$base/gateway-home"
port=$(python3 - <<'PYPORT'
import socket
s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1]);s.close()
PYPORT
)
runuser -u "$gateway" -- env HOME="$base/gateway-home" FETCHIRA_HOME="$base/gateway-home" \
    FETCHIRA_GATEWAY=1 FETCHIRA_PUBLIC_URL=https://mcp.fetchira.dev \
    FETCHIRA_TENANT_SOCKET_ROOT="$base/sockets" FETCHIRA_IDLE_MINUTES=5 \
    FETCHIRA_BIND="127.0.0.1:$port" "$FETCHIRA_BIN" server >"$base/gateway.log" 2>&1 &
gateway_pid=$!
for _ in $(seq 1 100); do
    if curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1; then break; fi
    sleep .1
done
curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null
python3 - "$base/gateway-home/identity.db" "$port" "$base/runtime.json" "$FETCHIRA_BIN" "$base/home" "$base/fetchira-home" <<'PYIDLE'
import base64,hashlib,http.client,os,sqlite3,subprocess,sys,time
path,port,config,binary,home,fetchira_home=sys.argv[1:]
now=int(time.time())
with sqlite3.connect(path) as db:
    for tenant in ['personal','team','third']:
        token='test-session-'+tenant
        db.execute('INSERT INTO subject(id,tenant,role) VALUES (?,?,?)',('owner-'+tenant,tenant,'owner'))
        db.execute('INSERT INTO entitlement(tenant) VALUES (?)',(tenant,))
        db.execute('INSERT INTO session(hash,subject,expires,uv) VALUES (?,?,?,?)',(base64.urlsafe_b64encode(hashlib.sha256(token.encode()).digest()).decode().rstrip('='),'owner-'+tenant,now+3600,now))
def status(tenant):
    env=dict(os.environ,HOME=home,FETCHIRA_HOME=fetchira_home)
    return subprocess.check_output([binary,'node-tenant',config,'status',tenant],env=env,text=True).strip()
def request(tenant):
    client=http.client.HTTPConnection('127.0.0.1',int(port),timeout=15)
    client.request('GET','/t/'+tenant+'/settings',headers={'Cookie':'__Host-fetchira_session=test-session-'+tenant})
    response=client.getresponse();response.read();client.close()
    assert response.status==200,response.status
for tenant in ['personal','team','third']: request(tenant)
assert status('personal')!='running'
assert status('team')=='running' and status('third')=='running'
print('PASS gateway wakes and evicts oldest idle tenant at capacity',flush=True)
begin=time.monotonic()
while time.monotonic()-begin<345:
    if status('team')!='running' and status('third')!='running': break
    time.sleep(1)
else: raise AssertionError('idle stop deadline exceeded')
print('idle-stop latency=%.1fs'%(time.monotonic()-begin),flush=True)
request('personal')
print('PASS wake after idle stop',flush=True)
PYIDLE
pid=$(p inspect --format '{{.State.Pid}}' fetchira-personal)
events=/sys/fs/cgroup$(cut -d: -f3 "/proc/$pid/cgroup")/memory.events
set +e
p exec -i fetchira-personal /bin/sh <<'OOM'
v=$(head -c 314572800 /dev/zero | tr '\000' x)
test -n "$v"
OOM
oom_exit=$?
set -e
[[ $oom_exit -ne 0 ]]
oom_kills=$(awk '$1=="oom_kill" {print $2}' "$events" 2>/dev/null || :)
[[ ${oom_kills:-0} -ge 1 || $(p inspect --format '{{.State.OOMKilled}}' fetchira-personal) == true ]]
kill -KILL "$pid" 2>/dev/null || :
for _ in $(seq 1 50); do
    if [[ $(node status personal) != running ]]; then break; fi
    sleep .1
done
[[ $(node status personal) != running ]]
curl --fail --silent -H "Cookie: __Host-fetchira_session=test-session-personal" "http://127.0.0.1:$port/t/personal/settings" >/dev/null
runuser -u "$gateway" -- curl --fail --silent --unix-socket "$base/sockets/personal/worker.sock" http://worker/healthz >/dev/null
echo 'PASS 300 MiB OOM and subsequent wake'
echo 'PASS scheduler integration'
