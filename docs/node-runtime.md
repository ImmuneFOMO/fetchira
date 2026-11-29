# Tenant runtime

For complete node installation, lifecycle and recovery, see the
[hosted node runbook](cloud-node.md).

The root-only runtime reads a root-owned JSON file that cannot be written by group
or others. Create its directories before use; paths must be absolute, canonical,
root-owned, and free of commas and colons. Keep data and the container store on
the encrypted node filesystem. The data filesystem must be ext4 with project
quotas enabled and mounted with `prjquota`. Keys must live on tmpfs.
Unlock and runtime startup require swap to be disabled or limited to zram and
dm-crypt devices whose `/sys/block/dm-N/dm/uuid` starts with `CRYPT-`. Swap files
and other swap devices are rejected even when the key directory is tmpfs.

```json
{
  "data_root": "/data/fetchira/tenants",
  "socket_root": "/run/fetchira/sockets",
  "key_root": "/run/fetchira/tenant-keys",
  "image": "registry.example/fetchira-api@sha256:REPLACE_WITH_64_LOWERCASE_HEX_DIGITS",
  "resolver": "1.1.1.1",
  "denylist": ["203.0.113.10", "2001:db8::10"],
  "gateway_uid": 991,
  "subuid_start": 1000000,
  "slots": 50,
  "public_url": "https://mcp.fetchira.dev",
  "podman_root": "/data/fetchira/containers",
  "podman_runroot": "/run/fetchira/containers"
}
```

Reserve a unique, unused range of `slots * 65536` host UIDs and GIDs for the
dedicated `fetchira-node` system user (`useradd --system --no-create-home
--shell /usr/sbin/nologin fetchira-node`). For this example, reserve
`fetchira-node:1000000:3276800` in both
`/etc/subuid` and `/etc/subgid`; do not give the range to `containers` or another
runtime. Both files must contain that exact entry, no other entry may overlap,
and no UID in `/etc/passwd` or GID in `/etc/group` may fall inside the range.
Load refuses a missing reservation or overlap. Rootful explicit mappings do not
require a `containers` allocation.
The runtime assigns a stable slot in root-only tenant state before provisioning.
The first create also persists `.allocation.json` with the start, slot size
(65536), and slot count. Load refuses changed parameters or a missing manifest
while tenant records exist. Do not remove or edit this state or reuse allocations
manually.

Container UID 60000 maps to the gateway host UID. The remaining container UIDs
map to the tenant's reserved range, excluding its unused offset 60000. Container
UID 10001 owns live data and the mounted key. GIDs map to the tenant's range.
Gateway UID must lie outside all tenant ranges. The worker checks peer UID 60000;
unmapped host users appear as 65534 and fail that check. The host socket directory
is gateway-owned 0700 and bounds access to the socket. Give the gateway traversal permission
on the socket root and its ancestors, without giving it write permission there.

Mapping gateway authority into the container leaves a residual risk. No setuid
path to UID 60000 exists with the read-only image, nosuid volumes, dropped
capabilities, and no-new-privileges. Any future way to assume that UID would carry gateway authority
over reachable host objects. A host-side connection broker is the stronger
future design.

Install only the tenant's exact master-key string at `<key_root>/<tenant>` before
starting it. Key issuance and wrapping belong to the key registry/control plane;
create does not generate production keys. Start changes this file to the mapped
worker UID, mode 0400, and mounts only that file read-only. Never put a wrapping
key in the tenant key directory. Test keys are disposable random strings.

```sh
fetchira node-tenant /etc/fetchira/node.json create tenant-id --plan personal
fetchira node-tenant /etc/fetchira/node.json start tenant-id
fetchira node-tenant /etc/fetchira/node.json status tenant-id
fetchira node-tenant /etc/fetchira/node.json stop tenant-id
fetchira node-tenant /etc/fetchira/node.json delete tenant-id
```

Create provisions separate live and working project quotas, including a 65,536
inode ceiling each. Live is mounted at `/data`; working is mounted at `/work`
with `nodev,nosuid,noexec` and selected by `FETCHIRA_WORK_DIR=/work` for export
snapshots and recovery. Distinct project IDs prevent hardlinks and renames between
them (EXDEV); working space cannot enlarge live storage. Start replaces the stopped container using the same explicit
mappings, so it never needs a recursive chown. Operations on each tenant take a
separate file lock. The node-wide lock protects allocation and state-file writes;
container commands for independent tenants can run concurrently. Runtime tool
commands have a 30-second deadline; expiry kills and reaps the command process. Create failures leave
allocation state reserved for operator repair rather than risking UID reuse.
Delete permanently removes both directories and the unwrapped key; callers must
apply the later lifecycle and backup-retention policy before invoking it.

Start creates the listening Unix socket on the host and passes fd 3 through
rootful Podman and crun with `--preserve-fds=1`. No socket directory is mounted.
The worker verifies that fd 3 is a listening Unix socket. It never binds or chmods
that host socket. Recreating a worker replaces the listener after stopping the
old process. Readiness remains the caller's `/healthz` responsibility.

The runtime atomically installs `deploy/node-policy/tenant.nft` when its table is
missing or was rendered from a different ruleset, such as a changed denylist,
resolver or slot count. An unchanged table keeps its flow meters across starts,
deletes and backups; a replaced table starts with empty meters. Its separate inet table runs before netavark filtering; a drop remains
final even if another table accepts. Every reserved bridge is covered, including
before provisioning. IPv6 is disabled on the tenant networks and independently
dropped in both directions by the firewall, including on hosts with global IPv6.
Only TCP 80/443 to public IPv4 addresses and UDP/TCP 53 to the configured resolver
are admitted. DNS over HTTPS remains possible through permitted TCP 443.
Destination filtering is the boundary. Host input and sibling forwarding are
dropped. All IPv6 denylist addresses are covered by the blanket IPv6 drop. Keep host forwarding enabled for
Podman's bridge NAT; no ports are published. This runtime requires Linux, crun,
rootful Podman, netavark, nftables, e2fsprogs, and util-linux. It sets project
limits directly through the kernel, without the quota package.

# Linux integration fixture

Run on a dedicated VM with the packages listed in `tests/node-sandbox.sh`. Build
the Linux binary and API image from this revision. Pass a local image archive on
the first run; the fixture creates and removes its own store. A digest reference
is also accepted when that store is already populated. The fixture refuses an
existing base directory or runtime firewall table. It mounts a sparse 7 GiB ext4
image and allocates quota files with fallocate; unwritten extents avoid writing
5 GiB of payload to the backing file. Filesystem metadata still consumes disk.

```sh
sudo env IMAGE=/data/fetchira-api.tar FETCHIRA_BIN=/data/fetchira \
  bash tests/node-sandbox.sh
```

This fixture never uses the system container store or network configuration
directory; every invocation pins both beneath its base directory. Cleanup removes its
containers, networks, firewall table, loop mount/device, temporary key directory,
store, gateway user, and its temporary `fetchira-node` user and exclusive
subuid/subgid reservation. It refuses an existing `fetchira-node` user or
reservation. No manual reservation setup is needed. A static quota probe runs
through an inherited descriptor as container UID 10001; live files are never
allocated by host root. When a metadata endpoint is reachable at
169.254.169.254:80, the fixture derives
the VPC resolver (VPC base + 2) using the host route interface and IMDSv2 VPC CIDR,
and checks host TCP 53 reachability before testing tenant denial. Metadata and
VPC resolver controls skip when metadata is absent; the host IPv6 control skips
without a global IPv6 route. Record skips and repeat on a suitable host.
It also binds a
host control listener on the fixture bridge at TCP 80. Do not run it alongside
a production runtime.

## Sleeping tenants

Run `fetchira node-supervise /etc/fetchira/runtime.json` as root with
`deploy/fetchira-node-supervisor.service`. The service stops running tenant
containers on every supervisor startup, including after a restart. Startup fails
if a tenant's stopped state cannot be confirmed. Provision tenants and keys with
`node-tenant` first. Only the supervisor should start tenants while the gateway
is running. Backups may stop a tenant under its runtime lock and durable fence;
they never restart it.

Set `FETCHIRA_SUPERVISOR_SOCKET=/run/fetchira-supervisor/control.sock` in both
services. The containing directory must be root-owned and unwritable by other
users. The root-owned socket admits only the configured `gateway_uid`, checked
using Unix peer credentials; filesystem access alone grants no authority. Its
line protocol accepts exactly `start ID`, `stop ID`, and `status ID`, each ending
with a newline. Replies are `running`, `stopped`, a runtime status, `capacity`, or
`error`. No runtime arguments or paths may be supplied through this protocol.

`FETCHIRA_ACTIVE_CAP` overrides the supervisor's active tenant cap, with a
maximum of 20. The default is floor((MemTotal − 3 GiB) / 256 MiB), bounded below
by zero. At most two starts execute concurrently; each tenant's operations are
serialized. Reservations count toward capacity while a start is in progress.
A failed start keeps its capacity until inspection confirms that the container is absent or
stopped. Unknown containers count conservatively; background reconciliation
runs separately from new starts.

In gateway socket-root mode, `FETCHIRA_SUPERVISOR_SOCKET` is required. The gateway
must be able to list the socket root so it can resume idle tracking after restart.
Authenticated, authorized member and owner settings requests can wake tenants.
Revocation and internal status probes never wake them. Four requests per tenant
may wait for readiness; the wait is bounded at ten seconds. Capacity triggers
an attempt to stop the least recently requested idle tenant. Failures return
503 with `Retry-After: 1`. A pending stop keeps the tenant unavailable even
after a request times out. Every control exchange has a deadline. Before the
first lease after gateway startup, or after an unknown stop outcome, the gateway
reconciles through the supervisor's per-tenant gate. This waits behind queued
stops before starting or reusing the worker. An absent or stopped container
already satisfies a stop request.

Set `FETCHIRA_IDLE_MINUTES` on the gateway to 5–15 (default 10). A scan every
30 seconds stops workers whose authenticated request bodies, streams, exports
and research jobs have finished and whose idle period exceeds this timeout.
Refresh work does not extend that period. After the timeout plus 60 minutes
without a gateway member request, the gateway stops the worker regardless of
its reported state, even while a request, stream, export or research job is busy.
A dedicated gateway-only `internal:status` scope grants
only `GET /internal/status`, returning `busy` and `idle_seconds`.

## Backups and restore fences

Use `fetchira node-backup RUNTIME BACKUP_CONFIG run` with the six-hour timer in
`deploy/backup/`. See [backup configuration and
recovery](../deploy/backup/README.md). Restore leaves a durable root-owned
`.fenced-ID` marker beside tenant allocations. Both direct starts and supervisor
wakes use the runtime start check and refuse it. Only `node-backup RUNTIME
BACKUP_CONFIG unfence ID` clears it after operator reconciliation. Backup
snapshots use tenant mappings and separate working-quota scratch space; root
never traverses their contents. Backup checks available working quota before
stopping, clears staging and unfences on failure, and leaves restart to the next
supervisor wake.
Interrupted backups use a separate `.backup-fenced-ID` marker. The next backup or
operator unfence removes surviving backup helpers and abandoned scratch space
before clearing that marker. This cleanup never clears a restore fence.

## Private node management

Set `FETCHIRA_NODE_CONTROL_CONFIG` in the gateway process to a JSON configuration:

```json
{
  "listen": "10.50.0.2:9443",
  "certificate": "/etc/fetchira/node.der",
  "private_key": "/run/fetchira/node.pk8",
  "client_ca": "/etc/fetchira/control-ca.der",
  "client_fingerprints": ["<64 lowercase hexadecimal SHA-256 characters>"]
}
```

The listener accepts private or loopback addresses only. Use WireGuard for node
reachability. Certificates are X.509 DER and the private key is unencrypted DER.
The control-plane PEM certificate must encode the same server leaf certificate.
Client authentication requires both a valid client chain and an explicitly
configured leaf fingerprint. TLS 1.2 and 1.3 are enabled. Connections are bounded
to 32, last at most 20 seconds, and do not support HTTP keep-alive. The API never
logs requests, links, payloads or arbitrary error messages.

The gateway stores `node.db` beside `identity.db` on encrypted storage. It records
validated operations, canonical hashes, results without vouchers, generations,
filesystem intents and permanent tombstones. SQLite attaches it to the identity
connection; the connection remains open for the gateway lifetime. Plaintext claim
links remain in memory for at most 15 minutes and replay checks the current voucher
hash. Status has only operation ID, generation, readiness and a fixed error.

Set `FETCHIRA_NODE_BACKUP_CONFIG` in the root supervisor to the existing backup
configuration path. Its gateway-only socket accepts fixed create/resume commands
for Personal and Team, delete and backup reconciliation, alongside start/stop/status. No request
can choose a path, image or command. Provisioning installs volume quotas and wrapped
tenant keys. Deletion stops the worker, removes live/working data and current keys,
purges the backup repository, removes the allocation and wrapped keys, then lets
the gateway commit the tombstone. Pending intents retry after gateway restart.

The gateway checks lifecycle state before waking a worker. Export-only admission
requires the existing fresh passkey owner export route. Suspended exports start
a separate worker mode that skips provider initialization, job recovery and
background maintenance, and serves only export and internal health/revocation
routes. It uses the same idle stop policy. Local maintenance enforces
service/deletion dates independently of the control plane. Recovery archives include
`node.db` when present. Full-node recovery marks its tenants as requiring a fresh
operation; cached replies do not authorize restored traffic. Tenant restore fences
are cleared only by explicit operator unfence after reconciliation; API resume
and maintenance clean up backup fences and return unavailable while restore-fenced. Tombstones drive removal of any
restored tenant data.
