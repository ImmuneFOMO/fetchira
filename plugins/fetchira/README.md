# Fetchira

Web search, page reading and deep research across configured providers.

Requires Node.js/npm and macOS or Linux. Starts `npx -y fetchira@0.1.27 serve` over local stdio.

Install with Claude Code:

```sh
claude plugin marketplace add ImmuneFOMO/fetchira
claude plugin install fetchira@fetchira
```

Cursor and Codex can discover this bundle through the repository marketplaces. Kiro can import this folder as a custom Power.

The profile sets `FETCHIRA_DISABLE=chatgpt_web,gemini_web,grok_web,create_image`. Consumer web sessions and image generation are disabled. Keyless providers work without configuration; optional provider API keys are inherited from the host environment. No login or interactive setup is needed. Requests go to the selected provider and may use its quota or paid balance.

[Source and setup](https://github.com/ImmuneFOMO/fetchira) · [License](LICENSE)
