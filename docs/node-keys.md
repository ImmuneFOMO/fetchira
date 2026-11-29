# Node keys

The JSON registry API in `node::keys` generates independent 32-byte credential
keys and backup passwords. `Registry::create` returns a recovery-key-wrapped
`TenantKeys` record: save that record and its tenant ID outside the node, in the
operator vault. The registry API accepts an independent 32-byte recovery key;
keep that key offline
when using this API directly. The node management provisioning path currently
passes the online wrapping key for both arguments. Its disk-loss recovery instead
requires the separately vaulted wrapping key and the offline-certificate recovery
archive described in the [hosted node runbook](cloud-node.md). Direct API recovery uses
`TenantKeys::unwrap(tenant, 1, recovery_key)` and needs no original registry.
Keep the registry on the encrypted data filesystem. Rotation unwraps every record
before replacing the in-memory registry; save it only after successful rotation.
Back up the registry separately as part of the encrypted recovery archive.

`encode_key` converts a credential key into the exact master-key string used by
the existing credential cipher. Write that string without a trailing newline to
the tenant's tmpfs key file, then bind-mount only that file read-only into its
worker. Set `FETCHIRA_HOSTED_WORKER=1` and `FETCHIRA_MASTER_KEY_FILE` to that mount.
The worker refuses `FETCHIRA_MASTER_KEY`, including an empty override. Standalone
key derivation and ciphertext stay unchanged. Never mount the wrapping key into
a worker. The runtime/supervisor owns tenant key-file creation and mount setup.

## Boot unlock

The key host runs `fetchira node-unlock serve /secure/server.json`. Its config is:

```json
{
  "listen": "127.0.0.1:9443",
  "certificate": "/secure/server.der",
  "private_key": "/secure/server.pk8",
  "client_ca": "/secure/client-ca.der",
  "allowed_certificate": "/secure/node.der",
  "allowed_ip": "192.0.2.10",
  "keys": "/secure/node-keys.json"
}
```

Certificates are DER X.509, private keys DER PKCS#8. Use a server certificate
with the configured DNS name and serverAuth usage, and a separate client
certificate with clientAuth usage. Both chains must verify against their configured
CA; the exact client leaf must also match. The listener serves one fixed node,
with no request body, routing, management operations or secret logging. Keep key
host files root-owned with mode 0600, and restrict its listener with a firewall.

The node's `/etc/fetchira/unlock.json` contains:

```json
{
  "address": "192.0.2.20:9443",
  "server_name": "keys.example.internal",
  "server_ca": "/etc/fetchira/server-ca.der",
  "pinned_certificate": "/etc/fetchira/server.der",
  "certificate": "/etc/fetchira/node.der",
  "private_key": "/etc/fetchira/node.pk8",
  "node": "node-1"
}
```

The separately held node key file is JSON with `node`, positive wrapping-key
`version`, and `disk` and `wrapping` strings, each standard-base64 encoding of
32 random bytes. Save a copy in the operator vault for manual recovery.

Run as root on Linux:

```sh
fetchira node-unlock fetch /etc/fetchira/unlock.json /run/fetchira-keys
# Manual recovery from a vault-supplied file, or use - for stdin:
fetchira node-unlock manual node-1 /secure/node-keys.json /run/fetchira-keys
```

The output must not exist, and its canonical parent must be a root-owned tmpfs
directory without group/other write permission. Output is mode 0700, containing
read-only mode-0400 binary `disk.key`, binary `wrapping.key` and ASCII `version`.
An outage, invalid chain, incorrect pin or node mismatch exits with an error.
The supplied `deploy/node-unlock.service` fetches at boot into
`/run/fetchira-unlock/keys` and removes its runtime directory when stopped. Its
restart performs a fresh fetch. Adjust its binary path before installation.
The unit orders unlock before `data.mount`; adjust that name for another storage mount.
Storage and worker units must declare both `Requires=node-unlock.service` and
`After=node-unlock.service` so a failed unlock blocks startup. Tmpfs is empty after reboot; run fetch on every boot, with no disk cache.
To retry during the same boot, stop dependent services and remove the old output
first. Client/server certificates and the vault key copy are operator-provisioned.

```sh
sudo deploy/node-storage.sh create /dev/DEVICE fetchira-data /data /run/fetchira-keys/disk.key
sudo deploy/node-storage.sh open /dev/DEVICE fetchira-data /data /run/fetchira-keys/disk.key
sudo deploy/node-storage.sh close /dev/DEVICE fetchira-data /data /run/fetchira-keys/disk.key
```

`create` formats a device only when probing definitively finds no signatures.
It creates ext4 only inside the LUKS2 container formatted by that invocation.
An existing LUKS2 container must already contain ext4. These commands require
root and a 32-byte root-only tmpfs key. Repeated operations are idempotent; a
mapper or mount belonging to another device is refused. Run the destructive
fixture only on a disposable loop volume with `sudo tests/node-storage.sh`.
