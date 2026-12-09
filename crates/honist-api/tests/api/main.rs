//! The HTTP API through real HTTP, a real Postgres 18, and a real order signer. Each test runs a
//! server and a database of its own. `just db-up` starts the throwaway server, and the justfile
//! exports HONIST_TEST_DATABASE_URL, its superuser address. With no server there, every test here
//! fails.

mod create;
mod keys;
mod reads;
mod refusals;
mod support;
