# Distribution

`distribution/fetchira.json` and the package version in `Cargo.toml` generate the channel manifests. Run `node tools/gen_manifests.js` after editing either; `node tools/gen_manifests.js --check` reports drift, including copied skills, licenses and icons. Curated bundles share `distribution/skills/fetchira-mcp/`; native installs retain the unrestricted guidance under `skills/`. CI also runs `node tests/manifests.js`. The icon was copied from Fetchira's website `public/icon-512.png`.

Generated bundles launch `npx -y fetchira@0.1.27 serve`; their pin follows Cargo. Direct registrations in the install guides use `@latest`. Curated bundles set `FETCHIRA_DISABLE=chatgpt_web,gemini_web,grok_web,create_image`. Provider API keys are optional environment variables; keyless providers need no setup. Calls can consume provider quotas or paid balances. Local stdio requires Node.js/npm on macOS or Linux; native Windows is unsupported.

| Channel | Install | Artifact | Release path | Owner action | Status / last tested |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `claude plugin marketplace add ImmuneFOMO/fetchira`, then `claude plugin install fetchira@fetchira` | `.claude-plugin/marketplace.json`, `plugins/fetchira/` | Generated in release PR; users refresh own marketplace | Submit bundle separately for official directory review | Local marketplace install and MCP connection passed / 0.1.27; strict validation previously passed / 0.1.25 |
| Cursor | Add repository through plugin settings | `.cursor-plugin/marketplace.json`, `plugins/fetchira/.cursor-plugin/plugin.json` | Generated in release PR; public updates reviewed manually | Submit public repository at marketplace portal | Cursor CLI reports ready and lists all five tools / 0.1.27; GUI marketplace install untested |
| Codex / OpenAI | `codex plugin marketplace add ImmuneFOMO/fetchira`; install through desktop Plugins Directory | `.agents/plugins/marketplace.json`, `plugins/fetchira/plugin.json` | Generated in release PR; public ZIP upload is manual | Verify desktop install; obtain partner eligibility for local public MCP submission | Direct MCP registration/list passed / 0.1.27; local marketplace/schema previously passed / 0.1.25; desktop untested |
| Gemini CLI | `gemini extensions install https://github.com/ImmuneFOMO/fetchira --consent` | Root `gemini-extension.json`; focused `distribution/gemini/`; release `darwin.fetchira.tar.gz`, `linux.fetchira.tar.gz` | cargo-dist builds focused archives and attaches them to GitHub Release | Add `gemini-cli-extension` repository topic; gallery submission if desired | Local folder and published repository installs, focused archive layout and MCP connection passed on macOS / 0.1.27 |
| Antigravity | Validate local folder: `agy plugin validate ./integrations/antigravity --strict` | `integrations/antigravity/.antigravity-plugin/plugin.json`, `mcp_config.json`, bundled skill/icon | Generated in release PR; partner submission/update manual | Submit partner intake; verify local loading in app | CLI strict validation, local install and plugin listing passed / 0.1.27; app tool execution untested |
| Kiro | Add Custom Power, select `plugins/fetchira` folder | Portable `plugins/fetchira/plugin.json`, `mcp.json`, skill | Generated in release PR; custom folder import | Test import in Kiro; curated listing if available | Current authoring docs confirm portable format; no runtime test / 0.1.25 preparation |
| Raycast | [Manual MCP setup](../integrations/raycast/README.md#manual-mcp-installation) | Candidate MIT Store adapter in `integrations/raycast/` | Generated manifests plus hand-written `src/search.tsx`; excluded from publishing automation | Test Search Web command and MCP server in Raycast before Store submission | Manifest, author and icon validation, `tsc`, `ray lint` and `ray build` pass headless; in-app runtime untested / 0.1.27 |
| MCP Registry | Clients discover `io.github.ImmuneFOMO/fetchira` after publication | `server.json`; npm `mcpName` must match | After npm publish: wait for exact npm version, checksum-verified publisher v1.8.1, GitHub OIDC publish, exact version query | Monitor release; no interactive Registry login needed | Registry API confirms active npm version 0.1.27 with `isLatest: true` / 2026-12-03 |
| Docker MCP Catalog | After upstream acceptance: enable Fetchira in Docker MCP Toolkit | `distribution/docker/server.yaml`, `readme.md`; references `Dockerfile.api` | Recipe generated from release tag; upstream rebuild/review manual | Follow [upstream review](https://github.com/docker/mcp-registry/pull/8021); update the recipe manually for later releases | Recipe pinned to `c43d6fa` passed upstream validation/build and was submitted on 2026-12-01 / 0.1.27; catalog acceptance unverified |
| Hermes | `hermes plugins install fetchira`, then `hermes plugins enable fetchira`; install binary separately | Existing `integrations/hermes/` | Existing manifest has no version-bearing fields and uses native binary on PATH | Maintain native binary; confirm upstream catalog ingestion | Integration preserved; no Hermes runtime test in this change |

## Verification on 2026-12-03

`python3 tests/install_by_asking.py --version 0.1.27 --local-bundles` uses an isolated
HOME, Fetchira home and npm cache, without provider credentials or a preinstalled Fetchira.
The pinned published npm package reported `fetchira 0.1.27`, completed MCP initialization
and tool discovery, and returned a source URL from a keyless Keenable search. Claude and
Gemini connected to the checkout bundles; Cursor listed all five API-profile tools;
OpenCode 1.19.6 connected; Codex added/listed its direct MCP registration; Antigravity
validated, installed and listed the local plugin. These client commands do not constitute
an agent-executed search in every app. Cline's executable is absent, so Cline runtime
installation and tool execution remain untested.

With the `search` ("Search Web") command in `integrations/raycast/src/search.tsx`, Raycast's
pinned CLI passes `tsc --noEmit`, `ray lint`, and `ray build` headless (including manifest,
author, and icon validation). Neither the Search Web command nor the bundled MCP server
(or the [official manual MCP form](https://manual.raycast.com/ai/model-context-protocol))
has been tested inside the Raycast app yet, so Store submission still requires an in-app
check and no publication was attempted.

## Gemini release behavior

The documented repository install command is `gemini extensions install https://github.com/ImmuneFOMO/fetchira`. Gemini first checks GitHub Releases. On the tested CLI, a generic asset is selected only when the release has one asset; Fetchira releases also contain binaries and checksums. The workflow therefore supplies `darwin.fetchira.tar.gz` and `linux.fetchira.tar.gz`, which match the documented platform prefixes. Each archive has `gemini-extension.json`, `FETCHIRA.md` and `references.md` at its root, and no `skills/` directory. The extension adds only the focused context and one MCP server.

The tested CLI rejects a local `.tar.gz` as a source. Extract it, then run `gemini extensions install <extracted-folder> --consent`; this was previously verified in a temporary HOME. On 2026-12-03, `python3 tests/install_by_asking.py --version 0.1.27 --clients gemini` installed from the public repository on macOS and connected. The installed manifest used `FETCHIRA.md` at its root, pinned `fetchira@0.1.27`, and contained no `skills/` directory, confirming the focused release asset rather than the repository fallback. Linux asset selection and gallery acceptance remain untested.

A Git/source install that falls back to the repository root loads `distribution/gemini/FETCHIRA.md` as context. It also exposes the repository's three skill variants: `fetchira`, `fetchira-cli`, and `fetchira-mcp`. Use the focused folder or release archive when only MCP guidance should be available. The root manifest remains for gallery discovery.

## Release maintenance

The release-plz PR changes Cargo's version. `sync-manifests.yml` handles same-repository `release-plz-*` PR branches, regenerates all artifacts, and commits with `RELEASE_PLZ_TOKEN` so the new push triggers CI. A no-change run creates no commit. The normal CI drift check prevents merging a version bump with stale manifests.

cargo-dist runs `tools/package_gemini.sh` as an extra-artifact build. The npm reusable workflow checks generated versions before publishing. A rerun skips npm publication only when the exact version already exists with matching name, version, MCP name, license, homepage, executable mapping and repository; only HTTP 404 permits a new publish, while other lookup failures stop the job. It waits up to 300 seconds for npm visibility, then verifies the pinned publisher archive against a fixed SHA-256 before authenticating with GitHub OIDC. It confirms both the Registry record version and its npm package version. Its caller grants only `contents: read` and `id-token: write`, configured through `[dist.github-custom-job-permissions.publish-npm]` so `dist generate` preserves them. The manifest-sync workflow uses a read-only default token; checkout and push use `RELEASE_PLZ_TOKEN`. These workflows were inspected locally, not executed against publishing services.

Raycast's canonical lockfile is `integrations/raycast/package-lock.json`, and its adapter-local `LICENSE` is canonical too. Update `raycast.apiVersion` in the definition and refresh the adapter lockfile with npm when changing its dependency. The generator validates the declared dependency and resolved API version, then patches only the lockfile's root name/version fields. The adapter dependency requires Node.js >=22.22.2. No root npm or Rust dependency was added.

## Official references

- [Portable manifest schema](https://agent-plugins.org/schemas/1.0.0/plugin.schema.json), [MCP schema](https://agent-plugins.org/schemas/1.0.0/mcp.schema.json), [OpenAI/Codex packaging and marketplace](https://developers.openai.com/codex/plugins/build).
- [Claude plugin reference](https://code.claude.com/docs/en/plugins-reference), [marketplaces](https://code.claude.com/docs/en/plugin-marketplaces), [Cursor plugin reference](https://cursor.com/docs/plugins/building).
- [Gemini manifest reference](https://geminicli.com/docs/extensions/reference/), [release archive and gallery rules](https://geminicli.com/docs/extensions/releasing/), [Antigravity schema](https://antigravity.google/schemas/v1/plugin.json), [authoring](https://antigravity.google/docs/build-plugins), [Kiro authoring](https://kiro.dev/docs/powers/create/).
- [Raycast manifest and MCP configuration](https://developers.raycast.com/information/manifest), [live schema](https://www.raycast.com/schemas/extension.json), [Store requirements](https://developers.raycast.com/basics/prepare-an-extension-for-store).
- [MCP Registry schema](https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json), [publishing workflow](https://modelcontextprotocol.io/registry/github-actions), [publisher v1.8.1](https://github.com/modelcontextprotocol/registry/releases/tag/v1.8.1), [Docker catalog contribution guide](https://github.com/docker/mcp-registry/blob/main/CONTRIBUTING.md), [Docker recipe types](https://github.com/docker/mcp-registry/blob/main/pkg/servers/types.go).
