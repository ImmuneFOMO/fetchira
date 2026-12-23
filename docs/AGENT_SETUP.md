# Set up Fetchira for the user

Install Fetchira and connect the user's selected clients without a terminal prompt. Keep existing client settings and provider accounts.

## 1. Connect this client

Start with [llms-install.md](../llms-install.md) for the client decision path.
Local MCP requires macOS or Linux and Node.js/npm; API keys are optional.
Direct registrations launch `npx -y fetchira@latest serve`. Generated plugin and
extension bundles launch their own release pin from `distribution/fetchira.json`.
Update the bundle to change that pin; direct registrations resolve the latest npm
release at startup. Choose one route per client and preserve unrelated settings.

| Client | Install |
| --- | --- |
| Claude Code | `claude plugin marketplace add ImmuneFOMO/fetchira`, then `claude plugin install fetchira@fetchira` |
| Codex | `codex mcp add fetchira -- npx -y fetchira@latest serve` |
| Gemini CLI | `gemini extensions install https://github.com/ImmuneFOMO/fetchira --consent` |
| Antigravity | From this checkout: `agy plugin install ./integrations/antigravity` |
| Other supported clients | `npx -y fetchira@latest install --mcp --agents detected` |

Codex can also add this checkout with `codex plugin marketplace add /absolute/path/to/fetchira`
and install through the Plugins Directory.

OpenCode: `opencode mcp add fetchira -- npx -y fetchira@latest serve`.

### Cursor and VS Code

[Install in Cursor](https://cursor.com/en/install-mcp?name=fetchira&config=eyJjb21tYW5kIjoibnB4IiwiYXJncyI6WyIteSIsImZldGNoaXJhQGxhdGVzdCIsInNlcnZlIl0sImVudiI6eyJGRVRDSElSQV9ESVNBQkxFIjoiY2hhdGdwdF93ZWIsZ2VtaW5pX3dlYixncm9rX3dlYixjcmVhdGVfaW1hZ2UifX0%3D) · [Install in VS Code](https://vscode.dev/redirect/mcp/install?name=fetchira&config=%7B%22command%22%3A%22npx%22%2C%22args%22%3A%5B%22-y%22%2C%22fetchira%40latest%22%2C%22serve%22%5D%2C%22env%22%3A%7B%22FETCHIRA_DISABLE%22%3A%22chatgpt_web%2Cgemini_web%2Cgrok_web%2Ccreate_image%22%7D%7D)

Both links configure the same `npx -y fetchira@latest serve` command with the API-only
profile used by the generated manifests. Links open the client's installation preview;
review and finish installation there. The HTTPS redirects let GitHub render the links.

For a headless install, merge the JSON in [llms-install.md](../llms-install.md#other-clients)
into `~/.cursor/mcp.json` or, for VS Code's Copilot harness,
`~/.copilot/mcp-config.json` (`$COPILOT_HOME/mcp-config.json` when set).
The older VS Code Local harness uses a `servers` object in its `mcp.json` instead of
`mcpServers`; see [client documentation](https://code.visualstudio.com/docs/copilot/customization/mcp-servers).
If a GUI cannot find npm, use the absolute `npx` path from `command -v npx`.

For a native install without Node.js, use the [curl installer](setup.md#install), then
`fetchira install --mcp --agents detected`. An existing binary can use that registration
command directly. Keep the same Fetchira home to retain configured providers.

## 2. Configure providers

Sections 2 and 3 use a [native binary installation](setup.md#install). Plugin-only
users can skip them and verify keyless MCP directly in section 4.

```sh
fetchira providers
fetchira list
fetchira add serper --key "$SERPER_API_KEY"
```

Choose a provider for the user's task from `fetchira providers`; signup links are in [setup](setup.md#choose-providers). Run `add PROVIDER --key` only with a key already supplied through a protected execution environment. Never ask for secrets in chat or print them in logs. Omitting `--key` prompts interactively for API-key providers.

The user creates accounts, approves payments, and completes web-session logins themselves. For web providers, `fetchira add PROVIDER` opens browser login; use the exact identifier from `fetchira providers`. Do not copy unrelated browser profiles or cookies. Keyless providers can cover some operations without an account.

## 3. Register clients without prompts

```sh
fetchira install --mcp --agents detected
```

This registers MCP and installs its usage skill where supported. `detected` selects clients with existing Fetchira registrations if any exist; otherwise it selects present clients. It is the default when a mode flag is given. No detected clients produces an error; select names explicitly:

```sh
fetchira install --both --agents codex-cli,cursor
fetchira install --mcp --agents "Claude Code,Gemini CLI"
```

Use `--both` for MCP with CLI fallback, or `--cli` for shell instructions only. `--agents all` selects every supported target for that mode. Names and hyphenated slugs are case-insensitive; an unknown name prints valid slugs. CLI mode accepts only skill-supported clients, whose directories must already exist. Add `--remove-mcp` only with `--cli` to remove selected Fetchira registrations after their skills install successfully. Other servers are preserved. Without it, existing MCP registrations remain.

Use the same Fetchira home for all commands: `$FETCHIRA_HOME`, otherwise `$XDG_CONFIG_HOME/fetchira`, otherwise `~/.config/fetchira`. The installer records that home in client registrations. `fetchira install --refresh` updates existing skills and launchers; bare `fetchira install` remains interactive.

If automatic registration fails, use the [client configuration examples](setup.md#use-it): back up the config, merge the Fetchira entry, preserve other settings, and use absolute executable and home paths. Separate users, profiles, containers, and remote machines need their own registrations.

## 4. Verify

Reload the client, check that Fetchira lists its tools, then call keyless `search` with
`{"query":"Rust programming language","provider":"keenable","max_results":1}`.
Confirm the actual tool result contains a source URL. A server entry alone does not
verify execution; empty results and provider errors should be reported.
See [the verification checklist](../llms-install.md#verify) for client list commands.
Image tools appear only after a supporting web provider is logged in and enabled.

## 5. Connect a team to a host

For an API-only host with HTTPS and OAuth, start with [Self-host with Caddy](self-host.md).
Claude and ChatGPT can connect directly to that server through OAuth; other clients can
use the native bridge below with a scoped key.

The administrator configures providers on the host and follows [hosted deployment](hosted.md) for persistent state, master key, private admin setup, and HTTPS. In the host's service configuration environment:

```sh
fetchira server
```

In another shell using that same configuration, issue one access key per teammate:

```sh
fetchira server key create teammate "Team member"
```

Supply the URL and key securely to each teammate. On their computer:

```sh
fetchira remote set https://fetchira.example.com/mcp --key "$FETCHIRA_API_KEY"
fetchira remote check
fetchira install --mcp --agents detected
fetchira usage
```

CLI and MCP calls now use the host's configured providers, subscriptions, and shared quota. Teammates receive Fetchira keys, not provider credentials. Provider sharing terms still apply. `fetchira serve` is the local stdio launcher; `fetchira server` is the HTTP host. `fetchira remote disconnect` clears the saved connection and returns to local accounts.

Client command references: [Claude Code plugins](https://code.claude.com/docs/en/discover-plugins),
[Codex MCP](https://developers.openai.com/codex/mcp/),
[Gemini CLI extensions](https://geminicli.com/docs/extensions/),
[Antigravity plugins](https://antigravity.google/docs/plugins),
[Cursor install links](https://cursor.com/docs/context/mcp/install-links), and
[VS Code installation URLs](https://code.visualstudio.com/api/extension-guides/ai/mcp).
