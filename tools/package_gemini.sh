#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
node tools/gen_manifests.js --check
COPYFILE_DISABLE=1 tar -czf darwin.fetchira.tar.gz -C distribution/gemini .
cp darwin.fetchira.tar.gz linux.fetchira.tar.gz
