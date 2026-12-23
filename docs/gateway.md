# Gateway identity

Run `fetchira server` with `FETCHIRA_GATEWAY=1` and an HTTPS
`FETCHIRA_PUBLIC_URL` such as `https://mcp.fetchira.dev`. Gateway and
`FETCHIRA_HOSTED_WORKER=1` are mutually exclusive. The configured URL determines
the exact WebAuthn origin and RP ID; forwarding headers are never used.
Self-hosted servers without the gateway flag retain password login.

Identity state is stored in `identity.db` under the server home, separately from
`usage.db`. Keep this directory private on encrypted storage and include the
identity database in encrypted backups. Passkeys include credential IDs, public
keys and signature counters. In-progress challenges stay in memory for five
minutes, are bound to the browser, and are consumed once; restart cancels them.

The node control plane can call `Identity::open(path, public_url)` and
`Identity::mint_voucher(tenant_id)` to obtain a claim link. This administrative
function is not a public HTTP route. The private node management API exposes
create and reissue-claim operations; see the [node runbook](cloud-node.md).
Vouchers contain 256 random bits, are stored
only as hashes, expire after 15 minutes and are replaced on reissue. Claimed
tenants cannot be reclaimed. The link is `/claim#voucher`; opening it does not
consume it. Registration and redemption commit in one transaction.

Claim displays a random account ID. Save it for future sign-ins at
`/identity/login`. After verification, `/identity/factors` lets the owner register
another passkey or generate ten offline recovery codes. Codes are shown once,
stored hashed and consumed atomically. Generating a new set replaces the old
set. Factor enrollment and code generation require verification within the last
five minutes; enrollment checks again at completion. A recovery code proves
possession of an offline factor and opens a five-minute recovery session for
registering a replacement passkey. There is no support reset if all factors are
lost.

Passkey sessions last one hour and use a `__Host-`
Secure/HttpOnly/SameSite=Lax cookie. Gateway OAuth consent requires a passkey
session, except for explicitly provisioned synthetic reviewer members, who may
use password sessions. Local admin cookies cannot authenticate it in gateway mode.
Browser mutations require a browser-bound CSRF token and the exact configured Origin. Identity
pages contain no analytics and use no-store, no-referrer and a restrictive CSP.

`Identity::set_entitlement(tenant_id, plan, trial)` is an administrative API for the
control plane. New tenants default to `personal` (one seat). `team` permits five
active subjects including exactly one owner. Downgrading requires removing all
active members first. Personal allows 30 calls/minute, burst two and two in flight;
Team allows 60/minute, burst two and two in flight shared across members and keys.
The trial flag overrides either plan with 10/minute, burst one, one in flight and
200 calls per UTC day. The gateway persists tenant buckets and daily counters and
checks admission before worker wake. Worker slots cover requests, streams and detached
research until completion. Authenticated polling of an owned research job and
cancellation can pass a full worker slot. Member and key caps remain additional limits.
Settings use a separate tenant bucket of 60/minute with burst ten; credential saves
also consume the call bucket.
Quota failures return 429 with Retry-After and a neutral message.
Approved subject bindings are permanent, including after removal.

Owners use `/identity/team` to create or revoke pending invitations, list members
and daily admission counters, set member daily limits, or remove a member.
A zero daily limit means no additional member cap. Members can query
`/identity/members` for their own counters only. Invitation display labels must
not be email addresses. Links use `/invite#token`, contain 256 random bits, are
stored hashed and expire after 24 hours. Opening a link does not redeem it.
Register a passkey on the invitation page, or explicitly accept using an existing
unbound subject session. Acceptance consumes the invitation and creates a pending
membership with no access or seat. The owner verifies the intended recipient and approves the
subject ID on the members page; this approval binds acceptance to the intended
recipient. Approval atomically checks seat capacity. Pending memberships expire
at the invitation deadline. Rejection deletes the subject binding and passkeys.
A bound subject cannot accept another invitation.

Hosted OAuth grants and API keys have identity records containing the subject,
tenant, exact resource and revocation generation. Hash lookup verifies keys;
the visible key ID is not used for routing. `/identity/keys` lists and creates only
the signed-in subject's keys; key IDs are generated globally. Key creation and
revocation require the identity session, CSRF token and exact Origin. Members
can grant MCP and their own usage access. The gateway rejects all shared admin,
provider and settings access, including owner sessions. Tenant settings belong
to the tenant worker through the gateway proxy.

Entitlements follow the plan: `personal` allows 30 requests per minute and `team`
60, both with two concurrent requests per key and no daily or monthly cap. Key
creation clamps requested limits to these ceilings and any member daily cap; zero
cannot bypass a positive ceiling. Owners cannot set a member daily cap above a
tenant daily entitlement when one is set.

Removal increments the member generation, revokes all identity grants and
deletes their sessions and recovery codes atomically. All access-token,
refresh-token and key use checks the identity record. Removal cancels tracked
requests, streams and durable research jobs and waits up to ten seconds for termination before reporting success. A timeout reports
failure and can be retried. Research jobs reach a cancelled state with a fixed
membership removal reason before success. A new invitation creates a new
subject and fresh grants rather than rebinding the removed identity. Owners can
export through their worker settings.

## Tenant socket transport

The gateway is the only public HTTP listener and the only OAuth and API-key
authority. It runs without tenant providers. MCP is dispatched to a worker;
all `/admin/*` paths and unlisted routes are denied, including for owners.
Gateway key management uses `/identity/keys` and
`/identity/keys/{id}/revoke`, with the same session, CSRF and Origin checks.
The gateway's `usage.db` contains its OAuth and key state, never tenant payloads.

Configure the gateway with `FETCHIRA_TENANT_SOCKET_ROOT` pointing to an absolute
private directory. Each tenant has `<root>/<tenant-id>/worker.sock`. Tenant IDs
contain only ASCII letters, digits, `_` and `-`, with a maximum of 80 characters.
Socket-root mode requires `FETCHIRA_SUPERVISOR_SOCKET`. Authorized demand wakes
stopped workers through the supervisor; missing or unreachable workers after the
bounded readiness wait return 503 with `Retry-After: 1`. See
[sleeping tenants](node-runtime.md#sleeping-tenants).

Each worker runs `fetchira server` with:

```sh
FETCHIRA_HOSTED_WORKER=1
FETCHIRA_WORK_DIR=/work
FETCHIRA_TENANT_ID=tenant-id
FETCHIRA_WORKER_SOCKET=/run/fetchira/tenants/tenant-id/worker.sock
FETCHIRA_GATEWAY_UID=10001
FETCHIRA_PUBLIC_URL=https://mcp.fetchira.dev
FETCHIRA_MASTER_KEY_FILE=/run/secrets/tenant-master-key
```

Mount a private, separately quota-limited working directory at `/work` for
transient exports. The worker removes leftover export files there at startup.

Worker HTTP clients filter every DNS result and redirect to public hosts, including
proxy endpoints; local browsers are unavailable. Self-host HTTP, stdio and CLI behavior is unchanged.

The worker binds only its Unix socket; `FETCHIRA_BIND` cannot enable TCP.
Linux peer credentials and macOS peer identity must match `FETCHIRA_GATEWAY_UID`.
The socket is created with mode 0600: the gateway must run as its owner, or the
supervisor must transfer socket ownership to the gateway before routing traffic.
Mount only the tenant's socket directory into that worker. Keep its parent
directory private and stable; remove stale sockets only after stopping their
worker. Startup refuses an occupied socket path.

The gateway strips external Authorization, cookies, forwarding and context
headers, then creates a context containing tenant, subject, role, scopes,
revocation generation, credential ID, expiry and a random request ID. Workers
check the context and their fixed tenant before dispatch. Only socket-local
health checks bypass context validation. Workers deny OAuth, local admin login,
bootstrap, key management, updates and other unlisted routes. Members execute
MCP; settings-link creation additionally requires an owner and `accounts:manage`.

Settings links use the canonical origin and `/t/<tenant-id>/settings#token`.
The gateway requires the matching owner session; credential writes additionally
require passkey verification within five minutes. Only that tenant's
`__Host-fetchira_settings_<tenant-id>` cookie reaches its worker. The link
exchange and save retain single-use tokens, exact Origin and session-bound CSRF
checks. Requests with both cookie and bearer credentials are rejected.

MCP request and response bodies stream over HTTP on the Unix socket without
buffering. The gateway validates credentials at dispatch and rechecks expiry
and revocation every second until the response closes. Subject removal also
cancels active proxy streams immediately through the identity cancellation
registry, even when clients stop reading. Removal also uses a dedicated socket-only
revocation context to cancel worker jobs and waits for them to stop before
returning success. Ordinary owner and member credentials cannot invoke that
route. Detached research keeps its worker subject lease until the job finishes;
it survives the initial response and records membership removal as cancellation.
Workers enforce context expiry while executing and streaming, including settings.
The
existing self-hosted TCP server remains available without gateway or worker flags.

The node runtime instead sets `FETCHIRA_WORKER_LISTEN_FD=3` and passes a
host-created listening socket through crun. In this mode the worker never binds
or chmods a path, and no socket directory is mounted. The runtime explicitly
maps the gateway's host UID to worker-namespace UID 60000 and sets
`FETCHIRA_GATEWAY_UID=60000`; unmapped host users remain 65534. See
[node runtime](node-runtime.md) for provisioning and firewall prerequisites.

Owners can POST `/t/<tenant-id>/settings/export` after verifying their passkey
within five minutes and exchanging a settings link. The request uses the settings
cookie, exact Origin and CSRF token, consuming that settings session. The settings
page downloads a streamed tar containing `fetchira.toml` and a consistent, sanitized
`usage.db` retaining only `usage`, `provider_cooldown`, `live_quota` and
`research_job`, including stored research results; everything else is excluded.
An empty `proxy-logins-kept` says that saved proxy logins already have their current form.
Extract all files into a self-hosted instance home. Provider credentials
are excluded unless `include_credentials=true` is explicitly confirmed. Sessions,
OAuth state, API keys, debug captures and gateway state are always excluded.
Responses use attachment, no-store and no-referrer headers. Transient snapshots
use the separately quota-limited working area and are removed after completion or
disconnect and at worker startup. Only one export runs per tenant; concurrent
requests return 409. The browser submits a native form to stream the download to
disk; the audit records only the export action and byte count. Export remains available during an owner export-only window.

## Directory reviewer

Use a dedicated synthetic tenant only. Claim it as the operator with a passkey,
configure capped authorized providers and sample data through its settings, and
assign the team entitlement with an available member seat. Customer tenants must
never enable this exception.

On the gateway host, run `fetchira reviewer create /path/to/identity.db TENANT`.
This flags the claimed tenant and creates one member account. The account ID and
generated password print once; only an Argon2id hash is stored. Supply them through
the directory submission form. Reviewers sign in at `/identity/login` using the
reviewer password field, then approve OAuth for `/mcp` or either directory profile.
Their password session cannot enroll factors, create or revoke keys, open tenant
settings, export credentials or perform owner actions.

After review, run `fetchira reviewer rotate /path/to/identity.db TENANT` to print a
new password, or `fetchira reviewer disable /path/to/identity.db TENANT` to remove
password access and the tenant flag. Creation requires no other members, pending
acceptances or invitations. Flagged tenants reject invitations, acceptance and
approval until disabled. Both invalidate existing sessions, OAuth grants, refresh
tokens
and keys through the identity revocation records. These commands open the local
identity database directly; HTTP and node control APIs cannot enable the flag.

The account page provides “Remove other passkeys and sign out other sessions”
after fresh passkey verification. It also invalidates saved recovery codes,
OAuth grants and API keys, and cancels existing work. Enrollment through recovery
signs out all existing sessions and revokes the same client access. Reconnect
clients afterwards. Recovery-enrolled passkeys and passkeys added using them
must wait seven days before removing other factors or regenerating recovery
codes. Existing passkeys can remove them immediately. The identity page shows
the date of recovery enrollment during this window. During export-only
access, verify a passkey and open `/identity/export`; its download form uses the
identity CSRF token bound to the current session without requiring a worker settings session.
