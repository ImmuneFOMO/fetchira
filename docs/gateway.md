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
function is not exposed over HTTP. Vouchers contain 256 random bits, are stored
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

Passkey sessions last one hour, use a `__Host-` Secure/HttpOnly/SameSite=Lax
cookie and are required for the gateway OAuth consent flow. Passwords and local
admin cookies cannot authenticate that flow in gateway mode. Browser mutations
require a browser-bound CSRF token and the exact configured Origin. Identity
pages contain no analytics and use no-store, no-referrer and a restrictive CSP.

Tenant routing, team membership and grant revocation belong to later slices;
this module supplies the immutable subject-to-tenant binding they consume.
