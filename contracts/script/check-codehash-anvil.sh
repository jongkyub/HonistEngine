#!/usr/bin/env bash
# Deploys Checkout to a local anvil and checks that keccak256(eth_getCode) equals the hash that
# script/expected-codehash.sh builds from the compiled bytecode. Exits non-zero on a mismatch.
#
# Usage: script/check-codehash-anvil.sh
#
# The deployment matches test-vectors/checkout.json: chain id 84532 (Base Sepolia), deployer and signer
# anvil account 0, so the contract lands at 0x5FbDB2315678afecb367f032d93F642f64180aa3 (nonce 0).
set -euo pipefail

CHAIN_ID=84532
# Anvil account 0. A public test key, never a real one.
DEPLOYER_KEY=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
SIGNER=0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
# Away from anvil's default 8545, so a developer's running node is left alone.
ANVIL_PORT=18545
RPC_URL="http://127.0.0.1:$ANVIL_PORT"
READY_ATTEMPTS=50
READY_POLL_SECONDS=0.1

cd "$(dirname "$0")/.."

anvil --chain-id "$CHAIN_ID" --port "$ANVIL_PORT" --silent &
ANVIL_PID=$!
trap 'kill "$ANVIL_PID" 2>/dev/null || true' EXIT
for _ in $(seq 1 "$READY_ATTEMPTS"); do
    cast chain-id --rpc-url "$RPC_URL" >/dev/null 2>&1 && break
    sleep "$READY_POLL_SECONDS"
done

DEPLOYED=$(forge create src/Checkout.sol:Checkout --broadcast --json --rpc-url "$RPC_URL" \
    --private-key "$DEPLOYER_KEY" --constructor-args "$SIGNER" | jq -r '.deployedTo')
ON_CHAIN=$(cast keccak "$(cast code "$DEPLOYED" --rpc-url "$RPC_URL")")
EXPECTED=$(script/expected-codehash.sh "$CHAIN_ID" "$DEPLOYED" "$SIGNER")

echo "deployed to:        $DEPLOYED"
echo "keccak256(getCode): $ON_CHAIN"
echo "expected:           $EXPECTED"
if [ "$ON_CHAIN" != "$EXPECTED" ]; then
    echo "MISMATCH" >&2
    exit 1
fi
echo "MATCH"
