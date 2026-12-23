# Fetchira for Raycast

Search the web, read pages, and run deep research with Fetchira in Raycast.

Requires macOS with [Node.js and npm](https://nodejs.org/) installed. The MCP tools also require Raycast AI.

## Commands

- **Search Web**: Searches the web using your configured Fetchira providers (or keyless providers without setup) and lets you open results in the browser or copy their URLs. Does not require Raycast AI.

## Manual MCP installation

Open **Install MCP Server** in Raycast (or **Manage MCP Servers → Install New Server**).
Use these fields, following [Raycast's MCP guide](https://manual.raycast.com/ai/model-context-protocol):

| Field | Value |
| --- | --- |
| Name | Fetchira |
| Transport | Standard Input/Output |
| Command | `npx` |
| Arguments | `["-y","fetchira@0.1.27","serve"]` |
| Environment | `FETCHIRA_DISABLE=chatgpt_web,gemini_web,grok_web,create_image` |

If Raycast cannot find npm, use the absolute path from `command -v npx` and restart Raycast
after changing PATH. Install the server, confirm **Running** and its tools in **Manage MCP
Servers**, then ask `@fetchira` to search using a keyless provider. A listed server alone
does not verify a tool call. Manual installation does not require a Store extension.

Provider API keys are optional. Keyless providers work without configuration. Add any provider API keys to the server's Environment fields or use existing Fetchira accounts on this computer. Requests go to the selected provider and may use its quota or paid balance. Consumer web sessions and image generation are disabled.

## Store bundle status

This folder contains a candidate Store extension, not a published extension.
With the pinned Raycast CLI, `npm run lint`, `npx tsc --noEmit`, and `npm run build`
pass headless, including manifest, author, and icon validation. The Search Web command
and bundled MCP server have not been tested inside the Raycast app yet, so Store
submission still requires an in-app check.

[Source and setup](https://github.com/ImmuneFOMO/fetchira)

This adapter is MIT-licensed. The Fetchira executable uses Apache-2.0.
