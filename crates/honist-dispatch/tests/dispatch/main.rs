//! Tests against a real Postgres 18, each on a database of its own, and real HTTP servers on
//! 127.0.0.1 that check every signature with the `standardwebhooks` reference library. `just
//! db-up` starts the throwaway Postgres, and the justfile exports HONIST_TEST_DATABASE_URL, its
//! superuser address. With no server there, every test here fails.

mod concurrency;
mod database;
mod delivery;
mod due_index;
mod failures;
mod proxy;
mod schedule;
mod secrets;
mod support;
mod tasks;
