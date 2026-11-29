#!/usr/bin/env node
const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const root = fs.mkdtempSync(path.join(os.tmpdir(), "fetchira-npm-"));
const pkg = path.join(root, "package");
fs.mkdirSync(path.join(pkg, "npm"), { recursive: true });
fs.copyFileSync(path.join(__dirname, "../npm/fetchira.js"), path.join(pkg, "npm/fetchira.js"));
fs.writeFileSync(path.join(pkg, "package.json"), JSON.stringify({ version: "1.2.3" }));
fs.writeFileSync(path.join(pkg, "install.sh"), `#!/bin/sh
set -eu
printf '%s\\n' "$FETCHIRA_VERSION" >> "$HOME/installs"
echo 'installer stdout'
echo 'installer stderr' >&2
mkdir -p "$BIN_DST"
printf '#!/bin/sh\\nprintf "%%s|%%s|%%s\\\\n" "%s" "$*" "$FETCHIRA_HOME"\\n' "$FETCHIRA_VERSION" > "$BIN_DST/.new.$$"
chmod 755 "$BIN_DST/.new.$$"
mv -f "$BIN_DST/.new.$$" "$BIN_DST/fetchira"
printf '%s|%s|%s\\n' "\${FETCHIRA_INSTALL_BINARY_ONLY:-}" "\${FETCHIRA_FROM_SOURCE:-}" "\${FETCHIRA_PINNED_BY:-}" > "$HOME/install-env"
`);

function env(name, xdg = true) {
  const home = path.join(root, name);
  fs.mkdirSync(home, { recursive: true });
  const vars = { ...process.env, HOME: home, BIN_DST: path.join(home, "custom-bin"),
    XDG_CONFIG_HOME: path.join(home, "config"), FETCHIRA_HOME: path.join(home, "shared-home"),
    FETCHIRA_VERSION: "v9.9.9", FETCHIRA_FROM_SOURCE: "1" };
  delete vars.FETCHIRA_MANAGED_BY;
  delete vars.FETCHIRA_PINNED_BY;
  delete vars.FETCHIRA_INSTALL_BINARY_ONLY;
  if (xdg) vars.XDG_CACHE_HOME = path.join(home, "cache");
  else delete vars.XDG_CACHE_HOME;
  return vars;
}

function args(tty = false) {
  const shim = path.join(pkg, "npm/fetchira.js");
  return tty
    ? ["-e", `process.argv = [process.execPath, ${JSON.stringify(shim)}]; process.stdin.isTTY = process.stdout.isTTY = true; require(${JSON.stringify(shim)});`]
    : [shim, "serve"];
}

function checkRun(vars, tty = false, version = "v1.2.3") {
  const run = spawnSync(process.execPath, args(tty), { env: vars, encoding: "utf8" });
  assert.equal(run.status, 0, run.stderr);
  assert.equal(run.stdout, `${version}|${tty ? "" : "serve"}|${vars.FETCHIRA_HOME}\n`);
  return run;
}

function cached(vars) {
  return path.join(vars.XDG_CACHE_HOME || path.join(vars.HOME, ".cache"), "fetchira/npm/1.2.3/fetchira");
}

async function main() {
  for (const xdg of [true, false]) {
    const vars = env(`clean-${xdg}`, xdg);
    const first = checkRun(vars);
    assert.match(first.stderr, /installer stdout/);
    assert.match(first.stderr, /installer stderr/);
    assert.ok(fs.existsSync(cached(vars)));
    assert.ok(!fs.existsSync(vars.BIN_DST));
    assert.ok(!fs.existsSync(path.join(vars.HOME, ".local/bin/fetchira")));
    assert.equal(fs.readFileSync(path.join(vars.HOME, "install-env"), "utf8"), "1|0|npm\n");
    assert.equal(checkRun(vars).stderr, "");
    assert.equal(fs.readFileSync(path.join(vars.HOME, "installs"), "utf8"), "v1.2.3\n");
  }

  const vars = env("existing");
  const original = "#!/bin/sh\necho other-version\n";
  for (const dir of [vars.BIN_DST, path.join(vars.HOME, ".local/bin")]) {
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, "fetchira"), original, { mode: 0o755 });
  }
  checkRun(vars);
  checkRun(vars);
  for (const dir of [vars.BIN_DST, path.join(vars.HOME, ".local/bin")]) {
    assert.equal(fs.readFileSync(path.join(dir, "fetchira"), "utf8"), original);
  }

  const existing = spawnSync(process.execPath, args(true), { env: vars, encoding: "utf8" });
  assert.equal(existing.status, 0, existing.stderr);
  assert.equal(existing.stdout, "other-version\n");

  const unsupported = env("unsupported");
  const shim = path.join(pkg, "npm/fetchira.js");
  const unsupportedRun = spawnSync(process.execPath, ["-e",
    `Object.defineProperty(process, "platform", { value: "win32" }); process.argv = [process.execPath, ${JSON.stringify(shim)}, "serve"]; require(${JSON.stringify(shim)});`],
    { env: unsupported, encoding: "utf8" });
  assert.equal(unsupportedRun.status, 1);
  assert.match(unsupportedRun.stderr, /macOS and Linux binaries only/);
  assert.equal(unsupportedRun.stdout, "");

  const parallel = env("parallel");
  await Promise.all([1, 2].map(() => new Promise((resolve, reject) => {
    const child = spawn(process.execPath, args(), { env: parallel });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", chunk => stdout += chunk);
    child.stderr.on("data", chunk => stderr += chunk);
    child.on("error", reject);
    child.on("close", code => {
      try {
        assert.equal(code, 0, stderr);
        assert.equal(stdout, `v1.2.3|serve|${parallel.FETCHIRA_HOME}\n`);
        resolve();
      } catch (error) { reject(error); }
    });
  })));
  checkRun(parallel);

  const interactive = env("interactive");
  checkRun(interactive, true, "v9.9.9");
  assert.ok(fs.existsSync(path.join(interactive.BIN_DST, "fetchira")));
  assert.ok(!fs.existsSync(cached(interactive)));

  fs.writeFileSync(path.join(pkg, "package.json"), JSON.stringify({ version: "0.0.0" }));
  const checkout = env("checkout");
  checkRun(checkout, false, "v9.9.9");
  assert.ok(fs.existsSync(path.join(checkout.BIN_DST, "fetchira")));
  console.log("npm shim checks passed");
}

main().catch(error => { console.error(error); process.exitCode = 1; })
  .finally(() => fs.rmSync(root, { recursive: true, force: true }));
