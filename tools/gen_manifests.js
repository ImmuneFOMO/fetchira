#!/usr/bin/env node

const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');

const root = path.resolve(__dirname, '..');
const read = (file) => fs.readFileSync(path.join(root, file));
const spec = JSON.parse(read('distribution/fetchira.json'));
const version = read('Cargo.toml').toString().match(/^version = "([^"]+)"/m)[1];
const check = process.argv.includes('--check');
const portableSchema = 'https://agent-plugins.org/schemas/1.0.0/';
const { name, displayName, description, homepage, repository, author, license, keywords } = spec;
assert(description.length <= 100);
assert(displayName.length <= 30 && spec.shortDescription.length <= 30);
assert.equal(JSON.parse(read('package.json')).mcpName, spec.registryName);
const server = { type: 'stdio', command: spec.launch.command,
  args: spec.launch.args.map((arg) => arg.replace('{version}', version)), env: spec.env };
const mcp = { mcpServers: { [name]: server } };
const metadata = { name, version, description, author, homepage, repository, license, keywords };
const outputs = new Map();
const put = (file, content) => outputs.set(file, Buffer.from(content));
const json = (file, content) => put(file, `${JSON.stringify(content, null, 2)}\n`);
const bundle = 'plugins/fetchira';

json('server.json', {
  $schema: 'https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json',
  name: spec.registryName, title: displayName, description,
  repository: { url: repository, source: 'github' }, version,
  packages: [{ registryType: 'npm', identifier: name, version, transport: { type: 'stdio' },
    packageArguments: [{ type: 'positional', value: 'serve' }],
    environmentVariables: Object.entries(spec.env).map(([name, value]) => ({ name, value })) }],
});
json(`${bundle}/plugin.json`, {
  $schema: `${portableSchema}plugin.schema.json`, ...metadata,
  extensions: { 'com.openai': { interface: { displayName, shortDescription: spec.shortDescription,
    longDescription: description, developerName: author.name, websiteURL: homepage,
    composerIcon: './logo.png', logo: './logo.png' } } },
});
json(`${bundle}/mcp.json`, { $schema: `${portableSchema}mcp.schema.json`, ...mcp });
json(`${bundle}/.claude-plugin/plugin.json`, { ...metadata, icon: './logo.png' });
json(`${bundle}/.mcp.json`, mcp);
json(`${bundle}/.cursor-plugin/plugin.json`, { ...metadata, logo: './logo.png', mcpServers: './mcp.json' });
const marketplace = { name, description, owner: author, plugins: [{ name, source: `./${bundle}`, description }] };
json('.claude-plugin/marketplace.json', marketplace);
json('.cursor-plugin/marketplace.json', marketplace);
json('.agents/plugins/marketplace.json', { name, interface: { displayName }, plugins: [
  { name, source: { source: 'local', path: `./${bundle}` },
    policy: { installation: 'AVAILABLE', authentication: 'ON_INSTALL' }, category: 'Productivity' },
] });
put(`${bundle}/skills/fetchira-mcp/SKILL.md`, read(spec.skill));
for (const [file, source] of Object.entries(spec.skillFiles)) put(`${bundle}/skills/fetchira-mcp/${file}`, read(source));
put(`${bundle}/logo.png`, read(spec.icon));
put(`${bundle}/LICENSE`, read('LICENSE'));
put(`${bundle}/README.md`, `# ${displayName}\n\n${description}\n\nRequires Node.js/npm and macOS or Linux. Starts \`${server.command} ${server.args.join(' ')}\` over local stdio.\n\nInstall with Claude Code:\n\n\`\`\`sh\nclaude plugin marketplace add ImmuneFOMO/fetchira\nclaude plugin install fetchira@fetchira\n\`\`\`\n\nCursor and Codex can discover this bundle through the repository marketplaces. Kiro can import this folder as a custom Power.\n\nThe profile sets \`FETCHIRA_DISABLE=${spec.env.FETCHIRA_DISABLE}\`. Consumer web sessions and image generation are disabled. Keyless providers work without configuration; optional provider API keys are inherited from the host environment. No login or interactive setup is needed. Requests go to the selected provider and may use its quota or paid balance.\n\n[Source and setup](${repository}) · [License](LICENSE)\n`);

const gemini = { name, version, description, ...mcp, contextFileName: 'FETCHIRA.md' };
json('gemini-extension.json', { ...gemini, contextFileName: 'distribution/gemini/FETCHIRA.md' });
json('distribution/gemini/gemini-extension.json', gemini);
put('distribution/gemini/LICENSE', read('LICENSE'));
put('distribution/gemini/FETCHIRA.md', read(spec.skill).toString().replace(/^---[\s\S]*?---\n/, ''));
for (const [file, source] of Object.entries(spec.skillFiles)) put(`distribution/gemini/${file}`, read(source));
const antigravity = 'integrations/antigravity';
json(`${antigravity}/.antigravity-plugin/plugin.json`, {
  $schema: 'https://antigravity.google/schemas/v1/plugin.json', ...metadata,
  displayName, logo: './logo.png', suggestedPrompts: ['Search the web and cite the sources.'],
});
const { type, ...nativeServer } = server;
json(`${antigravity}/mcp_config.json`, { mcpServers: { [name]: nativeServer } });
for (const file of ['LICENSE', 'logo.png', 'skills/fetchira-mcp/SKILL.md',
  ...Object.keys(spec.skillFiles).map((file) => `skills/fetchira-mcp/${file}`)]) {
  put(`${antigravity}/${file}`, outputs.get(`${bundle}/${file}`));
}
put(`${antigravity}/README.md`, `# ${displayName} for Antigravity\n\n${description}\n\nValidate this folder with \`agy plugin validate ./integrations/antigravity --strict\`. The bundled MCP configuration starts \`${server.command} ${server.args.join(' ')}\` on macOS or Linux with Node.js/npm. Consumer web sessions and image generation are disabled. Keyless providers require no setup; provider API keys inherited from the host are optional. Calls may use provider balances. Local loading and partner listing are separate; the owner must submit the plugin for partner review.\n`);
const raycast = 'integrations/raycast';
const raycastPackage = { $schema: 'https://www.raycast.com/schemas/extension.json', name, version, title: displayName, description, icon: 'icon.png',
  author: spec.raycast.author, license: 'MIT', categories: ['Productivity'], platforms: ['macOS'],
  commands: [{ name: 'search', title: 'Search Web', description: 'Search the web with your configured Fetchira providers.', mode: 'view' }],
  scripts: { build: 'ray build', dev: 'ray develop', lint: 'ray lint', 'fix-lint': 'ray lint --fix',
    publish: 'npx @raycast/api@latest publish' },
  dependencies: { '@raycast/api': spec.raycast.apiVersion },
  devDependencies: spec.raycast.devDependencies, ai: { mcp: server } };
json(`${raycast}/package.json`, raycastPackage);
const raycastLock = JSON.parse(read(`${raycast}/package-lock.json`));
assert.deepEqual(raycastLock.packages[''].dependencies, raycastPackage.dependencies);
assert.equal(raycastLock.packages['node_modules/@raycast/api'].version, spec.raycast.apiVersion);
assert.deepEqual(raycastLock.packages[''].devDependencies, raycastPackage.devDependencies);
for (const [name, version] of Object.entries(raycastPackage.devDependencies)) {
  assert.equal(raycastLock.packages[`node_modules/${name}`].version, version);
}
raycastLock.name = name;
raycastLock.version = version;
Object.assign(raycastLock.packages[''], { name, version });
json(`${raycast}/package-lock.json`, raycastLock);
put(`${raycast}/assets/icon.png`, read(spec.icon));
json(`${raycast}/tsconfig.json`, {
  include: ['src/**/*', 'raycast-env.d.ts'],
  compilerOptions: { lib: ['ES2023'], types: ['node'], module: 'commonjs', target: 'ES2022',
    strict: true, isolatedModules: true, esModuleInterop: true, skipLibCheck: true,
    forceConsistentCasingInFileNames: true, jsx: 'react-jsx', resolveJsonModule: true },
});
put(`${raycast}/eslint.config.js`, `const { defineConfig } = require("eslint/config");
const raycastConfig = require("@raycast/eslint-config");

module.exports = defineConfig([...raycastConfig]);
`);
json(`${raycast}/.prettierrc`, { printWidth: 120, singleQuote: false });
put(`${raycast}/.gitignore`, `/node_modules
raycast-env.d.ts
.raycast-swift-build
.swiftpm
compiled_raycast_swift
compiled_raycast_rust
.DS_Store
`);
put(`${raycast}/CHANGELOG.md`, `# ${displayName} Changelog

## [Initial Version] - {PR_MERGE_DATE}

- Search the web, read pages, and run deep research with configured providers.
`);
put(`${raycast}/README.md`, `# ${displayName} for Raycast

Search the web, read pages, and run deep research with Fetchira in Raycast.

Requires macOS with [Node.js and npm](https://nodejs.org/) installed. The MCP tools also require Raycast AI.

## Commands

- **Search Web**: Searches the web using your configured Fetchira providers (or keyless providers without setup) and lets you open results in the browser or copy their URLs. Does not require Raycast AI.

## Manual MCP installation

Open **Install MCP Server** in Raycast (or **Manage MCP Servers → Install New Server**).
Use these fields, following [Raycast's MCP guide](https://manual.raycast.com/ai/model-context-protocol):

| Field | Value |
| --- | --- |
| Name | ${displayName} |
| Transport | Standard Input/Output |
| Command | \`${server.command}\` |
| Arguments | \`${JSON.stringify(server.args)}\` |
| Environment | \`FETCHIRA_DISABLE=${spec.env.FETCHIRA_DISABLE}\` |

If Raycast cannot find npm, use the absolute path from \`command -v npx\` and restart Raycast
after changing PATH. Install the server, confirm **Running** and its tools in **Manage MCP
Servers**, then ask \`@fetchira\` to search using a keyless provider. A listed server alone
does not verify a tool call. Manual installation does not require a Store extension.

Provider API keys are optional. Keyless providers work without configuration. Add any provider API keys to the server's Environment fields or use existing Fetchira accounts on this computer. Requests go to the selected provider and may use its quota or paid balance. Consumer web sessions and image generation are disabled.

## Store bundle status

This folder contains a candidate Store extension, not a published extension.
With the pinned Raycast CLI, \`npm run lint\`, \`npx tsc --noEmit\`, and \`npm run build\`
pass headless, including manifest, author, and icon validation. The Search Web command
and bundled MCP server have not been tested inside the Raycast app yet, so Store
submission still requires an in-app check.

[Source and setup](${repository})

This adapter is MIT-licensed. The Fetchira executable uses Apache-2.0.
`);
put('distribution/docker/server.yaml', `name: ${name}\nimage: mcp/${name}\ntype: server\nmeta:\n  category: search\n  tags: [search, research]\nabout:\n  title: ${displayName}\n  description: ${description}\n  icon: ${repository.replace('github.com', 'raw.githubusercontent.com')}/v${version}/${spec.icon}\nsource:\n  project: ${repository}\n  branch: v${version}\n  dockerfile: Dockerfile.api\nconfig:\n  description: Keyless providers work without configuration.\n  env:\n    - name: FETCHIRA_DISABLE\n      value: ${spec.env.FETCHIRA_DISABLE}\n`);
put('distribution/docker/readme.md', `# ${displayName}\n\n${description}\n\nBuild the API-only stdio image from the repository root:\n\n\`\`\`sh\ndocker build -f Dockerfile.api -t fetchira-api:${version} .\ndocker run --rm -i -e FETCHIRA_DISABLE=${spec.env.FETCHIRA_DISABLE} fetchira-api:${version}\n\`\`\`\n\nThe catalog recipe resolves release tag v${version}. Before an upstream submission, resolve that tag to a commit and replace source.branch with source.commit. The Dockerfile is supplied separately; do not substitute the browser-enabled Dockerfile. No tools.json is needed because tools/list works without credentials. Run the upstream catalog build and tools discovery before submitting. Docker builds and Store publication require owner action.\n`);

for (const [file, content] of outputs) {
  const target = path.join(root, file);
  if (check) {
    if (!fs.existsSync(target) || !fs.readFileSync(target).equals(content)) {
      console.error(`Manifest drift: ${file}`);
      process.exitCode = 1;
    }
  } else {
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, content);
  }
}
