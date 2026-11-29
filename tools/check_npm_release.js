#!/usr/bin/env node

const assert = require('node:assert/strict');
const fs = require('node:fs');

async function published(pkg, request = fetch) {
  const response = await request(`https://registry.npmjs.org/${encodeURIComponent(pkg.name)}/${encodeURIComponent(pkg.version)}`, {
    signal: AbortSignal.timeout(30000),
  });
  if (response.status === 404) return false;
  if (!response.ok) throw new Error(`npm metadata lookup failed: HTTP ${response.status}`);
  const release = await response.json();
  for (const field of ['name', 'version', 'mcpName', 'license', 'homepage', 'bin']) {
    assert.deepEqual(release[field], pkg[field], `Published npm ${field} differs`);
  }
  const repository = (repo) => (typeof repo === 'string' ? repo : repo.url)
    .replace(/^github:/, 'https://github.com/').replace(/^git\+/, '').replace(/\.git$/, '');
  assert.equal(repository(release.repository), repository(pkg.repository), 'Published npm repository differs');
  return true;
}

if (require.main === module) {
  published(require('../package.json')).then((exists) => {
    const output = `published=${exists}\n`;
    if (process.env.GITHUB_OUTPUT) fs.appendFileSync(process.env.GITHUB_OUTPUT, output);
    else process.stdout.write(output);
  }).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}

module.exports = { published };
