# Use Fetchira in Claude and ChatGPT

[Home](../README.md) · [Hosted deployment and OAuth](hosted.md#oauth-connectors)

A directory listing is optional: add Fetchira as a custom remote connection. Instructions checked against official documentation on 2026-11-29. Availability and workspace permissions can change.

## Choose an endpoint

| Installation | URL to enter | Prerequisite |
| --- | --- | --- |
| Hosted instance from fetchira.dev | `https://mcp.fetchira.dev/mcp` | Sign in with the passkey registered when you claimed the instance. Hosted instances are not live yet. |
| Your own server | `https://YOUR-HOST/mcp` | Deploy with trusted HTTPS and OAuth using [hosted deployment](hosted.md#oauth-connectors). |

These are manual connections. Directory-specific URLs, when deployed, have additional restrictions. A URL alone grants no access. Neither client starts a local process from this screen.

## Claude on the web

The [official custom-connector guide](https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp) lists Free, Pro, Max, Ultra, Team and Enterprise; Free allows one custom connector. Its detailed individual instructions are headed Pro and Max. If your account lacks the controls, check access before proceeding.

1. Open **Customize > Connectors > + Add > Add custom connector**. Enter Fetchira and the chosen URL, then **Continue**.
2. Review authentication, choose **Sign in now**, and keep the published OAuth identity or automatic registration. Continue and **Add**.
3. Select **Connect** if needed; complete the Fetchira sign-in and consent below.
4. In a conversation, open **+ > Connectors** and enable Fetchira.

Team owners first add it under **Organization settings > Connectors > Add > Custom > Web**. Enterprise also permits the documented custom management role. Members then connect individually. These paths and role distinctions follow the [same official guide](https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp).

The server must be reachable from Anthropic's infrastructure over public HTTPS on port 443; a laptop-only or VPN-only address will fail. Custom connectors do not support file transfers. See [network and capability requirements](https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp).

## ChatGPT on the web

[Current official instructions](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt) put full custom MCP support on Business and Enterprise/Edu. Pro has read/fetch custom connections. Business creation requires an admin/owner; Enterprise/Edu can authorize developers. Do not assume Plus or Free creation access.

1. Open **Plugins > + > Add custom MCP server**. Developer Mode is unnecessary in the current interface.
2. Enter Fetchira, the public HTTPS endpoint, and OAuth authentication.
3. Acknowledge the risk warning, select **Create as a plugin**, and review discovered operations.
4. Complete OAuth, install the connection, then select it using **@** in a new conversation.

For the legacy interface, use **Settings > Apps > Create**, or the workspace equivalent: enter URL and OAuth, **Scan Tools**, authorize, then **Create**. Follow the [official guide](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt) for the interface present in your account. Workspace publishing needs an admin/owner.

Deep research permits read/fetch actions, not writes; company knowledge uses search/fetch. Use Fetchira's `search`/`fetch` interface for that retrieval workflow; its stateful research operation is unavailable there. Ordinary conversations with full MCP access can expose more operations. [Official limits](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt).

## Fetchira OAuth sign-in

On the Fetchira page, sign in to your existing account, inspect the requesting client, callback and permissions, then approve. Hosted instances sign in with a passkey at the gateway; a self-hosted installation uses its administrator password. Enter passwords only on the expected Fetchira origin. Do not paste passwords, provider keys or browser sessions into chat.

For self-hosting, `FETCHIRA_PUBLIC_URL` enables OAuth. Discovery, registration and token refresh are described in [hosted OAuth](hosted.md#oauth-connectors). The normal scope is `mcp`. Provider account management requires elevated permission; approve it only when intentionally managing credentials. OAuth sign-in does not create an upstream provider account. The server administrator configures providers separately.

## Operations and example prompts

A client scan, configured providers, permissions and account entitlements determine the actual list.

| Operation | Manual Claude | Manual ChatGPT | Directory profile when deployed |
| --- | --- | --- | --- |
| `search` | Web sources | API search with structured citations | Both |
| `read` | Extract a public URL | Extract a public URL | Both |
| `fetch` | Not listed | Citation-compatible retrieval by URL id | ChatGPT |
| `deep_research` | Starts/polls hosted research | Full MCP conversations where permitted | Both; stateful, not read-only |
| `browser` | Render a public page | Where full MCP is permitted | Both; retrieval only, no interactive clicks |
| `usage` | Provider capabilities and account quota | Where permitted | Both; caller-scoped |
| `setup` | One-time link to a Fetchira page for adding provider keys | Same as Claude | Claude only |

Provider keys never go through chat: `setup` returns a short-lived link, and the key is entered on the Fetchira page. HTTP deployments disable image creation unless the administrator enables it. Both directory profiles exclude it and the consumer web-session providers. Manual installations retain administrator-selected capabilities, subject to provider terms. A custom connection does not imply directory approval or provider authorization.

Try these prompts after connecting:

- “Use Fetchira to find primary sources explaining SQLite WAL. Include source URLs.”
- “Read https://example.com and summarize its main point.”
- “Research SQLite WAL versus rollback journals using primary sources. If a job starts, poll until it finishes.”
- “Render https://example.com and return its visible heading.”
- “Show my configured provider availability and remaining quota.”

ChatGPT's compatibility search returns URL ids, titles and citation URLs; `fetch` retrieves one of those ids. Fetchira research and ChatGPT's own deep research are separate workflows. Hosted Fetchira research returns a job token after up to 45 seconds; poll it with `deep_research`. Results are scoped to the initiating API key and expire 24 hours after completion. A disconnected client does not cancel a hosted research job. See [hosted behavior](hosted.md).

## Troubleshooting

| Symptom | Check and recovery |
| --- | --- |
| Add/Create is absent | Verify plan and workspace role against the linked official help page. Ask the workspace owner to enable access. |
| Endpoint fails to connect | Use the exact `/mcp` path, trusted TLS, public DNS and a reachable server. Claude requires port 443. Forward `/oauth/*`, `/.well-known/*` and Authorization without caching; see [proxy setup](hosted.md#oauth-connectors). |
| Repeated sign-in or access denied | Check the origin and consent. Reconnect after grant expiry/revocation. A revoked or wrong-audience token must fail, never downgrade to anonymous access. |
| Missing operations or mismatched schemas | Check permissions, providers and profile. A workspace admin must refresh/review updated actions; ChatGPT keeps a snapshot, as its [help page explains](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt). |
| Quota exhausted, research unavailable or job missing | Wait for a quota reset or select another authorized configured provider. Use a full MCP conversation for stateful research. Poll with the same connection/key within 24 hours; reconnecting may produce a different key. Never invent a completed result. |
