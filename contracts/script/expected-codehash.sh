#!/usr/bin/env bash
# Prints the expected keccak256 of a deployed Checkout's runtime code, the value the engine compares with
# keccak256(eth_getCode) before a checkout contract row goes into use.
#
# Usage: script/expected-codehash.sh <chain_id> <checkout_address> <signer_address>
#
# solc leaves a 32-byte zero word in the runtime bytecode at every place an immutable is read, and lists
# those places in `immutableReferences`, keyed by the immutable's AST id. The constructor writes the values
# there at deployment. This script takes the runtime bytecode and the references from one forced build,
# names each AST id from the same build's ASTs, writes this deployment's value for each immutable into
# every one of its offsets, and hashes the result. stderr gets one line per immutable (name, byte offsets,
# value). stdout gets only the hash.
set -euo pipefail

if [ "$#" -ne 3 ]; then
    echo "usage: $0 <chain_id> <checkout_address> <signer_address>" >&2
    exit 2
fi
CHAIN_ID=$1
CHECKOUT=$2
SIGNER=$3

# The constructor's EIP712("HonistCheckout", "1") arguments.
DOMAIN_NAME="HonistCheckout"
DOMAIN_VERSION="1"
EIP712_DOMAIN_TYPE="EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"
# solc writes every immutable as one full EVM word.
WORD_BYTES=32
HEX_PER_BYTE=2
# OpenZeppelin ShortString keeps the string's bytes left-aligned and its length in the last byte.
SHORT_STRING_MAX_BYTES=31

cd "$(dirname "$0")/.."
BUILD_INFO_DIR=$(mktemp -d)
trap 'rm -rf "$BUILD_INFO_DIR"' EXIT
# --force so the build-info holds every source's AST and Checkout's bytecode from the same solc run.
forge build --force --build-info --build-info-path "$BUILD_INFO_DIR" >/dev/null
BUILD_INFO=$(grep -l '"src/Checkout.sol"' "$BUILD_INFO_DIR"/*.json | head -n 1)

word_of() { cast abi-encode "f($1)" "$2"; }

short_string() {
    local text=$1
    local len=${#text}
    if [ "$len" -gt "$SHORT_STRING_MAX_BYTES" ]; then
        echo "error: \"$text\" does not fit a ShortString" >&2
        exit 1
    fi
    local padded
    padded=$(cast format-bytes32-string "$text")
    local len_byte
    len_byte=$(printf '%02x' "$len")
    echo "${padded:0:$((${#padded} - HEX_PER_BYTE))}${len_byte}"
}

HASHED_NAME=$(cast keccak "$DOMAIN_NAME")
HASHED_VERSION=$(cast keccak "$DOMAIN_VERSION")
DOMAIN_SEPARATOR=$(cast keccak "$(cast abi-encode 'f(bytes32,bytes32,bytes32,uint256,address)' \
    "$(cast keccak "$EIP712_DOMAIN_TYPE")" "$HASHED_NAME" "$HASHED_VERSION" "$CHAIN_ID" "$CHECKOUT")")

value_of() {
    case "$1" in
        SIGNER) word_of address "$SIGNER" ;;
        _cachedDomainSeparator) echo "$DOMAIN_SEPARATOR" ;;
        _cachedChainId) word_of uint256 "$CHAIN_ID" ;;
        _cachedThis) word_of address "$CHECKOUT" ;;
        _hashedName) echo "$HASHED_NAME" ;;
        _hashedVersion) echo "$HASHED_VERSION" ;;
        _name) short_string "$DOMAIN_NAME" ;;
        _version) short_string "$DOMAIN_VERSION" ;;
        *)
            echo "error: unknown immutable $1; add its deployment value here and in the engine" >&2
            exit 1
            ;;
    esac
}

CODE=$(jq -r '.output.contracts["src/Checkout.sol"].Checkout.evm.deployedBytecode.object' "$BUILD_INFO")
CODE=${CODE#0x}
ZERO_WORD=$(printf '0%.0s' $(seq 1 $((WORD_BYTES * HEX_PER_BYTE))))

# One line per immutable: "<ast id> <offset>,<offset>,...".
REFS=$(jq -r '.output.contracts["src/Checkout.sol"].Checkout.evm.deployedBytecode.immutableReferences
    | to_entries[] | "\(.key) \(.value | map(.start) | join(","))"' "$BUILD_INFO")
LENGTHS=$(jq -r '[.output.contracts["src/Checkout.sol"].Checkout.evm.deployedBytecode.immutableReferences[][].length]
    | unique | join(",")' "$BUILD_INFO")
if [ "$LENGTHS" != "$WORD_BYTES" ]; then
    echo "error: immutable reference lengths are $LENGTHS, expected $WORD_BYTES" >&2
    exit 1
fi

while read -r ast_id offsets; do
    name=$(jq -r --argjson id "$ast_id" '[.output.sources[].ast | .. | objects
        | select(.nodeType? == "VariableDeclaration" and .id == $id) | .name] | first' "$BUILD_INFO")
    value=$(value_of "$name")
    value=${value#0x}
    for offset in ${offsets//,/ }; do
        at=$((offset * HEX_PER_BYTE))
        if [ "${CODE:$at:$((WORD_BYTES * HEX_PER_BYTE))}" != "$ZERO_WORD" ]; then
            echo "error: bytecode at offset $offset is not the zero placeholder for $name" >&2
            exit 1
        fi
        CODE="${CODE:0:$at}${value}${CODE:$((at + WORD_BYTES * HEX_PER_BYTE))}"
    done
    printf '%-24s offsets=%-16s 0x%s\n' "$name" "$offsets" "$value" >&2
done <<<"$REFS"

printf 'runtime code bytes: %d\n' $((${#CODE} / HEX_PER_BYTE)) >&2
cast keccak "0x$CODE"
