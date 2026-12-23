const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const root = path.resolve(__dirname, '..');
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'fetchira-manifests-'));
try {
  for (const file of ['tools/gen_manifests.js', 'tools/package_gemini.sh', 'distribution', 'Cargo.toml', 'package.json', 'LICENSE', 'skills', 'integrations/raycast/package-lock.json']) {
    fs.mkdirSync(path.dirname(path.join(temp, file)), { recursive: true });
    fs.cpSync(path.join(root, file), path.join(temp, file), { recursive: true });
  }
  const lockPath = path.join(temp, 'integrations/raycast/package-lock.json');
  const locked = JSON.parse(fs.readFileSync(lockPath));
  const run = (...args) => spawnSync(process.execPath, ['tools/gen_manifests.js', ...args], { cwd: temp, encoding: 'utf8' });
  assert.equal(run().status, 0);
  assert.equal(run('--check').status, 0);
  for (const folder of ['plugins/fetchira/skills/fetchira-mcp',
    'integrations/antigravity/skills/fetchira-mcp', 'distribution/gemini']) {
    const skill = folder === 'distribution/gemini' ? 'FETCHIRA.md' : 'SKILL.md';
    const guidance = fs.readFileSync(path.join(temp, folder, skill), 'utf8') +
      fs.readFileSync(path.join(temp, folder, 'references.md'), 'utf8');
    assert.doesNotMatch(guidance, /create_image|chatgpt_web|gemini_web|grok_web|image poll|image editing/i);
    assert.match(guidance, /deep_research/);
  }
  const cargo = path.join(temp, 'Cargo.toml');
  fs.writeFileSync(cargo, fs.readFileSync(cargo, 'utf8').replace(/^version = ".*"/m, 'version = "9.8.7"'));
  assert.match(run('--check').stderr, /Manifest drift: server.json/);
  assert.equal(run().status, 0);
  const registry = JSON.parse(fs.readFileSync(path.join(temp, 'server.json')));
  assert.equal(registry.version, '9.8.7');
  const server = JSON.parse(fs.readFileSync(path.join(temp, 'plugins/fetchira/mcp.json'))).mcpServers.fetchira;
  assert.deepEqual(server.args, ['-y', 'fetchira@9.8.7', 'serve']);
  assert.equal(server.env.FETCHIRA_DISABLE, 'chatgpt_web,gemini_web,grok_web,create_image');
  for (const file of ['gemini-extension.json', 'distribution/gemini/gemini-extension.json',
    'integrations/antigravity/mcp_config.json']) {
    const config = JSON.parse(fs.readFileSync(path.join(temp, file)));
    assert.deepEqual(config.mcpServers.fetchira.args, server.args);
    assert.deepEqual(config.mcpServers.fetchira.env, server.env);
  }
  const raycast = JSON.parse(fs.readFileSync(path.join(temp, 'integrations/raycast/package.json')));
  assert.deepEqual(raycast.ai.mcp, server);
  assert.equal(raycast.license, 'MIT');
  assert.equal(raycast.author, 'immunefomo');
  assert.equal(raycast.scripts.publish, 'npx @raycast/api@latest publish');
  const raycastReadme = fs.readFileSync(path.join(temp, 'integrations/raycast/README.md'), 'utf8');
  assert(raycastReadme.includes(JSON.stringify(server.args)));
  const refreshed = JSON.parse(fs.readFileSync(lockPath));
  assert.equal(refreshed.name, raycast.name);
  assert.equal(refreshed.version, '9.8.7');
  assert.equal(refreshed.packages[''].name, raycast.name);
  assert.equal(refreshed.packages[''].version, '9.8.7');
  delete refreshed.name;
  delete refreshed.version;
  delete refreshed.packages[''].name;
  delete refreshed.packages[''].version;
  delete locked.name;
  delete locked.version;
  delete locked.packages[''].name;
  delete locked.packages[''].version;
  assert.deepEqual(refreshed, locked);
  const invalidLock = JSON.parse(fs.readFileSync(lockPath));
  invalidLock.packages[''].dependencies['@raycast/api'] = '0.0.0';
  fs.writeFileSync(lockPath, JSON.stringify(invalidLock));
  assert.notEqual(run('--check').status, 0);
  invalidLock.packages[''].dependencies = raycast.dependencies;
  invalidLock.packages['node_modules/@raycast/api'].version = '0.0.0';
  fs.writeFileSync(lockPath, JSON.stringify(invalidLock));
  assert.notEqual(run('--check').status, 0);
  invalidLock.packages['node_modules/@raycast/api'].version = raycast.dependencies['@raycast/api'];
  invalidLock.packages[''].devDependencies.eslint = '0.0.0';
  fs.writeFileSync(lockPath, JSON.stringify(invalidLock));
  assert.notEqual(run('--check').status, 0);
  invalidLock.packages[''].devDependencies = raycast.devDependencies;
  invalidLock.packages['node_modules/eslint'].version = '0.0.0';
  fs.writeFileSync(lockPath, JSON.stringify(invalidLock));
  assert.notEqual(run('--check').status, 0);
  invalidLock.packages['node_modules/eslint'].version = raycast.devDependencies.eslint;
  fs.writeFileSync(lockPath, JSON.stringify(invalidLock, null, 2) + '\n');

  fs.unlinkSync(path.join(temp, 'plugins/fetchira/skills/fetchira-mcp/references.md'));
  const drift = run('--check');
  assert.equal(drift.status, 1);
  assert.match(drift.stderr, /Manifest drift: plugins\/fetchira\/skills\/fetchira-mcp\/references.md/);
  assert.equal(run().status, 0);
  assert.equal(run('--check').status, 0);
  const packaged = spawnSync('sh', ['tools/package_gemini.sh'], { cwd: temp, encoding: 'utf8' });
  assert.equal(packaged.status, 0, packaged.stderr);
  const archive = spawnSync('tar', ['-tzf', 'darwin.fetchira.tar.gz'], { cwd: temp, encoding: 'utf8' });
  assert.equal(archive.status, 0);
  assert.match(archive.stdout, /\.\/gemini-extension.json/);
  assert.doesNotMatch(archive.stdout, /skills\/|\._/);
  assert(fs.readFileSync(path.join(temp, 'darwin.fetchira.tar.gz')).equals(
    fs.readFileSync(path.join(temp, 'linux.fetchira.tar.gz'))));
  console.log('Manifest generation, version updates, drift checks and focused archives passed');
} finally {
  fs.rmSync(temp, { recursive: true, force: true });
}
