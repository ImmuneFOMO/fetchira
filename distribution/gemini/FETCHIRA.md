
# Fetchira MCP

Use the tools the host lists: `search`, `read`, `deep_research`, `browser` and `usage`.
Load deferred tool definitions before calling them, and use their exact names and schemas.
Do not shell out to the CLI or start setup or login flows.

Use `search` for current facts, `read` for a known URL, and `deep_research` for work
that needs several sources. `browser` reads JavaScript-heavy pages through a provider;
it does not control the user's browser.

Cite inspected source URLs. Empty results and fetched error pages are not evidence.
Report pending research as pending, and provider errors as errors.

Read `references.md` for provider options, quotas and error handling.
