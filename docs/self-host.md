# Self-host with Caddy

This stack builds the browser-free `Dockerfile.api` image and runs Fetchira behind Caddy.
Use a Linux host with Docker Engine and Docker Compose, Git, and OpenSSL. Point a domain's
DNS at that host and allow inbound TCP 80 and 443. API-key providers work without a browser;
providers that require Chrome need the [full hosted image](hosted.md).

## Deploy

Clone the repository and deploy (run the editor command interactively):

```sh
git clone https://github.com/ImmuneFOMO/fetchira.git
cd fetchira/deploy/self-host
install -m 600 .env.example .env
printf 'FETCHIRA_MASTER_KEY=%s\n' "$(openssl rand -base64 32)" >> .env
${EDITOR:-vi} .env
docker compose up -d --build
```

Set `FETCHIRA_DOMAIN` to the hostname without a scheme or path and `ACME_EMAIL` to your
certificate contact. Keep the generated master key and an encrypted copy of `.env` outside
this host. Never regenerate the key on upgrades. The optional password value is an Argon2id
hash, not a plaintext password; `.env.example` includes its generation command.

Caddy obtains and renews HTTPS certificates. `FETCHIRA_PUBLIC_URL=https://$FETCHIRA_DOMAIN`
enables OAuth automatically. Only Caddy publishes ports. Both services run as uid/gid 10001
with read-only roots, all capabilities dropped and no new privileges. Caddy listens on
unprivileged container ports. `fetchira-self-host_data` stores Fetchira state;
`fetchira-self-host_caddy_data` separately stores Caddy's TLS state, including its CA when
using internal TLS.
Neither service mounts the other's volume. The small Caddy build
removes its executable's file capability so it can start with all capabilities dropped.

Check `docker compose ps` and open `https://YOUR_DOMAIN/readyz`; it must return HTTP 200.

## First sign-in

If you supplied a hash, open `https://YOUR_DOMAIN/admin` and sign in with its original password.
Otherwise, read the latest one-time token privately with
`docker compose logs fetchira | grep 'setup token' | tail -1`; each restart prints a new one. Open
`https://YOUR_DOMAIN/admin`, choose a password of at least 12 characters, confirm it, and
paste the token into **Setup token**. Select **Set password**. The token is required
for this public/OAuth deployment; it may be left blank on a private server without OAuth.

The request signs you in and stores the password hash on the volume. The token is consumed
only once the hash is written; if setup fails, retry with the same token.
Keep startup logs private. Connect Keenable without a key, or add an API-key provider in the
admin UI, then run the search check. A local CLI is optional for API providers and OAuth
connectors; it is needed only when uploading browser sessions from your computer.

## Connect Claude and ChatGPT

1. In Claude, open **Customize → Connectors → Add custom connector** and enter
   `https://YOUR_DOMAIN/mcp`.
2. In ChatGPT, add a custom MCP server with the same URL and OAuth authentication, following
   the [web connector guide](claude-and-chatgpt.md#chatgpt-on-the-web). Availability depends on
   your plan and workspace settings.
3. Sign in with your Fetchira admin password, review the connector and scopes, and select
   **Approve**. Test by asking the connector to list its tools, then search after adding a provider.

These connectors act as the server owner. Revoke unwanted grants from the admin **API keys
and OAuth grants** view. See [OAuth connectors](hosted.md#oauth-connectors) for scope and
expiry details.

## Upgrade

Back up first, then from `deploy/self-host` pull the source and replace the containers:

```sh
git pull --ff-only
docker compose build --pull fetchira caddy
docker compose stop
docker compose up -d --no-build
docker compose exec fetchira fetchira server healthcheck
```

For a pinned published API image, set `FETCHIRA_IMAGE` to its immutable release tag in `.env`,
for example `ghcr.io/immunefomo/fetchira-api:0.1.27` (no `v` before the version),
use `docker compose pull fetchira` instead of the source pull/build, build Caddy with
`docker compose build --pull caddy`, and use `up -d --no-build`.
The API image disables in-place admin updates. Stop every other Fetchira process using the
same database before starting a release with a schema change: image replacement does not
run the CLI's cooperative update gate. Never bypass a startup recovery/schema error or run
old and new images against the same volume. The new server checks database integrity and
migrates at startup; require healthy status before resuming traffic. Roll back a schema-changing
release only with its matching pre-upgrade volume backup and image.

## Backup and restore

Run from `deploy/self-host`. Stop both services for a consistent snapshot of both volumes.
The commands below use the default Compose project name `fetchira-self-host`; if you changed
it with `-p` or `COMPOSE_PROJECT_NAME`, substitute the actual volume names from
`docker volume ls`. Keep the original `.env` with the backup: its master key is required
to decrypt provider credentials. The Caddy archive includes certificate private keys.

```sh
(
  umask 077
  backup_dir="backups/$(date +%Y%m%d-%H%M%S)"
  mkdir -p "$backup_dir"
  docker compose stop
  docker run --rm --user 10001:10001 -v fetchira-self-host_data:/data:ro --entrypoint tar fetchira-api:self-host czf - -C /data . > "$backup_dir/data.tgz"
  docker run --rm --user 10001:10001 -v fetchira-self-host_caddy_data:/data:ro --entrypoint tar fetchira-api:self-host czf - -C /data . > "$backup_dir/caddy_data.tgz"
  cp .env "$backup_dir/.env"
  git rev-parse HEAD > "$backup_dir/source-revision.txt"
  docker compose start
)
```

Check each command succeeded before continuing; never retain a partial archive as your only
backup. Store the entire backup directory encrypted off-host, including `.env`.
To restore on a fresh host, check out the revision in `source-revision.txt` and copy the backup
directory into `deploy/self-host/backups/restore`. Restore its original `.env`, build both
matching images, and create containers without starting them. The following restore
expects two new empty volumes; preserve existing volumes as a separate backup first. Do not
extract over live SQLite files or mix an old database with newer WAL files.

```sh
install -m 600 backups/restore/.env .env
docker compose build fetchira caddy
docker compose create
docker run --rm -i --user 10001:10001 -v fetchira-self-host_data:/data --entrypoint tar fetchira-api:self-host xzf - -C /data < backups/restore/data.tgz
docker run --rm -i --user 10001:10001 -v fetchira-self-host_caddy_data:/data --entrypoint tar fetchira-api:self-host xzf - -C /data < backups/restore/caddy_data.tgz
docker compose up -d --no-build
docker compose exec fetchira fetchira server healthcheck
```

Restored files are owned by uid/gid 10001. Backups made before `caddy_data.tgz` was added
have only `data.tgz`: skip the Caddy restore line and Caddy obtains new certificates. Confirm
`docker compose ps` shows both services healthy, then check `/readyz`, sign in to `/admin`, and
confirm a previously configured provider still works. Never generate a new master key during
restore. If using a release image, pull that exact image instead of building Fetchira and
substitute it for `fetchira-api:self-host` in archive commands. Never use `down -v` on
production data.

## Isolated verification

From the repository root:

```sh
python3 tests/self_host_compose.py
```

This builds from the checkout, binds only a random port on `127.0.0.1`, uses Caddy `tls internal`,
and trusts only that stack's generated CA. It checks protected bootstrap, discovery, dynamic
client registration, password sign-in, PKCE consent/code exchange, and authenticated MCP
`initialize` and `tools/list`. It also checks image replacement, encrypted provider settings,
backup/restore of both volumes into a fresh project with the original master key, restored
TLS trust and admin login, and OAuth grant persistence and revocation. By default it makes
no provider calls and removes its containers and volumes.
Pass an existing API image as the first argument to skip building. Add `--live-search` to
make one real keyless Keenable search after restore:

```sh
python3 tests/self_host_compose.py YOUR_API_IMAGE --live-search
```

A `docker` shim backed by rootless Podman works with Docker Compose as well. This fixture
is an MCP/OAuth protocol check, not a Claude, ChatGPT or Raycast app installation test.
