//! The HTTP API through real HTTP, a real Postgres 18, and a real order signer. Each test runs a
//! server and a database of its own. `just db-up` starts the throwaway server, and the justfile
//! exports HONIST_TEST_DATABASE_URL, its superuser address. With no server there, every test here
//! fails.

// anvil and the JSON-RPC proxy of the chain reader's tests, for the wallet proof tests.
#[allow(dead_code)]
#[path = "../../../honist-chain/tests/chain/support/anvil.rs"]
mod anvil;
mod bounds;
mod chain;
mod chain_reader;
mod checkout_page;
mod create;
mod keys;
mod link_pages;
mod payout_pages;
#[allow(dead_code)]
#[path = "../../../honist-chain/tests/chain/support/proxy.rs"]
mod proxy;
mod public_routes;
mod reads;
mod refusals;
mod sends;
mod support;
mod transactions;
mod wallet_proof;
