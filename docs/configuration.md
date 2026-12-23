# Configuration and troubleshooting

[Home](../README.md) · [Setup](setup.md) · [CLI](cli.md) · [Hosted](hosted.md)

## Files and environment

Fetchira uses `$FETCHIRA_HOME`, otherwise `$XDG_CONFIG_HOME/fetchira`, otherwise
`~/.config/fetchira`. The directory holds `fetchira.toml`, `usage.db`, captured sessions,
image outputs and update state. A relative `db_path` is resolved inside that directory. To move
or copy a setup, take the whole directory, not single files.

Keys come from the process environment or `$FETCHIRA_HOME/.env` (default
`~/.config/fetchira/.env`); variables already set in the process take precedence. A `.env` in
the working directory or its parents is ignored. Use absolute paths when setting
`FETCHIRA_HOME` or `XDG_CONFIG_HOME`.

Without `fetchira.toml`, Fetchira uses a built-in config: one keyless account for each
keyless provider (`keenable`, `jina`, `openalex`, `gdelt`) and one for each API-key provider
whose key variable is set and not blank. The variable is the provider id in upper case plus
`_API_KEY`, for example `TAVILY_API_KEY`, `YOU_API_KEY` or `SERPAPI_API_KEY`; it is read only
for providers that need a key. A keyless provider uses a key only when you add that account
explicitly with `fetchira add`. Web-session providers are not included. Without a
`fetchira.toml`, any `<ID>_API_KEY` in its home `.env` or in the environment it starts with becomes
an account and can be spent. The first `fetchira add`, `fetchira priority` or dashboard change
writes the accounts visible at that moment to `fetchira.toml`; from then on only the file
counts, so add later keys with `fetchira add`. An existing file with no accounts means no
providers. The hosted server does not use the built-in config.

A minimal configuration using an environment-backed key:

```toml
[[account]]
provider = "serper"
label = "serper-1"
api_key = "env:SERPER_API_KEY"
```

Keep `SERPER_API_KEY` in the process environment or the Fetchira home `.env`. See
[fetchira.toml.example](../fetchira.toml.example) and [.env.example](../.env.example) for the
supported fields; enable only the accounts you use. Local config can contain plaintext API
keys. Hosted mode encrypts stored provider credentials with its persistent master key.
Treat the data directory and backups as private: debug logs can contain queries and results.

## Accounts and routing

```sh
fetchira providers
fetchira add serper --key 'KEY' --label serper-work
fetchira add gemini_web
fetchira list
fetchira usage serper
```

`list` (alias `accounts`) shows account readiness. `usage` shows the compact model/quota
snapshot; `usage PROVIDER` adds supported operations and options. Web sessions expire:
`fetchira login LABEL` captures a fresh session for an existing account. For a session file,
use `fetchira session LABEL --file session.json`. Remove an account with
`fetchira remove LABEL` only when its saved configuration and session are no longer needed.

The router tries configured providers in priority order and chooses an account by remaining
allowance. Unsupported providers are skipped. Without a custom order, each account is ranked:
accounts that just failed or ran dry wait behind the healthy ones (a failure for 10 minutes, a
rejected web session or a spent one-time balance for an hour; an unreadable or missing page or a
bad argument doesn't count as a failure); for `topic=news` or `topic=academic` the niche providers
come next as a block; then heavy backends go behind the rest (web chats for search, ChatGPT for
images and deep research, since it drives a browser), and so do providers whose recent searches
took over 6 s or reads over 10 s (plain calls measured over the last 20 minutes, after which they
are tried again). Next come the renewing allowances that your call rate over the last day can't use
up together before they reset, best benchmark first, so subscriptions and monthly credits are not
left idle. Free daily searches and reads are not counted there, daily research and image limits
are. With `domains` or `recency` set, providers that filter natively lead the rest, which otherwise
follow the built-in benchmark order. Accounts of one provider go free rate-limited first, then the
soonest reset, then the most left. A plain search that takes over 20 s or a plain read over 30 s
moves on to the next provider, unless the call names one. A running MCP server re-reads API
balances older than 6 hours in the background, so a spent account comes back after a top-up or
renewal without a user call waiting on the check. Change the order with:

```sh
fetchira priority
fetchira priority search serper,tavily,exa
fetchira priority deep_research gemini_web,parallel
fetchira priority search reset
fetchira priority reset
fetchira priority restore
```

`fetchira priority reset` saves all your custom orders before it removes them, and so does the
upgrade to smart routing, except on a server; `fetchira priority restore` brings them back.

Capabilities with configurable priority are `search`, `read`, `deep_research`, and `image`.
A custom order is followed as written; accounts within a provider still go by the allowance
that would expire first. Unlisted providers follow the listed ones in built-in
order, which ranks providers by public search, research and scraping benchmarks; `topic=academic` adds OpenAlex and `topic=news` adds
GDELT.

`fetchira routing spend free` puts one-time grants, dollar balances, pay-as-you-go and top-up
credits behind rate-limited and renewing allowances, also when `domains` or `recency` is set.
Accounts that just failed or ran dry, providers outside a `topic` block, and heavy or slow
providers (such as web chats for search) still come after them. The default `quality` follows the
benchmark order instead. `fetchira routing` shows the current setting, and
`fetchira routing spend quality` restores it. It is stored in `fetchira.toml`:

```toml
[routing]
spend = "free"
```

Running local MCP servers pick up accounts, logins, priority, routing, proxies and keys in the
home `.env` within a few seconds. Variables set in the agent's own environment, `FETCHIRA_*`
settings, `db_path` and `[remote]` still need a restart. The dashboard and
`fetchira server` read `.env` only at start; restart `fetchira server` processes after changing
their configuration through the CLI. Dashboard changes reload its router.

On macOS and Linux, agents that use the same home share one background Fetchira process. It
starts with the first agent and exits 5 minutes after the last one disconnects. After a ChatGPT
call it keeps the browser open for 3 minutes, so the next call is faster. Set
`FETCHIRA_NO_DAEMON=1` in an agent's environment to give it its own server. Agents in a macOS
sandbox always get their own. On Linux, set it for sandboxed agents, because the shared process
has the network and file access of the agent that started it.

A `--provider` argument restricts the request to that backend; it does not fall back to a
different provider. A returned session also pins the account, so a follow-up cannot silently
continue another conversation. Provider plans, balances and limits are authoritative. Where a
provider reports its real remaining balance, Fetchira caches it and routes on it, counting its
own calls down between reads; built-in quotas are only estimates for providers that report
nothing. A web account that used up its estimate goes by its live limit, or else waits behind the
others until the provider itself refuses. An explicit `quota` (or, for deep research, `dr_quota`) caps a live balance, so it can
hold back a paid one; set `reset`/`dr_reset` to match your plan. A forced provider still obeys
these limits. An optional `model` on a `chatgpt_web` or `gemini_web` `[[account]]` sets the default
model (and, for ChatGPT, thinking level such as `"gpt-6.2 high"`) used when a call omits `model`.
Unset, or once ChatGPT no longer offers that model, the provider's own default is used. Passing
`model` on a call overrides it for that call only and doesn't change what is selected in the account
itself.

`FETCHIRA_DISABLE=create_image,grok_web` switches off MCP tools and providers by name: a listed
tool is left out of the tool list and its calls are refused, and a listed provider is never
routed to, even with a saved key or session. Unknown names are logged as a warning. It cannot be
combined with a `[remote]` endpoint.

Dollar balances are real balances; the displayed `≈` call counts are estimates that vary by
operation and plan. Steel requests use its proxy: the Launch plan requires a paid $10 deposit
to enable it, even with free credits ([Steel pricing](https://docs.steel.dev/overview/pricinglimits)).

Temporary rate limits cause failover and a retry delay, not monthly quota exhaustion.
Confirmed insufficient-credit responses trigger a separate quota check after a one-minute
cooldown. A fresh positive balance restores routing after a top-up; providers without a readable
balance get a single probe per cooldown. Configured local ceilings still apply. If no account
can serve the request, Fetchira returns an error with the available provider information.

## Proxies and logging

```sh
fetchira proxy LABEL http://user:password@proxy.example:8080
fetchira proxy LABEL pool
fetchira proxy LABEL direct
```

`pool` needs `[proxy_pool]` in the config; see the example file. Accounts keep a stable pool
assignment. Provider availability can depend on the account's region and proxy. A proxy can be
`http`, `https` or `socks5`, with or without a login, and ChatGPT's browser uses it too. In a URL,
percent-encode special characters of the login (`%25` for `%`); `ip:port:user:password` is taken as
it is.

Logs go to stderr; set `RUST_LOG=fetchira=debug` for diagnostics. The shared local server writes
its log to `run/daemon.log` in the config directory instead and keeps the level it was started
with, so to debug one agent also set `FETCHIRA_NO_DAEMON=1` for it. The dashboard Debug tab uses a bounded request/response log (24-hour retention by default). Disable capture with:

```toml
[debug_log]
enabled = false
```

## Troubleshooting

| Symptom | Check or fix |
|---|---|
| `fetchira: command not found` | Add the installation directory to `PATH`; see [setup](setup.md#install). |
| Bare command waits or opens a dashboard | Use `fetchira search ...` for CLI, `fetchira serve` for MCP, or `fetchira ui` for the dashboard. |
| `NO KEY`, `NEEDS LOGIN`, or no usable accounts | Check the same `FETCHIRA_HOME` is used by the shell and agent; add the missing key or run `fetchira login LABEL`. |
| Temporary `429` | Respect the returned retry delay or use another configured provider; do not reset monthly counters for a minute limit. |
| Provider reports insufficient credits | Check `fetchira usage PROVIDER` and the provider dashboard; top up or choose another account/provider. |
| Hosted call rejects a file attachment | Laptop attachments require local mode for both CLI and MCP. Disconnect the remote or use a separate local home. |
| Unknown model or mode | Read `fetchira usage PROVIDER`; omit the model to use its default. |
| Parse error during installation or configuration | Fix the named file; Fetchira refuses to overwrite malformed config. |
| Agent cannot find MCP or the skill | Check the absolute binary/config path, selected skill variant, and restart the agent; see [setup](setup.md). |
| Research/image is pending | Pass the newest returned session to the same tool; see [CLI sessions](cli.md#sessions-and-research). |
| Hosted auth, browser or update failure | Follow [hosted verification](hosted.md#verification) and check the server logs. |

## Updates and removal

Run `fetchira update` (alias `fetchira upgrade`) or click **Update** in the dashboard.
The updater uses Homebrew for a Homebrew installation and release archives for a standalone
binary. It reports progress or an actionable error in place. Hosted updates have a separate
[backup and rollback procedure](hosted.md#updates-and-rollback).

Accounts, sessions, usage and settings stay in the existing data directory. The new process
migrates the database and refreshes existing agent skills automatically, including when it
starts through MCP or restarts the dashboard. Replaced skill files are backed up, stale
Homebrew launchers are repaired, and your CLI/MCP choices and other server settings stay unchanged.
No separate migration command is needed. Already-running agents load the new executable when
restarted; active work is not terminated. Use **Setup & agents** to deliberately change integrations.

A plugin host that runs Fetchira sets `FETCHIRA_MANAGED_BY` to its name in the environment it
starts Fetchira with, and owns updates: then `fetchira update` and the dashboard **Update** refuse,
Fetchira does not check for or announce new releases, starting Fetchira leaves agent skills,
launchers and MCP configs alone, the home `.env` is not read, and the request debug log stays off
whatever `[debug_log]` says.

To stop using Fetchira, remove its MCP entry from the clients you configured, remove the
installed Fetchira skill folder, and uninstall the binary using its installation method.
Keep the data directory until you have saved any sessions, images or backups you need.
