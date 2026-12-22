#!/usr/bin/env bash
# Writes src/Checkout.runtime.json: the runtime bytecode of src/Checkout.sol from one forced build, and
# the byte offsets of each immutable in it, keyed by the immutable's name. The engine builds this file
# into its binary and computes from it the code hash a deployment must have (honist-checkout,
# `CheckoutDeployment::expected_code_hash`), as script/expected-codehash.sh does. `just check-runtime-code`
# reruns this script and fails when the file differs.
#
# Usage: script/runtime-code.sh [output_file]
#
# solc leaves a 32-byte zero word in the runtime bytecode at every place an immutable is read, and lists
# those places in `immutableReferences`, keyed by the immutable's AST id. This script names each AST id
# from the same build's ASTs.
set -euo pipefail

# solc writes every immutable as one full EVM word.
WORD_BYTES=32

cd "$(dirname "$0")/.."
OUTPUT=${1:-src/Checkout.runtime.json}
BUILD_INFO_DIR=$(mktemp -d)
trap 'rm -rf "$BUILD_INFO_DIR"' EXIT
# --force so the build-info holds every source's AST and Checkout's bytecode from the same solc run.
forge build --force --build-info --build-info-path "$BUILD_INFO_DIR" >/dev/null
BUILD_INFO=$(grep -l '"src/Checkout.sol"' "$BUILD_INFO_DIR"/*.json | head -n 1)

BYTECODE='.output.contracts["src/Checkout.sol"].Checkout.evm.deployedBytecode'
LENGTHS=$(jq -r "[$BYTECODE.immutableReferences[][].length] | unique | join(\",\")" "$BUILD_INFO")
if [ "$LENGTHS" != "$WORD_BYTES" ]; then
    echo "error: immutable reference lengths are $LENGTHS, expected $WORD_BYTES" >&2
    exit 1
fi

# Each immutable's name and its offsets, from the ASTs and immutableReferences of the same build.
jq -S "
    ([.output.sources[].ast | .. | objects | select(.nodeType? == \"VariableDeclaration\")
        | {key: (.id | tostring), value: .name}] | from_entries) as \$names
    | {
        code: (\"0x\" + ($BYTECODE.object | ltrimstr(\"0x\"))),
        immutables: ($BYTECODE.immutableReferences | with_entries({
            key: \$names[.key],
            value: (.value | map(.start) | sort)
        }))
    }" "$BUILD_INFO" >"$OUTPUT"
