#!/bin/bash
# Debian packages: podman crun netavark nftables e2fsprogs util-linux python3 python3-cryptography curl passwd coreutils iproute2 gcc libc6-dev openssl.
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
base=${BASE:-/data/fetchira-backup-test}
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
supervisor_pid=
host_listener_pid=
mounted=false
user_created=false
runtime_created=false
p() { env HOME="$base/home" podman --remote=false --network-config-dir "$base/store/networks" --root "$base/store" --runroot "$base/runstore" "$@"; }
cleanup() {
    set +e
    if [[ -n $listener_pid ]]; then kill "$listener_pid" 2>/dev/null; wait "$listener_pid" 2>/dev/null; fi
    if [[ -n $host_listener_pid ]]; then kill "$host_listener_pid" 2>/dev/null; wait "$host_listener_pid" 2>/dev/null; fi
    if [[ -n $supervisor_pid ]]; then kill "$supervisor_pid" 2>/dev/null; wait "$supervisor_pid" 2>/dev/null; fi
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
# Buffered loop I/O charges the backing file cache to the writer cgroup and OOMs 256 MiB helpers.
loop=$(losetup --direct-io=on --find --show "$base/disk.img")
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
export HOME="$base/home" FETCHIRA_HOME="$base/fetchira-home"
node() { env HOME="$base/home" FETCHIRA_HOME="$base/fetchira-home" "$FETCHIRA_BIN" node-tenant "$base/runtime.json" "$@"; }
: "${RESTIC_IMAGE:?Set RESTIC_IMAGE to a restic image tar}"
: "${RCLONE_IMAGE:?Set RCLONE_IMAGE to an rclone image tar}"
p load -i "$RESTIC_IMAGE" >/dev/null
p load -i "$RCLONE_IMAGE" >/dev/null
restic=$(p images --format '{{.Repository}}@{{.Digest}}' | awk '/restic.*@sha256:/ {print; exit}')
rclone=$(p images --format '{{.Repository}}@{{.Digest}}' | awk '/rclone.*@sha256:/ {print; exit}')
[[ -n $restic && -n $rclone ]] || { echo 'FAIL missing tool image digests'; exit 1; }
mkdir -m 700 "$base/repositories" "$base/recovery" "$base/seed"
openssl req -x509 -newkey rsa:3072 -nodes -keyout "$base/offline.key" -out "$base/recovery.pem" -subj /CN=recovery -days 2 >/dev/null 2>&1
chmod 600 "$base/offline.key" "$base/recovery.pem"
node create personal --plan personal
env FETCHIRA_HOME="$base/seed" "$FETCHIRA_BIN" --finish-upgrade >/dev/null
python3 - "$base" "$keydir" "$restic" "$rclone" <<'PY'
import base64,hashlib,json,os,secrets,sqlite3,subprocess,sys
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
base,keydir,restic,rclone=sys.argv[1:]
wrapping,credential,backup=[secrets.token_bytes(32) for _ in range(3)]
def envelope(purpose,key):
    nonce=secrets.token_bytes(12)
    aad=json.dumps(['personal',purpose,1],separators=(',',':')).encode()
    return dict(tenant='personal',purpose=purpose,version=1,ciphertext=base64.b64encode(nonce+AESGCM(wrapping).encrypt(nonce,key,aad)).decode())
registry=dict(tenants=dict(personal=dict(credential=envelope('credential',credential),backup=envelope('backup',backup))))
with open(base+'/registry.json','w') as f: json.dump(registry,f)
with open(keydir+'/wrapping.key','wb') as f: f.write(wrapping)
master=base64.b64encode(credential).decode()
with open(keydir+'/personal','w') as f: f.write(master)
nonce=secrets.token_bytes(12)
secret='enc:'+base64.urlsafe_b64encode(nonce+AESGCM(hashlib.sha256(master.encode()).digest()).encrypt(nonce,b'backup-fixture-secret',None)).decode().rstrip('=')
with open(base+'/seed/fetchira.toml','w') as f: f.write('db_path = "usage.db"\n[[accounts]]\nlabel = "fixture"\nprovider = "brave"\napi_key = "'+secret+'"\n')
db=sqlite3.connect(base+'/seed/usage.db')
db.execute("INSERT INTO api_key(id,name,secret_hash,created_at) VALUES('restored','fixture','revoked-after-backup','2026-01-01')")
db.execute("INSERT INTO oauth_token(hash,kind,grant_id,expires_at,scope) VALUES('oauth','access','grant',9999999999,'mcp')")
db.execute('CREATE TABLE hosted_worker_storage (id INTEGER PRIMARY KEY CHECK(id = 1), version INTEGER NOT NULL)')
db.execute('INSERT INTO hosted_worker_storage VALUES (1, 1)')
db.execute('CREATE TABLE payload(data BLOB)')
for _ in range(300): db.execute('INSERT INTO payload VALUES(randomblob(1048576))')
db.commit();db.close()
db=sqlite3.connect(base+'/identity.db')
for sql in ["CREATE TABLE subject(id TEXT,tenant TEXT,generation INTEGER)","CREATE TABLE session(hash TEXT,subject TEXT)","CREATE TABLE recovery(hash TEXT,subject TEXT)","CREATE TABLE invitation(hash TEXT,tenant TEXT)","CREATE TABLE voucher(hash TEXT,tenant TEXT)","CREATE TABLE identity_grant(id TEXT,tenant TEXT,revoked INTEGER)","CREATE TABLE credential(id TEXT,subject TEXT,passkey TEXT)","INSERT INTO subject VALUES('owner','personal',0)","INSERT INTO session VALUES('session','owner')","INSERT INTO voucher VALUES('claim','personal')","INSERT INTO credential VALUES('passkey','owner','preserved')"]: db.execute(sql)
db.commit();db.close()
config=dict(restic_image=restic,rclone_image=rclone,registry=base+'/registry.json',wrapping_key=keydir+'/wrapping.key',wrapping_version=1,repositories=base+'/repositories',identity_db=base+'/identity.db',recovery_directory=base+'/recovery',recovery_certificate=base+'/recovery.pem',recovery_certificate_sha256=hashlib.sha256(subprocess.check_output(['openssl','x509','-in',base+'/recovery.pem','-outform','DER'])).hexdigest(),openssl='/usr/bin/openssl',openssl_sha256=hashlib.sha256(open('/usr/bin/openssl','rb').read()).hexdigest())
with open(base+'/backup.json','w') as f: json.dump(config,f)
for path in [base+'/registry.json',base+'/identity.db',base+'/backup.json',keydir+'/wrapping.key',keydir+'/personal']: os.chmod(path,0o600)
PY
uid=$((subuid+10001))
mapped() {
    p run --rm --pull=never --runtime=crun --network=none --user=10001:10001 \
        --uidmap "0:$subuid:65536" --gidmap "0:$subuid:65536" --cap-drop=ALL \
        --security-opt=no-new-privileges --log-driver=none "$@"
}
tar -cf "$base/seed.tar" -C "$base/seed" .
chmod 644 "$base/seed.tar"
mapped -v "$base/seed.tar:/seed.tar:ro" -v "$base/data/tenants/personal/live:/data:rw" --entrypoint=tar "$IMAGE" -xf /seed.tar -C /data
backup() { "$FETCHIRA_BIN" node-backup "$base/runtime.json" "$base/backup.json" "$@"; }
touch "$base/recovery/recovery-1.cms"
expiry_boundary=$(date +%s)
expiry_boundary=$((expiry_boundary - 29 * 86400 - 1))
touch "$base/recovery/recovery-$expiry_boundary.cms"
cp "$base/backup.json" "$base/backup-valid.json"
python3 - "$base/backup.json" <<'PYCONFIG'
import json,sys
path=sys.argv[1];cfg=json.load(open(path));cfg['recovery_certificate_sha256']='0'*64
with open(path,'w') as f: json.dump(cfg,f)
PYCONFIG
if backup recovery >/dev/null 2>&1; then echo 'FAIL recipient mismatch accepted'; exit 1; fi
[[ ! -e $base/recovery/recovery-1.cms && ! -e $base/recovery/recovery-$expiry_boundary.cms ]] || { echo 'FAIL expired recovery retained after failure'; exit 1; }
mv "$base/backup-valid.json" "$base/backup.json"
echo 'PASS recipient pin and recovery expiry on failure'
backup recovery
mkdir -m 700 "$base/storage-bin"
export BACKUP_STORAGE_STATE="$base/mock-remote" BACKUP_STORAGE_PODMAN
BACKUP_STORAGE_PODMAN=$(command -v podman)
cat > "$base/storage-bin/podman" <<'PYMOCK'
#!/usr/bin/python3
import json,os,pathlib,sys
args=sys.argv[1:]
if '--entrypoint=rclone' in args and '--config=/run/rclone.conf' in args:
    state=pathlib.Path(os.environ['BACKUP_STORAGE_STATE'])
    command=args[args.index('--b2-hard-delete')+1:]
    if 'b2:fixture/recovery' in command: assert '--network=host' in args
    if command[0]=='size': print(json.dumps(dict(count=int(state.exists()),bytes=0)))
    elif command[0]=='sync' and command[1]=='/repository': state.touch()
    elif command[0]=='delete': state.unlink(missing_ok=True)
    elif command[0] not in ('sync','backend'): sys.exit(1)
    sys.exit(0)
os.execv(os.environ['BACKUP_STORAGE_PODMAN'],['podman']+args)
PYMOCK
chmod 700 "$base/storage-bin/podman"
export PATH="$base/storage-bin:$PATH"
if backup run personal >/dev/null 2>&1; then echo 'FAIL missing remote accepted'; exit 1; fi
backup status personal | python3 -c 'import json,sys; assert json.load(sys.stdin)["remote_missing"]'
python3 - "$base" <<'PYREMOTE'
import json,os,sys
base=sys.argv[1]
with open(base+'/mock-rclone.conf','w') as f: f.write('[b2]\ntype = b2\n')
os.chmod(base+'/mock-rclone.conf',0o600)
with open(base+'/backup.json') as f: config=json.load(f)
config['remote_template']=dict(config=base+'/mock-rclone.conf',destination='b2:fixture/{id}')
with open(base+'/backup.json','w') as f: json.dump(config,f)
PYREMOTE
python3 "$(dirname "$0")/node-backup-races.py" "$FETCHIRA_BIN" "$base" "$IMAGE" "$subuid"
backup run personal
[[ $(node status personal) != running ]] || { echo 'FAIL backup restarted worker'; exit 1; }
[[ ! -e $base/data/tenants/.backup-fenced-personal && ! -e $base/data/tenants/.fenced-personal && ! -e $base/data/tenants/personal/backup-stage ]] || { echo 'FAIL backup left scratch or fence'; exit 1; }
echo 'PASS dense 300 MiB database fits working quota and worker stays stopped'
mv "$base/repositories/personal" "$base/repositories/saved-personal"
if backup run personal >"$base/missing-repository.log" 2>&1; then echo 'FAIL remote history overwritten'; exit 1; fi
[[ ! -e $base/repositories/personal ]] || { echo 'FAIL replacement repository initialized'; exit 1; }
mv "$base/repositories/saved-personal" "$base/repositories/personal"
echo 'PASS missing local repository preserves remote history'

node create team --plan team
chmod 711 "$base" "$base/sockets"
export FETCHIRA_SUPERVISOR_SOCKET="$base/control.sock"
FETCHIRA_ACTIVE_CAP=1 "$FETCHIRA_BIN" node-supervise "$base/runtime.json" >"$base/supervisor.log" 2>&1 &
supervisor_pid=$!
python3 - "$FETCHIRA_SUPERVISOR_SOCKET" <<'PYWAIT'
import os,sys,time
end=time.monotonic()+10
while not os.path.exists(sys.argv[1]):
    if time.monotonic()>end: raise SystemExit('FAIL supervisor socket unavailable')
PYWAIT
control() {
    runuser -u "$gateway" -- python3 - "$FETCHIRA_SUPERVISOR_SOCKET" "$1" <<'PYCONTROL'
import socket,sys
s=socket.socket(socket.AF_UNIX);s.settimeout(60);s.connect(sys.argv[1]);s.sendall((sys.argv[2]+'\n').encode());print(s.makefile().readline().strip())
PYCONTROL
}
[[ $(control 'start personal') == running ]] || { echo 'FAIL supervisor start'; exit 1; }
backup run personal
[[ $(node status personal) != running ]] || { echo 'FAIL backup restarted active tenant'; exit 1; }
[[ $(control 'status personal') != running ]] || { echo 'FAIL supervisor stale status'; exit 1; }
[[ $(control 'start team') == running ]] || { echo 'FAIL released capacity unavailable'; exit 1; }
[[ $(control 'start personal') == capacity ]] || { echo 'FAIL supervisor exceeded cap'; exit 1; }
[[ $(control 'stop team') == stopped ]] || { echo 'FAIL stop team'; exit 1; }
printf 'fixture fence\n' > "$base/data/tenants/.fenced-personal"
[[ $(control 'start personal') == error ]] || { echo 'FAIL fenced wake accepted'; exit 1; }
backup unfence personal
[[ $(control 'start-export personal') == running ]] || { echo 'FAIL export worker start'; exit 1; }
[[ $(p inspect --format '{{ index .Config.Labels "fetchira.export" }}' fetchira-personal) == true ]] || { echo 'FAIL export worker mode'; exit 1; }
[[ $(control 'start personal') == running ]] || { echo 'FAIL wake after unfence'; exit 1; }
[[ $(p inspect --format '{{ index .Config.Labels "fetchira.export" }}' fetchira-personal) == false ]] || { echo 'FAIL ordinary worker mode after export'; exit 1; }
[[ $(control 'stop personal') == stopped ]] || { echo 'FAIL stop personal'; exit 1; }
kill "$supervisor_pid"
wait "$supervisor_pid" || true
supervisor_pid=
node delete team
rm -f "$base/data/tenants/.tenant-team.lock"
echo 'PASS backup releases supervisor capacity and fenced wakes retry'

node start personal
mapped -v "$base/data/tenants/personal/working:/work:rw" --entrypoint=fallocate "$IMAGE" -l 300M /work/full
if backup run personal >/dev/null 2>&1; then echo 'FAIL insufficient quota accepted'; exit 1; fi
[[ ! -e $base/data/tenants/.backup-fenced-personal && ! -e $base/data/tenants/.fenced-personal && ! -e $base/data/tenants/personal/backup-stage ]] || { echo 'FAIL quota rejection left scratch or fence'; exit 1; }
mapped -v "$base/data/tenants/personal/working:/work:rw" --entrypoint=rm "$IMAGE" /work/full
[[ $(node status personal) == running ]] || { echo 'FAIL quota rejection stopped worker'; exit 1; }
node stop personal
echo 'PASS insufficient working quota rejected before stop'
printf 'db_path = "unsupported.db"\n' > "$base/invalid.toml"
chmod 644 "$base/invalid.toml"
mapped -v "$base/invalid.toml:/invalid.toml:ro" -v "$base/data/tenants/personal/live:/data:rw" --entrypoint=cp "$IMAGE" /invalid.toml /data/fetchira.toml
if backup run personal >/dev/null 2>&1; then echo 'FAIL invalid snapshot accepted'; exit 1; fi
[[ ! -e $base/data/tenants/.backup-fenced-personal && ! -e $base/data/tenants/.fenced-personal && ! -e $base/data/tenants/personal/backup-stage ]] || { echo 'FAIL snapshot failure left scratch or fence'; exit 1; }
mapped -v "$base/seed.tar:/seed.tar:ro" -v "$base/data/tenants/personal/live:/data:rw" --entrypoint=tar "$IMAGE" -xf /seed.tar -C /data ./fetchira.toml
node start personal
node stop personal
echo 'PASS snapshot failure cleans staging and leaves worker startable'

backup status personal
python3 - "$base/seed/usage.db" <<'PY'
import sqlite3,sys
db=sqlite3.connect(sys.argv[1]);db.execute("UPDATE api_key SET revoked=1");db.commit();db.close()
PY
tar -cf "$base/revoked.tar" -C "$base/seed" usage.db
chmod 644 "$base/revoked.tar"
mapped -v "$base/revoked.tar:/seed.tar:ro" -v "$base/data/tenants/personal/live:/data:rw" --entrypoint=tar "$IMAGE" -xf /seed.tar -C /data
archive=$(find "$base/recovery" -name '*.cms' -print -quit)
openssl cms -decrypt -binary -inform DER -in "$archive" -inkey "$base/offline.key" -out "$keydir/recovery.tar"
chmod 600 "$keydir/recovery.tar"
mkdir -m 700 "$base/data/tenants/personal/backup-stage"
chown "$uid:$uid" "$base/data/tenants/personal/backup-stage"
mapped -v "$base/data/tenants/personal/backup-stage:/stage:rw" --entrypoint=touch "$IMAGE" /stage/leftover
node delete personal
rm -f "$base/registry.json" "$base/identity.db" "$keydir/personal"
find "$base/data/tenants" -maxdepth 1 -type f -name '.*' -delete
rmdir "$base/data/tenants"
mkdir -m 700 "$base/data/tenants"
cp "$base/backup.json" "$base/backup-before-expiry.json"
python3 - "$base/backup.json" "$base/mock-rclone.conf" <<'PYEXPIRY'
import json,sys
path=sys.argv[1];config=json.load(open(path))
config['recovery_remote']=dict(config=sys.argv[2],destination='b2:fixture/recovery')
with open(path,'w') as f: json.dump(config,f)
PYEXPIRY
touch "$BACKUP_STORAGE_STATE"
backup expire
[[ ! -e $BACKUP_STORAGE_STATE ]] || { echo 'FAIL remote expiry without tenants'; exit 1; }
mv "$base/backup-before-expiry.json" "$base/backup.json"
echo 'PASS remote archive expiry without tenant allocations'
backup recover "$keydir/recovery.tar"
node create personal --plan personal
if node start personal >/dev/null 2>&1; then echo 'FAIL recovered tenant was not fenced'; exit 1; fi
backup restore personal latest
mapped -v "$base/data/tenants/personal/live:/data:ro" --entrypoint=tar "$IMAGE" -cf - -C /data . > "$base/restored.tar"
python3 - "$base" "$keydir" "$uid" <<'PY'
import base64,hashlib,io,json,os,sqlite3,sys,tarfile,tempfile,tomllib
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
base,keydir,uid=sys.argv[1:]
with tarfile.open(base+'/restored.tar') as archive:
    members={m.name.removeprefix('./'):m for m in archive.getmembers() if m.isfile()}
    assert all(m.uid==10001 for m in members.values())
    cfg=tomllib.loads(archive.extractfile(members['fetchira.toml']).read().decode())
    with open(base+'/checked.db','wb') as f: f.write(archive.extractfile(members['usage.db']).read())
db=sqlite3.connect(base+'/checked.db')
assert db.execute('PRAGMA integrity_check').fetchone()==('ok',)
assert db.execute('SELECT count(*) FROM api_key').fetchone()==(0,)
assert db.execute('SELECT count(*) FROM oauth_token').fetchone()==(0,)
registry=json.load(open(base+'/registry.json'))
record=registry['tenants']['personal']['credential']
raw=base64.b64decode(record['ciphertext'])
key=AESGCM(open(keydir+'/wrapping.key','rb').read()).decrypt(raw[:12],raw[12:],b'["personal","credential",1]')
master=base64.b64encode(key)
raw=base64.urlsafe_b64decode(cfg['accounts'][0]['api_key'][4:]+'===')
assert AESGCM(hashlib.sha256(master).digest()).decrypt(raw[:12],raw[12:],None)==b'backup-fixture-secret'
with open(keydir+'/personal','wb') as f: f.write(master)
os.chmod(keydir+'/personal',0o400)
identity=sqlite3.connect(base+'/identity.db')
assert identity.execute('SELECT count(*) FROM session').fetchone()==(0,)
assert identity.execute('SELECT count(*) FROM credential').fetchone()==(1,)
PY
echo 'PASS clean-node identity, registry, ownership, integrity and credential recovery'
backup unfence personal
node start personal
chmod 711 "$base" "$base/sockets"
healthy=false
for _ in {1..20}; do
    if runuser -u "$gateway" -- curl --silent --fail --unix-socket "$base/sockets/personal/worker.sock" http://localhost/healthz >/dev/null; then
        healthy=true
        break
    fi
    sleep 1
done
[[ $healthy == true ]] || { echo 'FAIL restored worker never became healthy'; exit 1; }
node stop personal
echo 'PASS worker starts after unfence'
node delete personal
node create personal --plan personal
find "$base/repositories/personal/data" -type f -exec sh -c 'printf corrupt > "$1"' sh {} \;
if backup restore personal latest >/dev/null 2>&1; then echo 'FAIL corrupt archive accepted'; exit 1; fi
mapped -v "$base/data/tenants/personal/live:/data:ro" --entrypoint=sh "$IMAGE" -c 'find /data -mindepth 1 -print -quit | xargs -r false'
echo 'PASS corrupt archive refused and live volume untouched'
mapped -v "$base/data/tenants/personal/restore-stage:/stage:rw" --entrypoint=/usr/local/bin/fetchira "$IMAGE" node-backup worker clear
rmdir "$base/data/tenants/personal/restore-stage"
backup purge personal
backup purge personal
[[ ! -e $base/repositories/personal ]] || { echo 'FAIL purge retained repository'; exit 1; }
if backup restore personal latest >/dev/null 2>&1; then echo 'FAIL purged archive restored'; exit 1; fi
echo 'PASS idempotent purge prevents restore'
python3 "$(dirname "$0")/node-delete-races.py" "$FETCHIRA_BIN" "$base" "$gateway"
