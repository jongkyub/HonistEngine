//! The chain reader against real anvil nodes and a real Postgres 18, each test on an anvil and a
//! database of its own. The reader reaches anvil over HTTP through a proxy per provider, which a
//! test uses to change, drop, or delay one provider's answers. `just db-up` starts the Postgres,
//! and the justfile exports HONIST_TEST_DATABASE_URL, its superuser address. `anvil` (Foundry
//! 1.10.1) must be on PATH.

mod catch_up;
mod contracts;
mod disagreement;
mod finalized;
mod following;
mod lag;
mod lock_wait;
mod logs;
mod one_reader;
mod reorg;
mod same_answer;
mod secrets;
mod stall;
mod start;
mod support;
