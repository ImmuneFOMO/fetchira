# Self-host with HTTPS and OAuth

This stack builds the browser-free `Dockerfile.api` image and runs Fetchira behind Caddy.
Use a Linux host with Docker Engine and Docker Compose, Git, and OpenSSL. Point a domain's
DNS at that host and allow inbound TCP 80 and 443. API-key providers work without a browser;
providers that require Chrome need the [full hosted image](hosted.md).

## Deploy

From a clean checkout, deploy in five commands (run the editor command interactively):

```sh
cd deploy/self-host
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
unprivileged container ports. One volume, `fetchira-self-host_data`, stores Fetchira state and
Caddy's certificate state; both containers share this trust boundary. The small Caddy build
removes its executable's file capability so it can start with all capabilities dropped.

Check `docker compose ps` and open `https://YOUR_DOMAIN/readyz`; it must return HTTP 200.

## First sign-in

If you supplied a hash, open `https://YOUR_DOMAIN/admin` and sign in with its original password.
Otherwise, read the one-time token privately with `docker compose logs fetchira`. The browser
setup form alone cannot claim a public server. Open `/admin`, then use its browser developer
console to complete bootstrap over the same HTTPS origin:

```js
await fetch('/admin/setup', {
  method: 'POST',
  headers: {'Content-Type': 'application/json', 'X-Fetchira-Setup-Token': prompt('Setup token')},
  body: JSON.stringify({password: prompt('New admin password (at least 12 characters)')})
}).then(async response => { if (!response.ok) throw new Error(await response.text()); });
location.reload();
```

The request signs you in and stores the password hash on the volume. The token is consumed
on a successful token check; restart Fetchira to obtain another if setup was interrupted.
Keep startup logs private. Add an API-key provider in the admin UI before making searches.

## Connect Claude and ChatGPT

1. In Claude, open **Customize → Connectors → Add custom connector** and enter
   `https://YOUR_DOMAIN/mcp`.
2. In ChatGPT, enable **Settings → Apps → Advanced settings → Developer mode**, then create
   an app with the same MCP URL and OAuth authentication. Availability depends on your plan
   and workspace settings.
3. Sign in with your Fetchira admin password, review the connector and scopes, and select
   **Approve**. Test by asking the connector to list its tools, then search after adding a provider.

These connectors act as the server owner. Revoke unwanted grants from the admin **API keys
and OAuth grants** view. See [OAuth connectors](hosted.md#oauth-connectors) for scope and
expiry details.

## Upgrade

Back up first, then from `deploy/self-host` pull the source and replace the containers:

```sh
git pull --ff-only
docker compose build --pull fetchira
docker compose stop fetchira
docker compose up -d
docker compose exec fetchira fetchira server healthcheck
```

For a pinned published API image, set `FETCHIRA_IMAGE` to its immutable release tag in `.env`,
use `docker compose pull fetchira` instead of the source pull/build, build Caddy with
`docker compose build --pull caddy`, and use `up -d --no-build`.
The API image disables in-place admin updates. Stop every other Fetchira process using the
same database before starting a release with a schema change: image replacement does not
run the CLI's cooperative update gate. Never bypass a startup recovery/schema error or run
old and new images against the same volume. The new server checks database integrity and
migrates at startup; require healthy status before resuming traffic. Roll back a schema-changing
release only with its matching pre-upgrade volume backup and image.

## Backup and restore

Run from `deploy/self-host`. Stop both services for a consistent snapshot, including Caddy's
certificate files. Back up `.env` separately; the archive alone cannot decrypt provider credentials.

```sh
mkdir -p backups
docker compose stop
docker run --rm --user 10001:10001 -v fetchira-self-host_data:/data:ro --entrypoint tar fetchira-api:self-host czf - -C /data . > backups/data.tgz
docker compose start
```

Store the archive encrypted off-host. To restore on a fresh host, copy `.env` and the archive,
build the matching image, and create containers without starting them. The following restore
expects a new empty volume; preserve an existing volume as a separate backup first. Do not
extract over live SQLite files or mix an old database with newer WAL files.

```sh
docker compose build
docker compose create
docker run --rm -i --user 10001:10001 -v fetchira-self-host_data:/data --entrypoint tar fetchira-api:self-host xzf - -C /data < backups/data.tgz
docker compose up -d
docker compose exec fetchira fetchira server healthcheck
```

The archive preserves uid/gid 10001. If using a release image, substitute that image for
`fetchira-api:self-host` in archive commands. Never use `down -v` on production data.

## Isolated verification

From the repository root:

```sh
python3 tests/self_host_compose.py
```

This builds from the checkout, binds only a random port on `127.0.0.1`, uses Caddy `tls internal`,
and trusts only that stack's generated CA. It checks protected bootstrap, discovery, dynamic
client registration, password sign-in, PKCE consent/code exchange, and authenticated MCP
`initialize` and `tools/list`. It makes no provider calls and removes its containers and volume.
Pass an existing API image as the first argument to skip building. A `docker` shim backed by
rootless Podman works with Docker Compose as well.
