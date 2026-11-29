# Install Fetchira for this client

Use the path below for the client you are running in. Preserve existing settings and
registrations; if Fetchira is already connected, verify it before installing again.
Requires macOS or Linux and Node.js/npm. Native Windows is unsupported; WSL needs its
own installation. Install on the host where the client runs, including remote hosts.

## Claude Code

```sh
claude plugin marketplace add ImmuneFOMO/fetchira
claude plugin install fetchira@fetchira
```

Before the next release, use the absolute checkout path instead of `ImmuneFOMO/fetchira`.
The plugin starts its generated release pin and includes the usage skill.

## Codex

```sh
codex mcp add fetchira -- npx -y fetchira@latest serve
```

Alternatively, add the local marketplace with `codex plugin marketplace add /absolute/path/to/fetchira`
and install Fetchira from the Plugins Directory. Choose one route to avoid duplicate servers.

## Gemini CLI

```sh
gemini extensions install https://github.com/ImmuneFOMO/fetchira --consent
```

Before the next release, replace the URL with `/absolute/path/to/fetchira/distribution/gemini`.

## Antigravity

From a checkout of this repository:

```sh
agy plugin install ./integrations/antigravity
```

This installs the extension bundle from its actual plugin root. A partner listing is
not required for local installation.

## Cursor and VS Code

Use the [install links or client JSON](docs/AGENT_SETUP.md#cursor-and-vs-code).
For Cursor, merge the generic snippet below into `~/.cursor/mcp.json`.
For VS Code's Copilot harness, merge it into `~/.copilot/mcp-config.json`
(or `$COPILOT_HOME/mcp-config.json`). Do not replace the surrounding configuration.

## OpenCode

```sh
opencode mcp add fetchira -- npx -y fetchira@latest serve
```

## Other clients

For a client supported by the native installer:

```sh
npx -y fetchira@latest install --mcp --agents detected
```

`detected` selects existing Fetchira registrations first, otherwise present clients.
If none are detected, select a supported name from the error; do not select all clients.
For an existing native binary, use `fetchira install --mcp --agents detected`.
Without Node.js, [install the native binary](docs/setup.md#install) with the curl installer.
For any client accepting `mcpServers`, merge this entry into its own configuration:

```json
{
  "mcpServers": {
    "fetchira": {
      "command": "npx",
      "args": ["-y", "fetchira@latest", "serve"],
      "env": { "FETCHIRA_DISABLE": "chatgpt_web,gemini_web,grok_web,create_image" }
    }
  }
}
```

Direct configurations use `@latest` so npm resolves the current release on startup.
Plugin and extension manifests pin the release they ship; update the bundle to update
that pin. No setup wizard is needed for MCP.

## Verify

Restart or reload the client. Check its server list (`claude mcp list`, `codex mcp list`,
`gemini mcp list`, `cursor-agent mcp list`, or `opencode mcp list`) and inspect Fetchira's
tools: `search`, `read`, `deep_research`, `browser`, and `usage` are available without keys.
Codex's list shows registration, not a connection test; call a tool to verify execution.
Antigravity shows plugin servers in `agy plugin list` (Fetchira with one MCP server);
`agy mcp list` does not include them.
Run one keyless `search` with `{"query":"Rust programming language","provider":"keenable","max_results":1}`
and confirm a source URL in the tool result. If new tools are unavailable until the client
restarts, run the same check from a shell:
`npx -y fetchira@latest search "Rust programming language" --provider keenable --max 1`.
An error or empty response is not a passing search; report it and retry later or select
another available keyless provider.

API keys are optional. Never ask for or paste keys into chat; use the client's protected
secret or environment flow when the user chooses a keyed provider. Do not run browser
login, paid research, or image generation as an installation check.
See [setup](docs/setup.md) for provider choices, native installation, and troubleshooting.
