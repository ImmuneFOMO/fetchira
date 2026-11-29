#!/bin/bash
# Debian packages: podman crun netavark nftables e2fsprogs util-linux python3 python3-cryptography curl passwd coreutils iproute2 openssl procps.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
[[ $EUID == 0 ]] || { echo 'FAIL root required'; exit 1; }
for tool in pkill podman crun nft mkfs.ext4 mount umount losetup findmnt python3 curl useradd userdel runuser fallocate nsenter ip timeout openssl; do
    command -v "$tool" >/dev/null || { echo "FAIL missing $tool; install the Debian packages listed at the top of this script"; exit 1; }
done
: "${IMAGE:?Set IMAGE to an API image digest or an image archive path}"
: "${FETCHIRA_BIN:?Set FETCHIRA_BIN to the Linux fetchira binary built from this commit}"
FETCHIRA_BIN=$(readlink -f "$FETCHIRA_BIN")
[[ -x $FETCHIRA_BIN ]] || { echo 'FAIL FETCHIRA_BIN is not executable'; exit 1; }
base=${BASE:-/data/fetchira-hosted-test}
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
    p rm -f fetchira-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa fetchira-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb fetchira-cccccccccccccccccccccccccccccccc >/dev/null 2>&1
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
trap 'echo "FAIL hosted node fixture at line $LINENO"; tail -n 30 "$base/supervisor.log" "$base/gateway.log" 2>/dev/null || true' ERR
check() {
    if "$@"; then echo "PASS $*"; else echo "FAIL $*"; exit 1; fi
}
python3 -c 'from cryptography.hazmat.primitives.asymmetric import ec' 
chmod 711 "$base"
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
mkdir -m 755 "$base/control"
mkdir -m 700 "$base/gateway-home" "$base/tls" "$base/repositories" "$base/recovery"
chown "$gateway" "$base/gateway-home"
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$base/tls/ca.key" -out "$base/tls/ca.pem" -subj /CN=fixture-ca -days 1 >/dev/null 2>&1
for name in server client; do
    openssl req -newkey rsa:2048 -nodes -keyout "$base/tls/$name.key" -out "$base/tls/$name.csr" -subj "/CN=$name" >/dev/null 2>&1
    if [[ $name == server ]]; then
        printf 'subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\n' > "$base/tls/extensions"
    else
        printf 'extendedKeyUsage=clientAuth\n' > "$base/tls/extensions"
    fi
    openssl x509 -req -in "$base/tls/$name.csr" -CA "$base/tls/ca.pem" -CAkey "$base/tls/ca.key" -CAcreateserial -out "$base/tls/$name.pem" -days 1 -extfile "$base/tls/extensions" >/dev/null 2>&1
    openssl x509 -in "$base/tls/$name.pem" -outform DER -out "$base/tls/$name.der"
done
openssl x509 -in "$base/tls/ca.pem" -outform DER -out "$base/tls/ca.der"
openssl pkcs8 -topk8 -nocrypt -in "$base/tls/server.key" -outform DER -out "$base/tls/server-key.der"
chown -R "$gateway" "$base/tls"
chmod 600 "$base/tls/"*
read -r port control_port < <(python3 - <<'PY'
import socket
sockets=[socket.socket(),socket.socket()]
for sock in sockets: sock.bind(('127.0.0.1',0))
print(*(sock.getsockname()[1] for sock in sockets))
PY
)
python3 - "$base" "$keydir" "$IMAGE" "$gateway_uid" "$subuid" "$port" "$control_port" <<'PY'
import hashlib,json,os,secrets,sys
base,keys,image,uid,subuid,port,control_port=sys.argv[1:]
def save(name, value):
    with open(base+'/'+name,'x') as f: json.dump(value,f)
    os.chmod(base+'/'+name,0o600)
settings=dict(data_root=base+'/data/tenants',socket_root=base+'/sockets',key_root=keys,image=image,resolver='1.1.1.1',denylist=[],gateway_uid=int(uid),subuid_start=int(subuid),slots=3,public_url='http://localhost:'+port,podman_root=base+'/store',podman_runroot=base+'/runstore')
save('runtime.json',settings)
with open(keys+'/wrapping.key','wb') as f: f.write(secrets.token_bytes(32))
os.chmod(keys+'/wrapping.key',0o400)
save('backup.json',dict(restic_image=image,rclone_image=image,registry=base+'/registry.json',wrapping_key=keys+'/wrapping.key',wrapping_version=1,repositories=base+'/repositories',identity_db=base+'/gateway-home/identity.db',recovery_directory=base+'/recovery',recovery_certificate=base+'/tls/client.pem',recovery_certificate_sha256=hashlib.sha256(open(base+'/tls/client.der','rb').read()).hexdigest(),openssl='/usr/bin/openssl',openssl_sha256=hashlib.sha256(open('/usr/bin/openssl','rb').read()).hexdigest()))
save('control.json',dict(listen='127.0.0.1:'+control_port,certificate=base+'/tls/server.der',private_key=base+'/tls/server-key.der',client_ca=base+'/tls/ca.der',client_fingerprints=[hashlib.sha256(open(base+'/tls/client.der','rb').read()).hexdigest()]))
os.chown(base+'/control.json',int(uid),-1)
PY
chmod 755 "$base/sockets"
export FETCHIRA_SUPERVISOR_SOCKET="$base/control/control.sock"
export FETCHIRA_NODE_BACKUP_CONFIG="$base/backup.json"
env HOME="$base/home" FETCHIRA_HOME="$base/fetchira-home" "$FETCHIRA_BIN" node-supervise "$base/runtime.json" >"$base/supervisor.log" 2>&1 &
supervisor_pid=$!
python3 - "$FETCHIRA_SUPERVISOR_SOCKET" <<'PY'
import os,sys,time
end=time.monotonic()+15
while not os.path.exists(sys.argv[1]):
    assert time.monotonic()<end,'supervisor socket deadline'
    time.sleep(.1)
PY
runuser -u "$gateway" -- env HOME="$base/gateway-home" FETCHIRA_HOME="$base/gateway-home" \
    FETCHIRA_GATEWAY=1 FETCHIRA_PUBLIC_URL="http://localhost:$port" \
    FETCHIRA_NODE_CONTROL_CONFIG="$base/control.json" FETCHIRA_IDLE_MINUTES=5 \
    FETCHIRA_TENANT_SOCKET_ROOT="$base/sockets" FETCHIRA_BIND="127.0.0.1:$port" \
    "$FETCHIRA_BIN" server >"$base/gateway.log" 2>&1 &
gateway_pid=$!
python3 - "$port" "$control_port" <<'PY'
import socket,sys,time
for port in sys.argv[1:]:
    end=time.monotonic()+20
    while True:
        try:
            with socket.create_connection(('127.0.0.1',int(port)),timeout=1): break
        except OSError:
            assert time.monotonic()<end,'gateway listener deadline'
            time.sleep(.1)
PY
check curl -fsS "http://localhost:$port/healthz"
python3 "$(dirname "$0")/journey.py" "$base" "$keydir" "$port" "$control_port" "$FETCHIRA_BIN" "$gateway_uid"
echo 'PASS hosted node end-to-end fixture'
