# HonistEngine V1 implementation plan

Status: U1 to U14 are implemented. U15 is open, and nothing is deployed yet. The measurements in "What stays unproven until its unit" are open too.

This plan turns [requirements.md](requirements.md), [data-model.md](data-model.md), and [checkout-contract.md](checkout-contract.md) into code. The engine is written in Rust. The checkout contract is written in Solidity, because Base runs EVM contracts. The checkout page runs in the browser.

## When V1 counts as done

One script on a local chain (anvil) shows all of these, and then the first one is repeated on Base Sepolia.

1. A purchase: the app server creates an order over HTTP, a wallet pays through the checkout contract, and the app's test server receives a correctly signed `unsafe` message and later `finalized`.
2. A forced reorg that drops the payment produces `reversed`.
3. An unpaid order produces `expired` once a safe block is past its deadline.
4. App A's API key cannot read app B's order.
5. Tests cover all 28 cells of the order status grid.

## Units in build order

Each unit is one change with its own check. A unit starts only after the units it depends on pass. For every unit, one agent writes the code and a separate agent, given only the spec and the diff, checks it.

| # | Unit | Where | Depends on | Check that must pass |
|---|---|---|---|---|
| U1 | Checkout contract and shared test vectors | `contracts/`, `test-vectors/` | none | `forge test` covers the nine refusals and their order, both pay paths, the retire switch, the exact receipt check, the receiver check's 120 seconds, and invariants I1 to I8. Rerunning `generate.sh` changes nothing. The computed code hash equals the hash of the code deployed on anvil. `contracts/src/Checkout.runtime.json`, the code the engine computes that hash from, equals a fresh build. |
| U2 | Rust workspace and the order status grid | `Cargo.toml`, `crates/honist-order` | none | `just check-rust`. A test reads the grid out of `data-model.md` and compares all 28 cells with the code. |
| U3 | The engine's half of the contract: order id bytes, terms digest, receiver check digest, retire digest, signing, log decoding, deadline rule, expected code hash | `crates/honist-checkout` | U1 | `cargo test` asserts every value in `test-vectors/checkout.json`, the same file the Foundry tests assert. |
| U4 | Database schema and stored types | `crates/honist-db` | U2, U3 | Tests on a real Postgres: amount bounds, purchase and send row checks, history rows that cannot be edited, one contract in use per chain, and app A cannot read app B through the HTTP role. |
| U5 | Signing key backends: AWS KMS, encrypted key file, plain key on test chains only | `crates/honist-keys` | U3 | Key file round trip. A plain key is refused on every chain that is not a test chain. The KMS path needs an AWS account for its live check. |
| U6 | Chain reader: two providers, block fingerprints, reorg recovery, one reader per chain | `crates/honist-chain` | U4 | Against anvil: a forced reorg is walked back to the split point, a provider that disagrees stores nothing, and a second reader cannot start. |
| U7 | Payment records, matching, and the single status write path (`unsafe`, `reversed`, `duplicate_payment`, `payment_held`) | `crates/honist-chain` | U3, U4, U6 | Against anvil with the real contract: each message goes out once, in the same transaction as its status change. A matching payment whose block time is past the deadline alerts the operator in every status. A known order id on another checkout contract alerts and changes nothing. Every outcome except a plain no change writes a history row. |
| U8 | Expiry at the safe level with the stored-payer check, order id used, finality by block hash, the retire switch | `crates/honist-chain` | U7 | Against anvil: an order with a hidden payment does not expire, and a payment in a replaced block is never finalized. A waiting order whose id was used with other terms expires once that payment's block is safe. The chain reader marks a contract row retired only when both node providers show its retire switch flipped at a safe block. |
| U9 | HTTP API: API keys, order creation with a request id, order lookup, a user's orders | `crates/honist-api` | U3, U4, U5 | A retried request returns the same order. A reused request id with another body is refused. The order row is saved before the signature is returned. An order whose receiver is any checkout contract or any accepted token contract is refused. A new order is refused while the newest stored block is more than 30 seconds old. |
| U10 | Message delivery: signing, retries, encrypted webhook secrets | `crates/honist-dispatch` | U4 | A test server verifies the signature, and a failing server gets the same body again on the retry schedule. |
| U11 | Operator commands and start checks: apply the schema, add a contract row, register an app, change its payout wallet, run the engine, token decimals, code hash, webhook key backends | `crates/honist` (binary), `crates/honist-keys` | U5, U8, U10, U13 | The engine refuses to start on a wrong decimal count, a wrong code hash, or two node providers with the same scheme, host, and port. [runbook.md](runbook.md) lists every start check. The engine computes the expected code hash itself, and `honist contract add` writes no row for a contract with another signing address or other code. The binary gets its order signer only from `honist_keys::open_order_signer`, never from `OrderSigner::new`, and its build keeps panic unwinding, which the key file error path relies on. |
| U12 | Wallet linking, payout wallet proof, link pages, sends | `crates/honist-api`, `checkout-page/link.mjs` | U9, U10 | A link page works once. A send to a user without a wallet is refused. Every link change sends `wallet_linked`. An app's payout wallet is set only by a proof on a payout page, never by an API key. A link page or a payout page takes at most ten proofs. |
| U13 | Checkout page: batch, permit, exact approval, receiver check, pre-pay reads, Base Account, WalletConnect | `checkout-page/`, `crates/honist-api` | U9, U12 | A browser test pays an order on anvil by each of the three methods, and the page refuses an order whose receiver changed. A payment confirmed after its receiver check's 120 seconds fails on chain, and a retry pays. Base Account and WalletConnect each pay an order, with test stand-ins for Base Account's window and for WalletConnect's file, relay, and phone wallet. At most 16 requests to the routes without an API key run at once. |
| U14 | The end-to-end script from the section above | `crates/honist/tests/honist/e2e.rs` | all above | `just e2e` starts the real `honist` binary against anvil, the real checkout contract, and Postgres, and prints one line for each of the five points as it holds. A purchase ends in `unsafe` and `finalized`, each signed with the app's webhook secret. A reorg ends in `reversed`. An unpaid order stays open while the safe block is before its deadline and ends in `expired` once the safe block is past the deadline. A second app's API key gets the unknown order answer for the first app's order. The 27 tests that cover the 28 cells of the order status grid run and pass. |
| U15 | Base Sepolia deployment | none | U14 | The purchase flow passes on Base Sepolia. This needs test ETH for the deployer account, and test ETH and test USDC for the payer's wallet, all from free faucets. The operator gives two provider addresses, each of which answers a log request over 1,000 blocks, and a third node address without a key for the checkout page. |

U1 and U2 touch separate folders and run at the same time. U3 follows U1. U4 follows U2 and U3, and U5 follows U3. After that, U6 to U8 (chain) and U9, U10, U12, and U13 (HTTP, delivery, and pages) are two lines of work that meet at U11.

## What stays unproven until its unit

- The AWS KMS signing delay per order is not measured yet. U5's live check, `just check-kms-live`, prints it and needs an AWS account.
- The time from a pay click to a block, which sets the checkout margin, is not measured yet. Until it is, `PAY_CUTOFF_SECONDS` defaults to 0, and the checkout page offers payment up to the deadline.
- The full-day lag of the safe and finalized levels is measured in U15. Samples from 2026-11-26 show the safe level 38 seconds and the finalized level about 21 minutes behind the newest block.
- Some constants in the code are first values until U15 measures them on Base Sepolia: the chain reader's time limits and lag limits, the 10 seconds a receiver check is dated back, the 6 seconds the checkout page keeps free at the end of the time to confirm, and the gas in its fee estimate.
- How the real Base Account window, WalletConnect's real relay, and real phone wallets answer the checkout page and the link page is not measured yet. The tests play all three.

## Appendix: Implementation Notes (Claude reference only)

- Crate split: `honist-order` and `honist-checkout` are pure and hold no database or app concept. `honist-keys`, `honist-db`, `honist-chain`, `honist-api`, and `honist-dispatch` hold the IO. `honist` is the binary that runs them. `honist-test-db` gives each database test its own copy of the migrated database. A crate is added only when its unit starts.
- Models per role follow `~/.claude/rules/pstack-models.md`: implementers `opus xhigh`, verifiers `sonnet xhigh`.
- The decision trail is `.audit/v1-build.tsv`, kept out of git.
- Money-path units (U1, U3, U7, U8) also get a cold safety review before they merge.
