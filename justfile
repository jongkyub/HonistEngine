check: check-rust check-contracts check-vectors

# Downloads the contracts' pinned dependencies and checks them against contracts/soldeer.lock.
[working-directory: 'contracts']
setup:
    forge soldeer install

check-rust:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked

[working-directory: 'contracts']
check-contracts:
    forge fmt --check
    forge build
    forge test

# Reruns test-vectors/generate.sh and fails when its output differs from test-vectors/checkout.json.
# It runs on a copy, because generate.sh rewrites the checkout.json next to it, and a check that
# rewrote the file would pass on its second run.
[doc('Fails when rerunning test-vectors/generate.sh changes test-vectors/checkout.json')]
check-vectors:
    #!/usr/bin/env bash
    set -euo pipefail
    copy=$(mktemp -d)
    trap 'rm -rf "$copy"' EXIT
    cp test-vectors/generate.sh test-vectors/checkout.inputs.json "$copy"
    "$copy/generate.sh" >/dev/null
    diff -u test-vectors/checkout.json "$copy/checkout.json"
