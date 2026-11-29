const assert = require('node:assert/strict');
const { published } = require('../tools/check_npm_release');

async function test() {
  const pkg = { ...require('../package.json'), version: '1.2.3' };
  const release = { ...pkg, repository: { type: 'git', url: 'git+https://github.com/ImmuneFOMO/fetchira.git' } };
  const request = (status, body) => async (url) => {
    assert.equal(url, 'https://registry.npmjs.org/fetchira/1.2.3');
    return new Response(JSON.stringify(body), { status });
  };
  assert.equal(await published(pkg, request(200, release)), true);
  assert.equal(await published(pkg, request(404, { error: 'Not Found' })), false);
  for (const status of [401, 403, 429, 500]) {
    await assert.rejects(published(pkg, request(status, {})), new RegExp(`HTTP ${status}`));
  }
  await assert.rejects(published(pkg, async () => { throw new Error('Network unavailable'); }), /Network unavailable/);
  for (const field of ['name', 'version', 'mcpName', 'license', 'homepage', 'bin', 'repository']) {
    await assert.rejects(published(pkg, request(200, { ...release, [field]: 'unexpected' })), /differs/);
  }
  console.log('npm publication recovery and lookup failures passed');
}

test().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
