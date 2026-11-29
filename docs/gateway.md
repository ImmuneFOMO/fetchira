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

`Identity::set_entitlement(tenant_id, plan)` is an administrative API for the
control plane. New tenants default to `personal` (one seat). `team` permits five
active subjects including exactly one owner. Downgrading requires removing all
active members first. Approved subject bindings are permanent, including after removal.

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
the visible key ID is not used for routing. `/admin/keys` lists and creates only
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
Aggregate tenant admission across subjects and keys is pending the limits slice.

Removal increments the member generation, revokes all identity grants and
deletes their sessions and recovery codes atomically. All access-token,
refresh-token and key use checks the identity record. Removal cancels tracked
requests, streams and durable research jobs and waits up to ten seconds for termination before reporting success. A timeout reports
failure and can be retried. Research jobs reach a cancelled state with a fixed
membership removal reason before success. A new invitation creates a new
subject and fresh grants rather than rebinding the removed identity. Tenant socket routing and
export delivery remain separate implementation slices.
