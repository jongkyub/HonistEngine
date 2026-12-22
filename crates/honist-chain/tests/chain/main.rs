//! The chain reader against real anvil nodes and a real Postgres 18, each test on an anvil and a
//! database of its own. The reader reaches anvil over HTTP through a proxy per provider, which a
//! test uses to change, drop, or delay one provider's answers. `just db-up` starts the Postgres,
//! and the justfile exports HONIST_TEST_DATABASE_URL, its superuser address. `anvil` (Foundry
//! 1.10.1) must be on PATH.

mod batch;
mod bounds;
mod catch_up;
mod changed_rows;
mod check;
mod contracts;
mod disagreement;
mod expiry;
mod finality;
mod finalized;
mod following;
mod grid;
mod hidden_payment;
mod illegal_once;
mod lag;
mod level_behind;
mod lock_wait;
mod logs;
mod matching;
mod null_headers;
mod once_per_record;
mod one_reader;
mod order_id_used;
mod other_session;
mod payer_answers;
mod payments;
mod prune;
mod pruned_blocks;
mod recheck;
mod reorg;
mod reorg_payments;
mod retire;
mod retired_answers;
mod same_answer;
mod secrets;
mod stall;
mod start;
mod step_batches;
mod support;
