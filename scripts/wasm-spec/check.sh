#!/bin/sh
set -eu

work=${1:-"${TMPDIR:-/tmp}/eggdb-wasm-spec"}
here=$(cd "$(dirname "$0")" && pwd)
release=$(cat "$here/spec-release.txt")
minimum=$(cat "$here/minimum-passes.txt")

mkdir -p "$work"
if [ ! -d "$work/spec/test/core" ]; then
  git clone --quiet --depth 1 --branch "$release" https://github.com/WebAssembly/spec.git "$work/spec"
fi

converted="$work/converted"
mkdir -p "$converted"
for wast in "$work"/spec/test/core/*.wast; do
  name=$(basename "$wast" .wast)
  wast2json "$wast" -o "$converted/$name.json" >/dev/null 2>&1 ||
    echo "wasm-spec: skipped $name.wast, which wast2json could not convert"
done

EGGDB_WASM_SPEC_DIR="$converted" \
EGGDB_WASM_SPEC_MINIMUM="$minimum" \
EGGDB_WASM_SPEC_REPORT="$work/report.txt" \
  cargo test -p eggdb-wasm-vm --test all spec -- --nocapture
