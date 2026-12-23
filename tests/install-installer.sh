#!/bin/sh
set -eu
unset FETCHIRA_FROM_SOURCE 2>/dev/null || :

ROOT="$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"
TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' 0 HUP INT TERM

STUB_DIR="$TMP_ROOT/stubs"
mkdir "$STUB_DIR"
for command in uname curl sha256sum tar; do
  ln -s "$ROOT/tests/install-stub.sh" "$STUB_DIR/$command"
done

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

run_success() {
  mode="$1"
  os="$2"
  arch="$3"
  expected="$4"
  dst="$TMP_ROOT/dst-$mode"
  home="$TMP_ROOT/home-$mode"
  log="$TMP_ROOT/log-$mode"
  mkdir -p "$dst" "$home"
  : > "$log"

  if env PATH="$STUB_DIR:$PATH" HOME="$home" BIN_DST="$dst" \
    FETCHIRA_HOME="$home/config" FETCHIRA_VERSION=v0.0.0 FETCHIRA_INSTALL_BINARY_ONLY="${5:-0}" \
    STUB_MODE="$mode" STUB_UNAME_S="$os" STUB_UNAME_M="$arch" STUB_LOG="$log" \
    sh -s < "$ROOT/install.sh" >/dev/null 2>&1; then
    status=0
  else
    status=$?
  fi
  [ "$status" -eq 0 ] || fail "$mode should install successfully"
  [ -x "$dst/fetchira" ] || fail "$mode did not install fetchira"
  if [ "${5:-0}" = 1 ]; then
    [ ! -e "$home/config" ] || fail "$mode seeded config"
  fi
  grep -F "fetchira-$expected.tar.xz" "$log" >/dev/null || fail "$mode used the wrong target"
}

run_failure() {
  mode="$1"
  output="$TMP_ROOT/output-$mode"
  dst="$TMP_ROOT/dst-$mode"
  home="$TMP_ROOT/home-$mode"
  mkdir -p "$dst" "$home"

  if env PATH="$STUB_DIR:$PATH" HOME="$home" BIN_DST="$dst" \
    FETCHIRA_HOME="$home/config" FETCHIRA_VERSION=v0.0.0 \
    STUB_MODE="$mode" STUB_UNAME_S=Linux STUB_UNAME_M=aarch64 STUB_LOG="$TMP_ROOT/log-$mode" \
    sh -s < "$ROOT/install.sh" >"$output" 2>&1; then
    status=0
  else
    status=$?
  fi
  [ "$status" -ne 0 ] || fail "$mode should fail"
  [ ! -e "$dst/fetchira" ] || fail "$mode installed an invalid artifact"
  case "$mode" in
    checksum-mismatch) grep -F "checksum mismatch" "$output" >/dev/null || fail "$mode has no checksum error" ;;
    checksum-missing) grep -F "checksum unavailable" "$output" >/dev/null || fail "$mode has no missing-checksum error" ;;
    checksum-tool-failure) grep -F "could not calculate checksum" "$output" >/dev/null || fail "$mode has no hash-tool error" ;;
    extract-failure) grep -F "could not extract" "$output" >/dev/null || fail "$mode has no extract error" ;;
  esac
}

run_existing_binary_failure() {
  mode=binary-verification-failure
  output="$TMP_ROOT/output-$mode"
  dst="$TMP_ROOT/dst-$mode"
  home="$TMP_ROOT/home-$mode"
  mkdir -p "$dst" "$home"
  printf 'original fetchira\n' > "$dst/fetchira"
  chmod 0755 "$dst/fetchira"

  if env PATH="$STUB_DIR:$PATH" HOME="$home" BIN_DST="$dst" \
    FETCHIRA_HOME="$home/config" FETCHIRA_VERSION=v0.0.0 \
    STUB_MODE="$mode" STUB_UNAME_S=Linux STUB_UNAME_M=aarch64 STUB_LOG="$TMP_ROOT/log-$mode" \
    sh -s < "$ROOT/install.sh" >"$output" 2>&1; then
    status=0
  else
    status=$?
  fi
  [ "$status" -ne 0 ] || fail "$mode should fail"
  [ "$(cat "$dst/fetchira")" = "original fetchira" ] || fail "$mode replaced the working binary"
  [ -z "$(find "$dst" -maxdepth 1 -name '.fetchira.new.*' -print)" ] || fail "$mode left a temporary binary"
  grep -F "failed to start" "$output" >/dev/null || fail "$mode has no startup error"
}

run_parallel_install() {
  mode=parallel
  home="$TMP_ROOT/home-$mode"
  dst="$home/cache/fetchira/npm/1.2.3"
  mkdir -p "$home"
  for client in 1 2; do
    env PATH="$STUB_DIR:$PATH" HOME="$home" BIN_DST="$dst" \
      XDG_CACHE_HOME="$home/cache" XDG_CONFIG_HOME="$home/config" \
      FETCHIRA_HOME="$home/config/fetchira" FETCHIRA_VERSION=v1.2.3 FETCHIRA_INSTALL_BINARY_ONLY=1 \
      STUB_MODE="$mode" STUB_UNAME_S=Linux STUB_UNAME_M=x86_64 STUB_LOG="$home/log-$client" \
      sh -s < "$ROOT/install.sh" >"$home/output-$client" 2>&1 &
    if [ "$client" = 1 ]; then first=$!; else second=$!; fi
  done
  wait "$first" || fail "first parallel install failed"
  wait "$second" || fail "second parallel install failed"
  [ -x "$dst/fetchira" ] || fail "parallel install did not install fetchira"
  [ ! -e "$home/config" ] || fail "parallel install seeded config"
  [ -z "$(find "$dst" -name '.fetchira.new.*' -print)" ] || fail "parallel install left a temporary binary"
}

run_npm_shim() {
  mode=npm-shim
  dst="$TMP_ROOT/dst-$mode"
  home="$TMP_ROOT/home-$mode"
  log="$TMP_ROOT/log-$mode"
  mkdir -p "$home"
  : > "$log"
  for pass in install reuse; do
    env -u FETCHIRA_VERSION PATH="$STUB_DIR:$PATH" HOME="$home" BIN_DST="$dst" \
      FETCHIRA_HOME="$home/config" \
      STUB_MODE="$mode" STUB_UNAME_S=Linux STUB_UNAME_M=x86_64 STUB_LOG="$log" \
      node "$ROOT/npm/fetchira.js" --version >"$TMP_ROOT/npm-out-$pass" 2>"$TMP_ROOT/npm-err-$pass" \
      || fail "npm shim $pass run failed"
    [ -x "$dst/fetchira" ] || fail "npm shim did not install fetchira"
    [ "$(grep -c "tar.xz$" "$log")" -eq 1 ] || fail "npm shim $pass run downloaded again"
  done
  grep -F "/releases/download/v0.0.0/" "$log" >/dev/null || fail "npm shim did not pin the package version"
  ! grep -F "/releases/latest" "$log" >/dev/null || fail "npm shim looked up the latest release"
  grep -F "==>" "$TMP_ROOT/npm-err-install" >/dev/null || fail "npm shim installer output missing from stderr"
  [ ! -s "$TMP_ROOT/npm-out-install" ] || fail "npm shim leaked installer output to stdout"

  dst="$TMP_ROOT/dst-$mode-env"
  log="$TMP_ROOT/log-$mode-env"
  : > "$log"
  env PATH="$STUB_DIR:$PATH" HOME="$home" BIN_DST="$dst" \
    FETCHIRA_HOME="$home/config" FETCHIRA_VERSION=v9.9.9 \
    STUB_MODE="$mode" STUB_UNAME_S=Linux STUB_UNAME_M=x86_64 STUB_LOG="$log" \
    node "$ROOT/npm/fetchira.js" --version >/dev/null 2>&1 || fail "npm shim env run failed"
  grep -F "/releases/download/v9.9.9/" "$log" >/dev/null || fail "npm shim ignored FETCHIRA_VERSION"
}

run_from_source() {
  repo="$TMP_ROOT/source"
  home="$TMP_ROOT/home-source"
  mkdir -p "$repo/bin" "$home"
  cp "$ROOT/install.sh" "$ROOT/fetchira.toml.example" "$repo"
  printf 'name = "fetchira"\n' > "$repo/Cargo.toml"
  cat > "$repo/bin/cargo" <<'CARGO'
#!/bin/sh
mkdir -p target/release
cat > target/release/fetchira <<'BIN'
#!/bin/sh
[ -e "$FETCHIRA_HOME/fetchira.toml" ] || : > "$FETCHIRA_HOME/first-run"
BIN
CARGO
  chmod 0755 "$repo/bin/cargo"
  env PATH="$repo/bin:$PATH" HOME="$home" BIN_DST="$home/bin" FETCHIRA_HOME="$home/config" \
    sh "$repo/install.sh" --from-source >/dev/null 2>&1 || fail "source install failed"
  [ -e "$home/config/fetchira.toml" ] || fail "source install did not seed config"
  [ -e "$home/config/first-run" ] || fail "source install seeded config before the first run"
}

sh -n "$ROOT/install.sh"
run_success binary-only Linux x86_64 x86_64-unknown-linux-gnu 1
run_success linux-aarch64 Linux aarch64 aarch64-unknown-linux-gnu
run_success linux-x86_64 Linux x86_64 x86_64-unknown-linux-gnu
run_success macos-arm64 Darwin arm64 aarch64-apple-darwin
run_success macos-x86_64 Darwin x86_64 x86_64-apple-darwin
run_failure checksum-mismatch
run_failure checksum-missing
run_failure checksum-tool-failure
run_failure extract-failure
run_existing_binary_failure
run_parallel_install
run_npm_shim
run_from_source

echo "installer checks passed"
