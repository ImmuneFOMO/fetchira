![Fetchira](docs/fetchira.webp)

# Fetchira

Website and docs: [fetchira.dev](https://fetchira.dev)

[![ImmuneFOMO/fetchira MCP server](https://glama.ai/mcp/servers/ImmuneFOMO/fetchira/badges/score.svg)](https://glama.ai/mcp/servers/ImmuneFOMO/fetchira)

Web search, page reading, deep research and image generation through one router. Use the
CLI or connect your agent through MCP. Bring an API key or a supported web session;
Fetchira routes requests across your configured accounts and providers.

![One tool list for every provider](docs/providers.png)

Fetchira covers 24 providers, 21 through APIs and 3 through browser sessions, behind six MCP
tools. Connected one by one, the 17 providers that publish an official MCP server add about
95k tokens of tool definitions to every request, a median of 3.7k per server; the whole
Fetchira tool list is about 2.7k. One router picks the account with quota left, fails over on
errors and keeps every provider's limit in one place. Provider names and logos belong to their
respective owners.

## Start locally

[![Install in Cursor](https://img.shields.io/badge/Cursor-Install-222222?style=flat-square)](https://cursor.com/en/install-mcp?name=fetchira&config=eyJjb21tYW5kIjoibnB4IiwiYXJncyI6WyIteSIsImZldGNoaXJhQGxhdGVzdCIsInNlcnZlIl0sImVudiI6eyJGRVRDSElSQV9ESVNBQkxFIjoiY2hhdGdwdF93ZWIsZ2VtaW5pX3dlYixncm9rX3dlYixjcmVhdGVfaW1hZ2UifX0%3D)
[![Install in VS Code](https://img.shields.io/badge/VS_Code-Install-007ACC?style=flat-square)](https://vscode.dev/redirect/mcp/install?name=fetchira&config=%7B%22command%22%3A%22npx%22%2C%22args%22%3A%5B%22-y%22%2C%22fetchira%40latest%22%2C%22serve%22%5D%2C%22env%22%3A%7B%22FETCHIRA_DISABLE%22%3A%22chatgpt_web%2Cgemini_web%2Cgrok_web%2Ccreate_image%22%7D%7D)

Install and open the dashboard with one command (macOS or Linux, needs Node.js):

```sh
npx -y fetchira
```

Or install on macOS with Homebrew:

```sh
brew install ImmuneFOMO/tap/fetchira
```

On Linux or macOS without Homebrew:

```sh
curl -fsSL https://raw.githubusercontent.com/ImmuneFOMO/fetchira/main/install.sh | sh
```

See [installation](docs/setup.md#install) for Linux arm64, building from source and PATH setup.

Add a provider and make a request:

```sh
fetchira add serper --key 'YOUR_SERPER_KEY'
fetchira search "latest Rust release"
fetchira read "https://example.com"
```

Get a Serper key at [serper.dev](https://serper.dev), or run `fetchira providers` to choose
another provider. Each provider has its own plan and quota; paid features can consume a
paid balance. For browser login instead of an API key, run `fetchira add gemini_web`.

MCP is optional. Run `fetchira setup` to choose local accounts or an existing hosted server.
For an agent, `fetchira install` offers CLI only, MCP, or MCP with CLI fallback, then installs
the matching skill in your selected agents. Restart the agent after installation.
`fetchira ui` opens the local dashboard.

![Local dashboard](docs/dashboard.png)

## If you're an AI agent

Start with [llms-install.md](llms-install.md) for client-specific installation, or use the
[agent setup guide](docs/AGENT_SETUP.md) for native setup and provider configuration:

```sh
fetchira providers
fetchira install --mcp --agents detected
fetchira usage
```

Supply API keys through a protected environment; never ask for secrets in chat. The user
completes web-session logins. Restart selected clients and verify a short search.
For teams, an administrator runs `fetchira server` and issues access keys; teammates connect
with `fetchira remote set URL --key KEY` and use the host's subscriptions and quota.

## Choose a guide

| I want to… | Guide |
|---|---|
| Install, connect an agent, or choose a skill | [Setup](docs/setup.md) |
| Search, research, generate images, or continue a session from a shell | [CLI](docs/cli.md) |
| Manage accounts, quotas, proxies, or troubleshoot a failure | [Configuration](docs/configuration.md) |
| Share one private server through CLI or MCP | [Hosted deployment](docs/hosted.md) |
| Run an API-only server with HTTPS and OAuth | [Self-host with Caddy](docs/self-host.md) |
| Connect from claude.ai or ChatGPT without a listing | [Web connector guide](docs/claude-and-chatgpt.md) |
| Build, test, contribute, or release | [Contributing](CONTRIBUTING.md) · [Releasing](docs/releasing.md) |

## Hosted

To use an existing server, get its URL and API key from the administrator. Run
`fetchira setup` and choose **Connect to a server** to verify access before saving.
For scripted setup, save the connection and check it:

```sh
fetchira remote set https://fetchira.example.com/mcp --key 'fk_live_...'
fetchira remote check
```

CLI and MCP both use the configured server; generated images and PDFs are saved on your
computer. Laptop file attachments require local mode through either interface.
Run your own API-only server with [HTTPS and OAuth](docs/self-host.md), or use the
[full browser-enabled deployment](docs/hosted.md).

[Apache-2.0 license](LICENSE) · [Report a security issue](SECURITY.md)
