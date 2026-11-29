# Hosted node operator runbook

This runbook covers the Linux node, its gateway, tenant workers, storage and
recovery. The hosted service is **isolated and encrypted**. The operator and
host root can access unlocked keys and running tenant data. This is not a claim
that the operator cannot decrypt it.

The control plane is deployed separately. Its implementation and installation
are outside this repository. Do not put its credentials or customer claim links
in this repository.

## What runs here

The public reverse proxy forwards HTTPS to the unprivileged gateway. The gateway
handles passkeys, OAuth, admission and routing to one isolated worker per tenant.
It stores `identity.db`, `usage.db` and `node.db` under `FETCHIRA_HOME` on encrypted
storage. It runs no tenant providers. See [gateway identity](gateway.md).

The root supervisor owns provisioning, key installation, worker starts and
stops. It accepts a bounded protocol over a Unix socket and authenticates the
gateway by peer UID. Podman and crun run workers with explicit, disjoint user
namespace mappings. Each worker gets its own live and working volumes, one
credential key and an inherited listening socket. Host root remains trusted.

LUKS2 protects the node data disk. A separate key host supplies disk and wrapping
keys over mTLS at boot. Wrapped tenant credential keys and backup passwords live
in the registry on that disk. Restic encrypts tenant backups; a separate recovery
archive contains identity, the wrapped-key registry and `node.db` when present.
Only the public recovery certificate is installed here. Its private key stays
offline. See [node keys](node-keys.md) and [backup configuration](../deploy/backup/README.md).

## Host prerequisites

Use a dedicated Linux host. The integration fixtures target Debian. Install
Podman, crun, netavark, nftables, e2fsprogs, util-linux, cryptsetup, OpenSSL 3 or
later, CA certificates and WireGuard. Fixture dependencies also include Python 3,
python3-cryptography, curl, passwd, coreutils, iproute2, gcc and libc6-dev;
`node-scheduler.sh` additionally uses `pkill`. The runtime sets project quotas
directly; it does not require the quota package.

Require cgroup v2 with delegated CPU, memory and PID controllers, user namespaces,
bridge networking and NAT, nftables, device-mapper/LUKS2, ext4 project quotas,
loop devices for fixtures, and root-owned tmpfs under `/run`. Keep IPv4 forwarding
enabled for Podman NAT. Workers have no published ports.

Set `net.netfilter.nf_conntrack_max=262144` in `/etc/sysctl.d/90-fetchira.conf`
and apply it with `sysctl --system` after loading `nf_conntrack`. The firewall
limits new forwarded flows to 20/second with a 40-packet burst per tenant source.
A separate concurrent connection ceiling admits at most 256 active connections
per tenant source; the meter's 120-second timeout only expires idle meter entries.
Size conntrack as maximum running tenants × (creation rate × TCP TIME_WAIT
lifetime + burst + concurrent ceiling), plus gateway and host headroom. With
20 tenants and the default 120-second TIME_WAIT timeout, this is
20 × (20 × 120 + 40 + 256) = 53,920 entries before host headroom. The concurrent
ceiling bounds long-lived established flows independently of their timeout.
Recalculate this budget if changing the cap, limits or conntrack timeouts,
including other closing-state or UDP timeouts longer than TCP TIME_WAIT.

Create a locked gateway service user `fetchira`, and the dedicated reservation
user `fetchira-node`. The gateway UID must equal `gateway_uid` in runtime JSON.
Reserve an unused range of `slots * 65536` IDs in both `/etc/subuid` and
`/etc/subgid`. With `subuid_start=1000000` and `slots=50`, each file needs exactly:

```text
fetchira-node:1000000:3276800
```

Check for overlaps first. No other subordinate allocation or host UID/GID may
intersect it. Do not reassign these IDs after tenants exist. `.allocation.json`
locks the start, slot size and count. Never edit or remove it to bypass a failure.

## Storage and boot unlock

Provision the key host and node certificates using the exact JSON shapes in
[node keys](node-keys.md). Route the node to the unlock host over WireGuard and
restrict the listener to the node. The key host checks the client CA, exact
client leaf and source IP. The node checks server CA, DNS name and exact server
leaf. The vault copy is JSON with `node`, positive `version`, and standard-base64
`disk` and `wrapping` values, each decoding to 32 bytes.

Install `deploy/node-unlock.service`; its output is
`/run/fetchira-unlock/keys`, containing binary `disk.key`, binary `wrapping.key`
and ASCII `version`. The output must not already exist. Its parent must be
canonical root-owned tmpfs and unwritable by other users. No keys are cached on
disk. Disable swap or use only zram or dm-crypt swap (a device-mapper UUID
starting with `CRYPT-`). Unlock and runtime startup reject other swap devices,
including swap files. Startup must stop when unlock fails.

These are operator commands, not an installation script. Replace `/dev/DEVICE`
with a dedicated device after checking its identity. `create` can format a blank
device; do not use it against a disk whose data must be preserved.

```sh
fetchira node-unlock fetch /etc/fetchira/unlock.json /run/fetchira-unlock/keys
sudo deploy/node-storage.sh create /dev/DEVICE fetchira-data /data /run/fetchira-unlock/keys/disk.key
sudo deploy/node-storage.sh open /dev/DEVICE fetchira-data /data /run/fetchira-unlock/keys/disk.key
```

Run fetch as root. Use `create` only for initial provisioning and `open` for
subsequent boots. The script requires LUKS2 with ext4 inside, and mounts with
`nodev,nosuid,prjquota`. It refuses signatures on a non-LUKS device, a nonempty
mount directory and a mapper belonging to another device. Existing LUKS2 is not
reformatted. Keep tenant data, Podman storage, gateway state, registry, local
repositories and ciphertext recovery archives under `/data/fetchira`.

Manual unlock uses the same vault file, without the key host:

```sh
fetchira node-unlock manual node-1 /secure/node-keys.json /run/fetchira-unlock/keys
```

The node name must match the vault file. Stop dependent services before retrying
unlock during the same boot; remove the old output only after those services
stop. The supplied unit fetches keys but does not open or mount the disk. Provide
local mount orchestration using `node-storage.sh open`. The unit orders before
`data.mount`; adjust that for another mount. Storage, supervisor and gateway
units need `Requires=node-unlock.service` and `After=node-unlock.service`, plus
ordering after the encrypted mount. These dependencies are not supplied in the
generic supervisor or hosted units.

Losing the original disk requires a new LUKS volume, vault keys, recovery archive
and remote tenant repositories. Disk encryption alone is not a backup.

## Network boundaries

Use WireGuard for private control-plane and unlock-host reachability. Peer and
route provisioning is an operator responsibility. Expose public HTTP only
through the reverse proxy; bind the gateway to loopback. Do not proxy the node
management listener. Preserve Authorization and the exact MCP, OAuth and
well-known paths, disable buffering and caching for streaming responses, and
set the public HTTPS origin explicitly. See [hosted proxy setup](hosted.md).

The runtime installs `deploy/node-policy/tenant.nft` before each worker start.
All reserved bridges are covered. Host input, sibling forwarding, all tenant
IPv6, private/link-local/shared IPv4, metadata addresses, multicast/reserved
ranges, configured denylist IPv4 and local host destinations are dropped.
Only public IPv4 TCP 80/443 and UDP/TCP 53 to `resolver` are allowed. Return
traffic must be established or related. DNS over HTTPS remains possible.
Use a public IPv4 resolver; a private resolver is blocked before the DNS allow.
Put control and unlock destinations in `denylist`, including any public
addresses. The policy protects tenant traffic; it is not a host ingress firewall.

## Install gateway and supervisor

Build the Linux binary and browser-free image from the intended revision using
`Dockerfile.api`. Install the binary at `/usr/local/bin/fetchira` for node units;
the generic `deploy/fetchira.service` instead executes
`/var/lib/fetchira/fetchira server`. Install a matching binary there or adapt its
`ExecStart`. Load the API, restic and rclone images into the runtime's configured
Podman store before starting. All runtime invocations use `--pull=never`.
An image reference must be an untagged repository followed by `@sha256:` and
64 lowercase hexadecimal digits. Tags, including tag-plus-digest, are refused.
No production image digest is supplied by this runbook.

Use `/etc/fetchira/runtime.json` with the complete example in
[node runtime](node-runtime.md). Set `data_root`, `socket_root`, `key_root`,
`image`, `resolver`, `denylist`, `gateway_uid`, `subuid_start`, `slots`,
`public_url`, `podman_root` and `podman_runroot`; unknown fields are rejected.
Create the directories first. They must be absolute, canonical, root-owned and
unwritable by group or others, without commas, colons or newlines in their paths.
`key_root` must be tmpfs. Give the gateway read/traversal access to `socket_root`
and traversal access to its ancestors. Keep tenant data and the container store
private. Each tenant socket directory is gateway-owned 0700 and its socket 0600.

Install `deploy/fetchira-node-supervisor.service` and set the following in its
service environment:

```text
FETCHIRA_SUPERVISOR_SOCKET=/run/fetchira-supervisor/control.sock
FETCHIRA_NODE_BACKUP_CONFIG=/etc/fetchira/backup.json
```

Its runtime JSON argument is `/etc/fetchira/runtime.json`. The supervisor runs
as root and stops all workers on startup. Do not start workers independently
while the gateway is running. `FETCHIRA_ACTIVE_CAP` optionally lowers or selects
the active cap, always clamped to 20. The default is
`floor((MemTotal - 3 GiB) / 256 MiB)`, bounded from zero to 20.

Start from `deploy/fetchira.service` and `deploy/hosted.env.example` for the
gateway. Apply local unit overrides: the generic unit hardcodes
`FETCHIRA_HOME=/var/lib/fetchira` and permits writes there only. Set the home and
`ReadWritePaths` to `/data/fetchira/gateway`, keep that directory owned by the
gateway, and add the unlock/mount and supervisor dependencies. Use these process
settings, matching the runtime's `public_url` and `socket_root`:

```text
FETCHIRA_GATEWAY=1
FETCHIRA_PUBLIC_URL=https://mcp.fetchira.dev
FETCHIRA_HOME=/data/fetchira/gateway
FETCHIRA_BIND=127.0.0.1:7879
FETCHIRA_TENANT_SOCKET_ROOT=/run/fetchira/sockets
FETCHIRA_SUPERVISOR_SOCKET=/run/fetchira-supervisor/control.sock
FETCHIRA_IDLE_MINUTES=10
FETCHIRA_NODE_CONTROL_CONFIG=/etc/fetchira/node-control.json
FETCHIRA_SELF_UPDATE=0
```

The environment file alone cannot override the generic unit's explicit home
setting. Keep configuration secrets outside git. Protect root configuration
files with mode 0600. The gateway must be able to read its control configuration
and TLS files; give only that service the necessary access. Never give it the
wrapping key or Podman control. The supervisor installs per-tenant key files on
create/resume; worker environment and mounts are generated by the runtime.

## Private node management API

`FETCHIRA_NODE_CONTROL_CONFIG` enables a separate HTTPS listener in the gateway:

```json
{
  "listen": "10.50.0.2:9443",
  "certificate": "/etc/fetchira/node.der",
  "private_key": "/run/fetchira/node.pk8",
  "client_ca": "/etc/fetchira/control-ca.der",
  "client_fingerprints": ["REPLACE_WITH_64_LOWERCASE_HEXADECIMAL_CHARACTERS"]
}
```

Use X.509 DER certificates and an unencrypted DER private key (PKCS#8 is suitable).
This listener accepts private or loopback addresses only. Client authentication
requires a valid chain and an enrolled exact leaf SHA-256 fingerprint. Obtain
the fingerprint from the DER certificate, not its PEM text:

```sh
sha256sum /etc/fetchira/node.der
```

Register with the control plane: the private node URL with its certificate DNS
name, the server leaf certificate pin, the client CA, and the allowed client
leaf fingerprints. The control plane must validate server name, chain and
validity as well as the exact leaf pin. It may hold the same server leaf in PEM.
No registration CLI or control-plane setup is provided here.

Certificates are loaded at gateway startup; there is no hot reload. For client
rotation under the same CA, enroll both fingerprints, restart, switch the client,
then remove the old fingerprint and restart. Coordinate server-leaf/pin and CA
changes with the control plane during a maintenance window. The server config
has one client CA file; do not assume an overlapping CA bundle is supported.
Use separate certificates for the unlock service and management listener.

The implemented API uses `POST /v1/operations/{action}` and
`GET /v1/tenants/{tenant_id}/status`. Actions are `create`, `suspend`, `resume`,
`delete`, `export-trigger`, `reissue-claim`. JSON requests are limited to 16 KiB;
unknown fields and unsupported actions are refused. Authenticated connections are capped at 32 after the TLS handshake. Connections
time out after 20 seconds, including the handshake, and do not keep alive.

```json
{
  "tenant_id": "0123456789abcdef0123456789abcdef",
  "plan_id": "personal",
  "operation_id": "fedcba9876543210fedcba9876543210",
  "entitlement_generation": 1,
  "effective_at": 1800000000,
  "service_until": 1801209600,
  "delete_at": 1801814400,
  "backup_deadline": 1804406400,
  "trial_ends_at": 1801209600
}
```

All fields are required; the four end dates may be null. IDs are 32 lowercase
hex characters; generation is a positive signed 64-bit integer. Dates are Unix
seconds, with service end <= deletion <= backup deadline when provided. A trial
must be Personal with trial end equal to service end. Duration policy is supplied
by the control plane; the node does not invent a trial or grace period.

Replies contain `operation_id`, `entitlement_generation`, `readiness`, `error`,
and only when appropriate `claim_link`. Readiness is `provisioning`, `unclaimed`,
`ready`, `export_only` or `deleted`. Fixed errors are `invalid_request`,
`unauthorized`, `not_found`, `conflict`, `stale_generation`, `tombstoned`,
`already_claimed`, `capacity_unavailable` and `unavailable`. Retry transient 503
and transport failures with the same operation ID and identical request.
Changed content with a reused operation ID conflicts. Lower generations are
rejected; permanent tombstones dominate cached replies and newer generations.
Delete against a tombstone records and returns `deleted` for a fresh operation
ID; other actions return `tombstoned`. Reused IDs still require identical content.
Status exposes no tenant contents and does not certify final backup purge.

## Tenant lifecycle and limits

The product plans are `personal`, `team` and `confidential-request`. The last is
a request path, not a provisionable node plan. Only Personal and Team are accepted
by the runtime/API. There are no prices here.

| Entitlement | Calls/minute | Burst | In flight | Live + working storage | Seats |
| --- | ---: | ---: | ---: | --- | ---: |
| Personal | 30 | 2 | 2 | 0.5 + 0.5 GiB | 1 |
| Team | 60 | 2 | 2 shared | 2 + 2 GiB | 5 |
| 14-day Personal trial | 10 | 1 | 1 | 0.5 + 0.5 GiB | 1 |

Trial also has a 200-call UTC-day limit. Each volume has a 65,536-inode ceiling.
Working space cannot enlarge live storage. Workers have a 128 MiB memory
reservation, a 256 MiB hard limit with no extra swap allowance, one CPU and
64 PIDs. These are not different per-plan memory allocations.

Create provisions only the placed tenant and no identity. The owner claims a
15-minute single-use fragment-only voucher with a passkey. Reissue invalidates
the previous voucher and is allowed only while unclaimed. Treat claim links as
secrets; never log them. `resume` applies current entitlements, installs keys and
enables execution, including for an unclaimed tenant. A downgrade to Personal
requires removing other active members.

At service expiry or suspend, execution stops and only fresh-passkey owner
export remains available. The export worker skips provider initialization and
background work. `export-trigger` records an owner notification, returning no
export payload or credential. Policy is a 7-day grace period followed by live
deletion, with residual backups kept at most 30 days. Supply the dates from the
control plane; local maintenance enforces them even if it is unreachable.
Deletion removes live/working data, current keys and the tenant repository
including remote versions before acknowledging `deleted`. Durable filesystem
intents retry after restart. Do not replace API deletion with `node-tenant delete`:
the low-level command does not implement the gateway lifecycle or backup policy.

Idle stop is configurable to 5–15 minutes with `FETCHIRA_IDLE_MINUTES`, default
10, scanned every 30 seconds. Authenticated work, streams, exports and research
jobs delay idle stop. Refresh work does not extend it. At idle timeout plus
60 minutes without a gateway member request, the worker is stopped even if busy.
Authorized demand wakes through the supervisor. Four requests per tenant may
wait up to ten seconds for readiness; failures return 503 and `Retry-After: 1`.
Only two starts run concurrently. Capacity may evict an idle worker.

## Backups, retention and fences

Use the complete `/etc/fetchira/backup.json` shape in the
[backup README](../deploy/backup/README.md). Set `wrapping_key` to
`/run/fetchira-unlock/keys/wrapping.key` and `wrapping_version` to the unlocked
version. Set `registry`, `repositories`, `identity_db` and `recovery_directory`
on encrypted storage. Pin `restic_image` and `rclone_image` by digest, and preload
them in the same configured Podman store. Pin `/usr/bin/openssl` with
`openssl_sha256` and the RSA public recovery certificate with
`recovery_certificate_sha256` (SHA-256 of its DER encoding).

Configure `remote_template` for API-created tenants, optional per-tenant
`remotes` overrides, and a separate `recovery_remote` for production. Each is
`{ "config": "/absolute/private/rclone.conf", "destination": "b2:eu-backups/{id}" }`;
only the template substitutes `{id}` with the tenant ID. The config's remote
must be named `b2`. Use a B2 EU account and a bucket-scoped application key.
Overrides can use credentials restricted to an individual tenant's destination.
Use separate recovery credentials. Missing tenant remotes fail backup runs and
appear as `remote_missing` in status. An absent local repository with existing
remote history refuses initialization: restore or copy the remote first.
These paths and bucket names are operator-selected examples.

Restic uses a local encrypted repository mirrored through rclone. Helpers inherit
tenant mappings, quotas and firewall policy, mounting only scoped credentials.
Recovery upload and expiry use the host network without requiring a tenant
allocation or mounting tenant files. Install the schedule:

```sh
sudo install -m 644 deploy/backup/fetchira-node-backup.service /etc/systemd/system/
sudo install -m 644 deploy/backup/fetchira-node-backup.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo install -m 644 deploy/backup/fetchira-node-archive-expiry.service /etc/systemd/system/
sudo install -m 644 deploy/backup/fetchira-node-archive-expiry.timer /etc/systemd/system/
sudo systemctl enable --now fetchira-node-backup.timer fetchira-node-archive-expiry.timer
```

The timer runs at 00:00, 06:00, 12:00 and 18:00 UTC and catches missed runs.
Add local storage/unlock dependencies to the backup service too. The RPO target
is 6 hours; alert on failed or missed runs. RTO target is 4 hours; verify it with
a timed restore drill. Neither target is a measured guarantee supplied by code.

A backup checks working quota, fences and gracefully stops the worker, then makes
a consistent SQLite snapshot in mapped scratch space. It clears scratch and its
backup fence on failure. It never restarts the worker; next demand wakes it.
Snapshot downtime depends on volume size. Root does not walk tenant contents.

Restic retention is `forget --group-by= --keep-within=2d
--keep-within-daily=30d --prune`. These windows are relative to the newest
snapshot, so they alone do not enforce wall-clock expiry of stale repositories.
Local ciphertext warns at 80% of a 2 GiB Personal or 8 GiB Team budget; this is
not a quota or automatic deletion threshold. Hidden B2 versions are excluded
from that byte count. Monitor actual bucket usage separately.

Recovery archives older than 29 days are removed locally and remotely by the
independent hourly expiry timer and before recovery attempts. Expiry requires no
tenant allocation and can remove all archives. Production requires a B2 lifecycle
rule on the recovery prefix: hide 27 days after upload, delete 1 day after hiding
and cancel unfinished large files after 1 day. B2 runs lifecycle rules daily, so
these values keep remote copies under 30 days even while the node is down. Local
copies on a stopped node are removed by the first expiry run after it starts.
Monitor failed expiry. `recovery_warning` is true if no
archive has succeeded or the last success is over 24 hours old. Investigate
before remaining archives expire. Freeze registry rotation during recovery
snapshot creation. The archive uses CMS AES-256-GCM and never includes the
offline private key or vault wrapping key.

Purge uses `--b2-hard-delete`, scoped `backend cleanup-hidden` and
`backend cleanup -o=max-age=0s`, then verifies `size --b2-versions --json` is empty.
Real B2 permissions, multipart cleanup, prefix isolation, repeated purge and
all-version absence still require validation against a disposable real bucket.
Do not claim final erasure from local tests or enable storage retention policies
that prevent these deletions.

Restore leaves `.fenced-ID`; wake and direct start refuse it. A backup instead
uses `.backup-fenced-ID`, automatically reconciled by the next backup or explicit
unfence. Operator unfence removes restore protection and must follow entitlement
and deletion reconciliation. API resume does not clear a restore fence.

```sh
fetchira node-backup /etc/fetchira/runtime.json /etc/fetchira/backup.json status TENANT
fetchira node-backup /etc/fetchira/runtime.json /etc/fetchira/backup.json run
fetchira node-backup /etc/fetchira/runtime.json /etc/fetchira/backup.json restore TENANT latest
fetchira node-backup /etc/fetchira/runtime.json /etc/fetchira/backup.json unfence TENANT
```

Run these as root. Replace `TENANT` with the actual ID. Do not unfence solely
because restore completed.

## Restore drill on a clean node

Use a disposable node isolated from customer traffic. Record the start time and
last successful backup time to test the 4-hour RTO and 6-hour RPO.

1. Install the same binary and digest-pinned images, kernel prerequisites,
   reservations and runtime configuration. Unlock vault keys into tmpfs and
   create/open a fresh LUKS volume. Configure remote repositories and recovery
   credentials. Keep the gateway stopped and public traffic disabled. The
   destination identity, registry and `node.db` must be absent; do not delete
   existing state just to satisfy this check.
2. Retrieve the recovery CMS ciphertext. Decrypt it offline with the recovery
   private key, and transfer only the decrypted tar onto root-only node tmpfs.
   Do not copy the private recovery key to the node. Run the import as root:

   ```sh
   fetchira node-backup /etc/fetchira/runtime.json /etc/fetchira/backup.json recover /run/fetchira-unlock/recovery.tar
   ```

   The importer validates the registry with the vault wrapping key, invalidates
   sessions, recovery codes, invitations and vouchers, revokes grants and advances
   generations. Passkeys remain. It fences identity tenants. `node.db`, when
   restored, requires fresh operations before traffic; cached success is not
   authorization. The imported `node.db` is root-created; give the gateway
   ownership before start (using the configured gateway account):

   ```sh
   sudo chown fetchira:fetchira /data/fetchira/gateway/identity.db /data/fetchira/gateway/node.db
   ```

   Omit `node.db` only for an older archive that did not contain it.
3. Provision fresh tenant allocations with the correct current plan using
   `node-tenant RUNTIME create TENANT --plan personal` (or `team`). Preserve the
   recovered registry. Restore each tenant with `node-backup RUNTIME CONFIG
   restore TENANT latest`. Remote data is copied back when configured. Restore
   validates entry types and SQLite, clears worker authentication state and leaves
   the tenant fenced. Failed restore or `restore-empty` requires repair before
   proceeding. Restore the credential key from the recovered registry; the root
   supervisor's fixed resume operation installs it without generating a replacement.
4. Reconcile each tenant with current control-plane generation, entitlement,
   membership and permanent tombstones while public traffic remains blocked.
   Bring up the supervisor and private gateway listener only for this process.
   Run `fetchira-cloud resync <node>` after recovery to bump each tenant's
   generation and resend its current action with a fresh operation.
   A restored deleted tenant must be removed, never unfenced. A fresh API resume
   may return unavailable while restore-fenced; after verifying the desired
   state, run the explicit operator unfence and retry that same operation.
   Confirm provider credentials remain recoverable and old sessions, tokens,
   keys and claim links fail. Remove plaintext recovery tar from tmpfs.
5. Test an authorized wake, owner export, a new backup, private status and delete
   on synthetic data. Confirm a restart does not bypass fences or tombstones.
   Record elapsed time, recovered snapshot age and failures before enabling
   customer traffic. The fixtures below exercise clean recovery without using
   a real remote bucket; repeat remote recovery with a disposable B2 prefix.

## Purchased-node acceptance and capacity

Run fixtures only on a dedicated test VM. A privileged development container is
also usable with delegated cgroup v2, nested Podman, loop devices, device-mapper,
mounts and nftables available. A normal unprivileged container is insufficient.
Never run these alongside a production runtime: they allocate users, subordinate
IDs, networks and loop filesystems. They refuse an existing runtime firewall or
reservation. Provide Linux binaries and same-architecture image archives.

```sh
sudo env IMAGE=/data/api.tar FETCHIRA_BIN=/data/fetchira bash tests/node-sandbox.sh
sudo env IMAGE=/data/api.tar FETCHIRA_BIN=/data/fetchira bash tests/node-scheduler.sh
sudo env IMAGE=/data/api.tar RESTIC_IMAGE=/data/restic.tar RCLONE_IMAGE=/data/rclone.tar FETCHIRA_BIN=/data/fetchira bash tests/node-backup.sh
sudo bash tests/node-storage.sh
```

`node-sandbox.sh` checks namespace isolation, quota boundaries, key/socket access
and network policy. Metadata and private VPC resolver controls skip when metadata
is absent; host IPv6 controls skip without a global IPv6 route. Record each skip
and repeat on a host with those facilities before claiming that coverage.
`node-scheduler.sh` checks wake, idle/capacity and concurrency behavior.
`node-backup.sh` invokes `node-backup-races.py` and `node-delete-races.py` inside
its prepared environment; do not run these helpers standalone against production.
The storage fixture is destructive only to its disposable loop device.

Measure cold start and first successful authenticated response, stopped-worker
wake latency, idle stop at 5/10/15 minutes, memory peaks under concurrent work,
and backup downtime. Provision about 50 synthetic tenants with the expected plan
mix; management provisioning caps allocations at `min(slots, 50)` and checks free
storage against live-plus-working reservations. This does not mean 50 workers
run concurrently: the active cap is at most 20, with two simultaneous starts.
Measure queued requests and 503s at that cap. Include gateway, supervisor, page
cache, local backups and image storage in capacity measurements. The 50-tenant
target and latency/memory acceptance numbers require measurement on the purchased
hardware; this repository does not supply those results.

## Logging and monitoring contract

Do not enable payload capture or log Authorization, cookies, request/response
bodies, exports, provider credentials, claim fragments or decrypted archives.
Hosted workers disable payload debug capture. Worker containers use
`--log-driver=none`. Node management returns fixed errors and does not log request
bodies, links or arbitrary error text. Keep reverse-proxy access logs free of
secrets. Synthetic reviewer credentials also belong outside logs.

Operators can inspect service exits/restarts and private readiness, runtime
`node-tenant RUNTIME status TENANT`, management status, cgroup memory/CPU/PID
usage, disk bytes/inodes, timer failures and backup metadata. Backup status exposes
`last_success`, `bytes`, `missed`, `status`, `recovery_last_success` and
`recovery_warning`. Alert on missed six-hour intervals, recovery freshness over
24 hours, budget warnings, quota failures, repeated capacity/unavailable replies,
unlock failures, purge failures and certificates approaching expiry. There is no
complete monitoring deployment or alert routing supplied here. Keep observations
to operational metadata and opaque IDs.

## Directory reviewer access

Use a dedicated synthetic Team tenant, claimed by an operator passkey, with
capped authorized providers and sample data. Never enable reviewer access on a
customer tenant. Creation requires no other members, pending acceptances or
invitations. On the gateway host:

```sh
fetchira reviewer create /data/fetchira/gateway/identity.db TENANT
fetchira reviewer rotate /data/fetchira/gateway/identity.db TENANT
fetchira reviewer disable /data/fetchira/gateway/identity.db TENANT
```

The account ID and generated password print once; only an Argon2id hash is
stored. Supply them privately in the directory submission. The reviewer signs
in at `/identity/login` using the reviewer password field and approves OAuth for
`/mcp` or a directory profile. This member cannot enroll factors, manage keys,
open settings, export credentials or perform owner actions. Rotation/disable
invalidates its existing access. See [reviewer details](gateway.md#directory-reviewer).

## Troubleshooting

| Location / exact message | Cause and action |
| --- | --- |
| Runtime: `tenant data requires ext4` / `tenant data requires enforced project quotas` | Wrong mount or missing `prjquota`; fix encrypted ext4 mount before starting. |
| Runtime: `missing fetchira-node subordinate ID reservation` / `tenant range overlaps another subordinate ID reservation` / `host ID overlaps tenant range` | Reservation absent or conflicting; reconcile both subordinate files and host accounts. Do not change an existing allocation to hide overlap. |
| Runtime: `API image must use an untagged sha256 digest` | Tagged or malformed image; use a verified untagged digest and preload the configured store. |
| Runtime: `tenant keys require tmpfs`; unlock: `keys require tmpfs` | Key path resolves to persistent storage; select canonical root-owned tmpfs. |
| Storage: `device already contains data` / `mapper belongs to another device` | Wrong or nonblank device; recheck device identity. Never erase signatures to force deployment. |

| Location / exact message | Cause and action |
| --- | --- |
| Management startup: `control listener requires private address` / `invalid client fingerprints` | Public bind or malformed allowlist; use the WireGuard/private address and lowercase leaf SHA-256. |
| Runtime: `tenant fenced` | Restore or abandoned backup fence; reconcile recovery/entitlement/deletion, then use operator unfence. |
| Runtime: `tenant stop outcome unknown` / `node tool timed out` | Stop or child command did not complete safely; inspect container state and host pressure before retrying. Capacity remains reserved until stopped/absent is confirmed. |
| Backup: `recovery encryption tool digest mismatch` / `recovery recipient digest mismatch` | Executable or certificate changed; verify provenance offline and update the intended pin. Do not blindly accept a new digest. |
| Recovery: `recovery requires empty gateway state`; schedule: `recovery archive failed` / `backup schedule failed` | Recover only into clean destinations; scheduled failures require checking storage, pins, working quota and remote connectivity. Preserve fences and investigate freshness immediately. |

A 503 `capacity_unavailable` means no safe capacity was available. A 503
`unavailable` can mean incomplete effects or a restore fence. Do not discard the
operation ID. Check private status and local service state, repair the cause,
and retry the same request. A `tombstoned` response is permanent; do not remove
its record to recreate the tenant.
