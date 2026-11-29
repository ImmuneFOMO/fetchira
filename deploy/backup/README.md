# Node backups

Run `fetchira node-backup RUNTIME CONFIG run` every six hours using the service
and timer here. A tenant ID after `run` selects a tenant; `status ID`,
`restore ID latest`, `purge ID`, and `unfence ID` are operator commands.
`recovery` writes only the identity archive; `recover DECRYPTED_TAR` imports one.
Run all commands as root. Configuration files are root-owned 0600; directories
are canonical root-owned 0700. The runtime key directory must be tmpfs.

Example backup configuration (replace image digest placeholders with independently
verified immutable digests of the loaded images):

```json
{
  "restic_image": "docker.io/restic/restic@sha256:REPLACE",
  "rclone_image": "docker.io/rclone/rclone@sha256:REPLACE",
  "registry": "/data/fetchira/registry.json",
  "wrapping_key": "/run/fetchira-unlock/keys/wrapping.key",
  "wrapping_version": 1,
  "repositories": "/data/fetchira/repositories",
  "identity_db": "/data/fetchira/gateway/identity.db",
  "recovery_directory": "/data/fetchira/recovery",
  "recovery_certificate": "/etc/fetchira/recovery.pem",
  "recovery_certificate_sha256": "REPLACE_WITH_DER_CERTIFICATE_SHA256",
  "openssl": "/usr/bin/openssl",
  "openssl_sha256": "REPLACE_WITH_EXECUTABLE_SHA256",
  "remotes": {},
  "remote_template": {
    "config": "/etc/fetchira/rclone.conf",
    "destination": "b2:eu-backups/{id}"
  },
  "recovery_remote": null
}
```

Each remote entry maps an opaque tenant ID to `config` (a root-owned 0600
rclone configuration containing only that tenant's bucket-scoped B2 application
key) and `destination`, such as `b2:eu-backups/tenant-id`. The remote must be
named `b2` and configured for Backblaze B2. Use an EU-region account. No account
or bucket has been created. `remote_template` supplies the remote for tenants
without a `remotes` override, substituting `{id}` with the tenant ID. It uses
one bucket-scoped credential for API-created tenants. `{id}` must be a whole
path component. Tenant destinations must not equal or contain another tenant
destination, including any possible template expansion. Missing tenant remotes
fail `run` and set `remote_missing` in `status`.
Local repositories are encrypted restic caches, mirrored to B2 after retention.
If a local repository disappears while remote versions remain, backup refuses
to initialize a replacement. Restore or copy the remote repository first.
The same tenant network firewall blocks private addresses, IMDS and host services;
only the tenant-scoped storage credential is mounted. Images must already be
loaded; all invocations use `--pull=never` and digest pins.

Workers stop gracefully while a mapped helper copies the local files and uses a
single SQLite `VACUUM INTO` snapshot, excluding the database and its sidecars
from the file copy. A durable fence prevents wake during this interval. Workers
remain stopped after unfencing; the next request wakes them through the
supervisor capacity gate. This avoids freezing a process while it holds SQLite
locks. Downtime depends on local volume size; it is not bounded to a fixed
number of milliseconds. A failed local snapshot clears mapped staging and
unfences the tenant so it can wake again. Standard `fetchira.toml` and
`usage.db` locations are required. Snapshot scratch space uses the working
quota; available working bytes and inodes are checked before stopping the
worker. Concurrent working writes can still exhaust space; failure cleans
staging and unfences. No tenant directory contents are traversed by host root.
Restore extracts into a separate mapped directory with the live quota, validates
SQLite and entry types, clears credentials, and swaps only root-created
top-level directories. Corruption leaves the fresh live volume empty and the
tenant fenced. A crash between renames leaves `restore-empty` for operator
repair. Do not unfence until reconciliation with current entitlement and
deletion state is complete.

Restored tenant SQLite clears admin sessions, API keys, login challenges, OAuth
clients, pending authorizations, grants and tokens. Gateway identity clears sessions,
recovery codes, invitations and claim vouchers, revokes identity grants and advances
subject generations; passkeys remain. Worker setup tokens and transport sessions
exist only in memory and are replaced on restart. Upstream provider credentials and
provider cookie sessions remain encrypted for recovery.

Recovery snapshots contain the identity SQLite snapshot, wrapped-key registry
and `node.db` when present. OpenSSL CMS encrypts to the offline RSA recovery
certificate with
AES-256-GCM; the executable is checked against the configured SHA-256 pin before
use. The recipient certificate is checked against `recovery_certificate_sha256`,
the lowercase SHA-256 of its DER encoding, before each encryption. Obtain it
with `openssl x509 -in recovery.pem -outform DER | sha256sum`. No crate was
added. The node never receives the private recovery key. Plaintext archive
staging stays in tmpfs. Set `recovery_remote` to a separate recovery-only
`config` and B2 `destination` (the same object shape as a tenant remote) to
upload each ciphertext archive automatically. Without it, archives stay in the
local directory for tests. Production must configure this field. The upload
container mounts only the ciphertext archive and recovery storage credentials;
it uses the host network and a reserved user mapping without requiring a tenant
allocation or mounting tenant files. Tenant firewall policy does not apply to
this trusted node helper. Local and remote archives older than 29 days are
removed by `node-backup RUNTIME CONFIG expire`, independently of backup creation.
Install and enable `fetchira-node-archive-expiry.service` and
`fetchira-node-archive-expiry.timer` alongside the backup units; expiry runs hourly.
Recovery attempts also expire archives before encryption, including failed attempts.

Production requires a B2 lifecycle rule scoped to the recovery archive prefix:
hide files 27 days after upload, delete them 1 day after hiding and cancel
unfinished large files after 1 day. B2 applies lifecycle rules once a day, so
each stage can lag by a day; these values keep remote copies under 30 days when
the node, timer or storage connection is down. Verify the rule and all-version
expiry in B2 before production; do not enable object lock or retention that
prevents deletion. Local copies on a stopped node are removed by the first
expiry run after it starts.
Monitor timer failures and storage connectivity. Pause
registry rotation during recovery snapshot creation. Restore the vault-held
wrapping key separately using the existing unlock workflow. Decrypt CMS offline,
copy the resulting tar onto a root-only tmpfs, then run `recover`; the node has
no decrypt command. Recover requires absent identity and registry destinations,
invalidates credentials before publishing identity state, and fences every
identity tenant. Create fresh tenant volumes, restore each, reinstall its
credential key from the recovered registry, and reconcile before unfencing. Stop
the gateway during identity recovery and tenant restore so in-memory sessions
and grants cannot survive invalidation.

Retention uses restic `forget --group-by= --keep-within=2d
--keep-within-daily=30d --prune`: all recent snapshots plus daily recovery points.
[Restic retention documentation](https://restic.readthedocs.io/en/stable/060_forget.html)
explains that windows are relative to the latest snapshot and retention rules are
combined. This is recovery-point retention, not a guarantee to expire stale
repositories when the timer stops. Monitor timer failures and `status` for missed
six-hour intervals. Retained local ciphertext warns at 80% of 2 GiB Personal or
8 GiB Team; it does not delete extra recovery points to satisfy a budget. Local ciphertext statistics include repository metadata but exclude hidden B2
versions; monitor actual bucket usage independently.

Purge deletes current B2 objects with `--b2-hard-delete`, then runs scoped
`backend cleanup-hidden` and `backend cleanup -o=max-age=0s`, and verifies that
`size --b2-versions --json` reports zero objects. It also removes the local
repository using a tenant-mapped rclone container. An absent repository succeeds;
restore after purge fails. Never configure object lock or replication that prevents
deletion without accounting for those copies. These semantics follow the
[rclone B2 version documentation](https://rclone.org/b2/#versions) and
[backend cleanup commands](https://rclone.org/b2/#backend-commands): ordinary
soft deletion hides objects, while cleanup removes old versions and unfinished
uploads. **Unverified against a real bucket.** Test scoped application-key
permissions, prefix isolation, unfinished multipart uploads, repeated purge, and
all-version absence before production. No final-erasure claim is made here.

Run `tests/node-backup.sh` only on a dedicated Debian VM as root, with the runtime
packages from `tests/node-sandbox.sh` plus `python3-cryptography` and OpenSSL 3 or
later. Supply API, restic and rclone image archives from the same architecture:

```sh
IMAGE=/data/api.tar RESTIC_IMAGE=/data/restic.tar RCLONE_IMAGE=/data/rclone.tar \
FETCHIRA_BIN=/data/fetchira bash tests/node-backup.sh
```

The fixture reserves and releases its own subordinate IDs, uses an isolated
Podman store and ext4 loop filesystem under `/data`, destroys tenant allocation
and gateway state before recovery, and mocks remote storage commands without contacting a real backup bucket.

Backup fences use `.backup-fenced-ID`; restore fences retain `.fenced-ID`.
Each backup run and operator unfence first removes surviving named backup helpers
and clears abandoned scratch space under the tenant lock. Only the backup fence
is removed automatically. Restore fences still require operator reconciliation.

The 30-day maximum for recovery archives is a privacy promise for deleted tenants
and takes precedence over durability. Expiry runs even when creation fails and
can remove every recovery archive. `status ID` reports fixed fields
`recovery_last_success` and `recovery_warning`; the warning is true when no archive
has succeeded or the last success is more than 24 hours old. Investigate it before
expiry removes the remaining recovery points.
