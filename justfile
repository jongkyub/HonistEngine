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

# Applies one wrong version of contracts/src/Checkout.sol at a time and fails when a wrong version
# that compiles passes the Foundry tests (contracts/test/mutate.py). Not part of `just check`: it
# copies contracts/ and test-vectors/ into target/contract-mutants and runs the tests twice per
# wrong version, once without the fuzz and invariant tests and once in full. Needs the contracts'
# dependencies (`just setup`) and Foundry on PATH.
[doc('Applies each wrong version of Checkout.sol in turn and fails when the Foundry tests still pass; takes 30 to 45 minutes')]
check-contract-mutants:
    python3 -I contracts/test/mutate.py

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

# Signs the test-vector digests through a real AWS KMS key, checks every signature through
# `OrderSigner`, and prints the median and slowest time of 21 signing calls. Needs
# HONIST_KMS_KEY_ID, the id or ARN of an ECC_SECG_P256K1 SIGN_VERIFY key, and the credentials and
# region the AWS SDK's default chain finds. Not part of `just check`, because it needs an AWS account
# and each run makes 21 billed signing requests.
[doc('Signs the test vectors through a real AWS KMS key; needs HONIST_KMS_KEY_ID and makes 21 billed requests')]
check-kms-live:
    cargo test -p honist-keys --locked --test signing_key kms_live -- --ignored --nocapture
