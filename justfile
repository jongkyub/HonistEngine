check: check-rust check-contracts

check-rust:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked

[working-directory: 'contracts']
check-contracts:
    forge fmt --check
    forge build
    forge test
