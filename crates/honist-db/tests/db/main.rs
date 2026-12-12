//! Tests against a real Postgres 18, each on a database of its own. `just db-up` starts a
//! throwaway server, and the justfile exports HONIST_TEST_DATABASE_URL, its superuser address.
//! With no server there, every test here fails.

mod amounts;
mod chain_data;
mod codec;
mod constraints;
mod flows;
mod http_role;
mod isolation;
mod migrate;
mod new_orders;
mod order_history;
mod order_status;
mod payout_pages;
mod pools;
mod schema;
mod shadowing;
mod stored_values;
mod support;
