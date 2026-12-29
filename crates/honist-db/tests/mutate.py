#!/usr/bin/env python3
"""Shows that the honist-db tests fail when any rule of the schema, the roles, or the codec is
weakened, one rule at a time.

A mutant is one weakened copy of the engine. This script builds every mutant below, runs the
database tests against each, and lists the ones no test fails on. `just check-db-mutants` runs it.

Mutants of the schema come from two places:
  - The catalog of a freshly migrated database, so no object is missed by hand: each constraint
    (domain checks and NOT NULL included), unique index, policy, row-level security switch,
    trigger, column default, enum label, and each privilege a role is not given. One more
    migration file removes or weakens that one object.
  - The text of migrations/0001_schema.sql: each condition inside each trigger function, CHECK
    constraint, and exclusion predicate, with each AND/OR operand removed in turn; each
    IF ... THEN RAISE check switched off; each WHERE of a single predicate made true; each CASE
    arm and each IN-list element removed; each event of a trigger removed; each enum label
    removed; each column of a checked value type given the type under it; each function's pinned
    search_path removed or with pg_temp first; and the hand-written mutants of
    HAND_SCHEMA_MUTANTS and HAND_SCHEMA_EDITS: boundaries, row locks, and chain locks.
  - HAND_SQL_MUTANTS: one more migration that gives a run-time role a privilege of its database, or
    a default privilege on each object a later migration creates, or turns row-level security on
    for a table without one.
Mutants of roles.sql add or remove one role attribute, or grant a run-time role a privilege on
the cluster (HAND_ROLES_MUTANTS). Mutants of the Rust source change one line of src/, or replace
one step of `honist_db::migrate` (RUST_MUTANTS), and run on test binaries built from a copy of the
workspace.

Each mutant runs on a throwaway Postgres 18 cluster of its own slot, with its roles dropped and
made again first, because roles belong to the whole cluster. The test binary takes the mutant's
migrations from HONIST_DB_TEST_MIGRATIONS and stops at the first failing test. A mutant is
caught when a test fails. EQUIVALENT lists the mutants no test can catch, each with the reason.

Usage: crates/honist-db/tests/mutate.py [WORD...]
Needs PostgreSQL 18's initdb, pg_ctl, and psql on PATH. With words, it runs only the mutants
whose names hold one of them.
Logs and results.txt go to target/db-mutants.
"""

import concurrent.futures
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

sys.stdout.reconfigure(line_buffering=True)

REPO = Path(__file__).resolve().parents[3]
CRATE = REPO / "crates" / "honist-db"
WORK = REPO / "target" / "db-mutants"
RUST_COPY = WORK / "workspace"
RUST_TARGET = WORK / "cargo-target"
BIN_DIR = WORK / "bin"
LOG_DIR = WORK / "logs"
SCHEMA_FILE = "0001_schema.sql"
MUTANT_MIGRATION = "9999_mutant.sql"
PG_MAJOR = "18"

# Four slots of four test threads. Every test creates a database and migrates it, and more slots
# at once slow each run by more than they add. Each test holds about ten connections.
SLOTS = min(os.cpu_count() or 4, 4)
TEST_THREADS = 4
MAX_CONNECTIONS = 100
# The slowest test waits up to 10 seconds for a lock. A whole run takes minutes on a loaded machine.
MUTANT_TIMEOUT_SECONDS = 900

ROLES = {"owner": "honist_owner", "http": "honist_http", "worker": "honist_worker"}
GRANTEES = {"http": "honist_http", "worker": "honist_worker"}
APP_OWNED = ["apps", "wallet_links", "link_pages", "orders", "order_history", "messages"]
TABLE_PRIVILEGES = ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"]
COLUMN_PRIVILEGES = ["SELECT", "INSERT", "UPDATE", "REFERENCES"]
FIELD_SEPARATOR = "\x1f"
RESET_ATTEMPTS = 5
BACKEND_EXIT_WAIT_MS = 5000
SCHEMA_TESTS = "schema::"
ROLE_ATTRIBUTES = ["SUPERUSER", "CREATEDB", "CREATEROLE", "REPLICATION", "BYPASSRLS"]

FAILED_LINE = re.compile(r"^test (\S+) \.\.\. FAILED", re.M)
PASSED_LINE = re.compile(r"^test \S+ \.\.\. ok", re.M)
# A failure caused by the test server rather than by the mutant.
INFRA_ERROR = re.compile(r"too many clients|PoolTimedOut|Connection refused|No such file or directory \(os error 2\)")

UINT256_MAX = 2**256 - 1
UINT64_MAX = 2**64 - 1

# (name, text in migrations/0001_schema.sql, replacement). Each text appears exactly once.
HAND_SCHEMA_MUTANTS = [
    ("amount rounds a fraction: numeric(78,0)", "CREATE DOMAIN token_amount AS numeric\n",
     "CREATE DOMAIN token_amount AS numeric(78,0)\n"),
    ("uint64 rounds a fraction: numeric(20,0)", "CREATE DOMAIN uint64 AS numeric\n",
     "CREATE DOMAIN uint64 AS numeric(20,0)\n"),
    ("amount accepts 2^256", f"VALUE <= {UINT256_MAX}", f"VALUE <= {UINT256_MAX + 1}"),
    ("amount accepts 0", "VALUE > 0\n", "VALUE >= 0\n"),
    ("uint64 accepts 2^64", f"VALUE <= {UINT64_MAX}", f"VALUE <= {UINT64_MAX + 1}"),
    ("uint64 accepts -1", f"VALUE >= 0 AND VALUE <= {UINT64_MAX}", f"VALUE >= -1 AND VALUE <= {UINT64_MAX}"),
    ("nonnegative_bigint accepts -1", "CHECK (VALUE >= 0);", "CHECK (VALUE >= -1);"),
    ("bytes32 accepts more than 32 bytes", "octet_length(VALUE) = 32", "octet_length(VALUE) >= 32"),
    ("evm_address accepts more than 20 bytes", "octet_length(VALUE) = 20", "octet_length(VALUE) >= 20"),
    ("token decimals accept 256", "BETWEEN 0 AND 255", "BETWEEN 0 AND 256"),
    ("token decimals accept -1", "BETWEEN 0 AND 255", "BETWEEN -1 AND 255"),
    ("message attempts accept -1", "CHECK (attempts >= 0)", "CHECK (attempts >= -1)"),
    ("transfer log index equal to the payment log index",
     "CHECK (transfer_log_index > log_index)", "CHECK (transfer_log_index >= log_index)"),
    ("new-order contract read without FOR SHARE", "WHERE id = contract_id FOR SHARE;", "WHERE id = contract_id;"),
    ("new-order contract read FOR KEY SHARE", "WHERE id = contract_id FOR SHARE;",
     "WHERE id = contract_id FOR KEY SHARE;"),
    ("new-order contract read FOR UPDATE", "WHERE id = contract_id FOR SHARE;",
     "WHERE id = contract_id FOR UPDATE;"),
    ("new-order contract read as the caller", "RETURNS checkout_contracts\nLANGUAGE sql SECURITY DEFINER",
     "RETURNS checkout_contracts\nLANGUAGE sql SECURITY INVOKER"),
    ("orders.deadline as integer", "    deadline uint64 NOT NULL,\n    checkout_contract_id",
     "    deadline integer NOT NULL,\n    checkout_contract_id"),
    ("orders.deadline as bigint", "    deadline uint64 NOT NULL,\n    checkout_contract_id",
     "    deadline bigint NOT NULL,\n    checkout_contract_id"),
    ("payment_records.deadline as integer", "    deadline uint64 NOT NULL,\n    -- The EIP-712",
     "    deadline integer NOT NULL,\n    -- The EIP-712"),
    ("payment_records.deadline as bigint", "    deadline uint64 NOT NULL,\n    -- The EIP-712",
     "    deadline bigint NOT NULL,\n    -- The EIP-712"),
    ("block_fingerprints.block_time as bigint", "block_time uint64 NOT NULL", "block_time bigint NOT NULL"),
    ("history sequence accepts 0", "CHECK (sequence >= 1)", "CHECK (sequence >= 0)"),
    ("history sequence refuses 1", "CHECK (sequence >= 1)", "CHECK (sequence >= 2)"),
    ("unsafe-record check covers finalized too", "WHERE payment_record_id = NEW.id AND status = 'unsafe'",
     "WHERE payment_record_id = NEW.id AND status IN ('unsafe', 'finalized')"),
    ("unsafe-record check covers finalized instead of unsafe", "WHERE payment_record_id = NEW.id AND status = 'unsafe'",
     "WHERE payment_record_id = NEW.id AND status = 'finalized'"),
    ("unsafe-record check refuses a live record", "WHERE id = NEW.id AND dropped_at IS NOT NULL",
     "WHERE id = NEW.id AND dropped_at IS NULL"),
    ("unsafe-record check reads the record as the update left it, not at commit",
     "EXISTS (SELECT FROM payment_records WHERE id = NEW.id AND dropped_at IS NOT NULL)",
     "NEW.dropped_at IS NOT NULL"),
    ("finalize check only when the record changes too",
     "NEW.status = 'finalized' AND paying.dropped_at IS NOT NULL",
     "NEW.status = 'finalized' AND NEW.payment_record_id IS DISTINCT FROM OLD.payment_record_id "
     "AND paying.dropped_at IS NOT NULL"),
    ("finalize check refuses a live record", "NEW.status = 'finalized' AND paying.dropped_at IS NOT NULL",
     "NEW.status = 'finalized' AND paying.dropped_at IS NULL"),
    # A run-time role makes no temporary object and runs only the functions granted to it.
    ("temporary objects not revoked from PUBLIC",
     "DO $$ BEGIN EXECUTE format('REVOKE TEMPORARY ON DATABASE %I FROM PUBLIC', current_database()); END $$;\n", ""),
    ("functions executable by PUBLIC", "REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA public FROM PUBLIC;\n", ""),
    # An unsafe order goes back to waiting only from the record it left, dropped at commit.
    ("reversal check reads the record the order points at after the update",
     "WHERE id = OLD.payment_record_id AND dropped_at IS NULL",
     "WHERE id = NEW.payment_record_id AND dropped_at IS NULL"),
    # A waiting order expires only while no live record carries its terms.
    ("expiry check matches records by order id, not by terms",
     "WHERE terms_digest = NEW.terms_digest AND dropped_at IS NULL",
     "WHERE order_id = NEW.id AND dropped_at IS NULL"),
    ("expiry check counts only records with a transfer",
     "WHERE terms_digest = NEW.terms_digest AND dropped_at IS NULL",
     "WHERE terms_digest = NEW.terms_digest AND dropped_at IS NULL AND transfer_log_index IS NOT NULL"),
    ("expiry check counts only records not yet applied",
     "WHERE terms_digest = NEW.terms_digest AND dropped_at IS NULL",
     "WHERE terms_digest = NEW.terms_digest AND dropped_at IS NULL AND applied_at IS NULL"),
    # Row locks of the checks.
    ("order-update record read without FOR SHARE", "WHERE id = NEW.payment_record_id FOR SHARE;",
     "WHERE id = NEW.payment_record_id;"),
    ("order-update record read FOR KEY SHARE", "WHERE id = NEW.payment_record_id FOR SHARE;",
     "WHERE id = NEW.payment_record_id FOR KEY SHARE;"),
    ("send receiver link read without FOR SHARE", "user_id = NEW.receiving_user_id\n            FOR SHARE",
     "user_id = NEW.receiving_user_id"),
    ("send receiver link read FOR KEY SHARE", "user_id = NEW.receiving_user_id\n            FOR SHARE",
     "user_id = NEW.receiving_user_id\n            FOR KEY SHARE"),
    ("send receiver link read FOR UPDATE", "user_id = NEW.receiving_user_id\n            FOR SHARE",
     "user_id = NEW.receiving_user_id\n            FOR UPDATE"),
    ("payout wallet read without FOR SHARE", "WHERE id = app FOR SHARE;", "WHERE id = app;"),
    ("payout wallet read FOR KEY SHARE", "WHERE id = app FOR SHARE;", "WHERE id = app FOR KEY SHARE;"),
    ("payout wallet read FOR UPDATE", "WHERE id = app FOR SHARE;", "WHERE id = app FOR UPDATE;"),
    ("payout wallet read as the caller", "RETURNS nonzero_address\nLANGUAGE sql SECURITY DEFINER",
     "RETURNS nonzero_address\nLANGUAGE sql SECURITY INVOKER"),
    # The chain lock of the fingerprint checks.
    *[(f"fingerprint {check} check {label}", f"pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8({row}.chain_id))",
       replacement)
      for check, row in (("insert", "NEW"), ("delete", "OLD"))
      for label, replacement in (
          ("takes no chain lock", "pg_sleep(0)"),
          ("tries the chain lock without waiting",
           f"pg_try_advisory_xact_lock(hashtext('block_fingerprints'), hashint8({row}.chain_id))"),
          ("takes a shared chain lock",
           f"pg_advisory_xact_lock_shared(hashtext('block_fingerprints'), hashint8({row}.chain_id))"),
          ("locks the chain id alone, the chain reader's key", f"pg_advisory_xact_lock({row}.chain_id)"),
      )],
    ("fingerprint insert check reads the tip before it takes the chain lock",
     "    PERFORM pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(NEW.chain_id));\n"
     "    SELECT * INTO tip FROM block_fingerprints\n"
     "    WHERE chain_id = NEW.chain_id\n"
     "    ORDER BY number DESC\n"
     "    LIMIT 1;\n",
     "    SELECT * INTO tip FROM block_fingerprints\n"
     "    WHERE chain_id = NEW.chain_id\n"
     "    ORDER BY number DESC\n"
     "    LIMIT 1;\n"
     "    PERFORM pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(NEW.chain_id));\n"),
    # Wrong versions an independent check wrote, each caught by its own test.
    ("transfer check forgives a record the engine applied", "IF FOUND AND paying.transfer_log_index IS NULL THEN",
     "IF FOUND AND paying.transfer_log_index IS NULL AND paying.applied_at IS NULL THEN"),
    ("history check fires only on updates of status, record, or payer",
     "CREATE CONSTRAINT TRIGGER orders_update_has_history\n    AFTER UPDATE ON orders",
     "CREATE CONSTRAINT TRIGGER orders_update_has_history\n    AFTER UPDATE OF status, payment_record_id, payer ON orders"),
    ("retired contract refused only when retired before the order's transaction began",
     "IF contract.retired_at IS NOT NULL THEN",
     "IF contract.retired_at IS NOT NULL AND contract.retired_at <= now() THEN"),
    ("uint64 whole check through trunc()", "CONSTRAINT uint64_whole CHECK (scale(VALUE) = 0)",
     "CONSTRAINT uint64_whole CHECK (VALUE = trunc(VALUE))"),
    ("history check refuses only a sequence above its order's", "IF NEW.sequence <> current_order.sequence THEN",
     "IF NEW.sequence > current_order.sequence THEN"),
    # A payout page is used once, before its expiry, and holds a whole registration or none.
    ("payout page used at its expiry time", "CHECK (used_at < expires_at)", "CHECK (used_at <= expires_at)"),
    ("payout page expiry check compares the creation time", "CHECK (used_at < expires_at)",
     "CHECK (used_at > created_at)"),
    ("payout page used time cleared after it is set",
     "NEW.used_at IS DISTINCT FROM OLD.used_at THEN\n        RAISE EXCEPTION 'payout page was used at %'",
     "NEW.used_at <> OLD.used_at THEN\n        RAISE EXCEPTION 'payout page was used at %'"),
    ("payout page used-once check fires only on registration pages",
     "BEFORE UPDATE ON payout_pages\n    FOR EACH ROW EXECUTE",
     "BEFORE UPDATE ON payout_pages\n    FOR EACH ROW WHEN (OLD.name IS NOT NULL) EXECUTE"),
    ("payout page used-once check fires only on change pages",
     "BEFORE UPDATE ON payout_pages\n    FOR EACH ROW EXECUTE",
     "BEFORE UPDATE ON payout_pages\n    FOR EACH ROW WHEN (OLD.name IS NULL) EXECUTE"),
    ("payout page used-once check fires after the update, not before it",
     "BEFORE UPDATE ON payout_pages\n    FOR EACH ROW EXECUTE FUNCTION payout_pages_check_update();",
     "AFTER UPDATE ON payout_pages\n    FOR EACH ROW EXECUTE FUNCTION payout_pages_check_update();"),
    ("payout page used-once check runs as its definer",
     "CREATE FUNCTION payout_pages_check_update() RETURNS trigger\nLANGUAGE plpgsql\n",
     "CREATE FUNCTION payout_pages_check_update() RETURNS trigger\nLANGUAGE plpgsql SECURITY DEFINER\n"),
    ("payout page used_at may move to a later time",
     "NEW.used_at IS DISTINCT FROM OLD.used_at THEN\n        RAISE EXCEPTION 'payout page was used at %'",
     "NEW.used_at < OLD.used_at THEN\n        RAISE EXCEPTION 'payout page was used at %'"),
    ("payout page used_at may be cleared",
     "NEW.used_at IS DISTINCT FROM OLD.used_at THEN\n        RAISE EXCEPTION 'payout page was used at %'",
     "NEW.used_at IS NOT NULL AND NEW.used_at IS DISTINCT FROM OLD.used_at THEN\n"
     "        RAISE EXCEPTION 'payout page was used at %'"),
    ("payout page registration may hold a name without a webhook url",
     "        (name IS NULL) = (webhook_url IS NULL)\n        AND (name IS NULL) = (api_key_hash IS NULL)",
     "        (name IS NULL) = (name IS NULL)\n        AND (name IS NULL) = (api_key_hash IS NULL)"),
    # The payout_pages columns: each one's type and NOT NULL, and an app id with no reference, since
    # a registration page names an app that does not exist yet.
    ("payout page app_id may be null",
     "    app_id uuid NOT NULL,\n    -- The message a wallet signs on the page states both times.",
     "    app_id uuid,\n    -- The message a wallet signs on the page states both times."),
    ("payout page app_id references apps",
     "    app_id uuid NOT NULL,\n    -- The message a wallet signs on the page states both times.",
     "    app_id uuid NOT NULL REFERENCES apps (id),\n    -- The message a wallet signs on the page states both times."),
    ("payout page created_at may be null",
     "    created_at timestamptz NOT NULL,\n    expires_at timestamptz NOT NULL,\n    -- Set once, when a wallet",
     "    created_at timestamptz,\n    expires_at timestamptz NOT NULL,\n    -- Set once, when a wallet"),
    ("payout page expires_at may be null",
     "    expires_at timestamptz NOT NULL,\n    -- Set once, when a wallet proves itself on the page, and only before expires_at.",
     "    expires_at timestamptz,\n    -- Set once, when a wallet proves itself on the page, and only before expires_at."),
    ("payout page token hash stored as bytea",
     "    token_hash bytes32 PRIMARY KEY,\n    -- The new app's id for a registration",
     "    token_hash bytea PRIMARY KEY,\n    -- The new app's id for a registration"),
    ("payout page API key hash stored as bytea",
     "    api_key_hash bytes32,\n    webhook_secret bytea,\n    webhook_secret_nonce bytea,\n"
     "    CONSTRAINT payout_pages_used_before_expiry",
     "    api_key_hash bytea,\n    webhook_secret bytea,\n    webhook_secret_nonce bytea,\n"
     "    CONSTRAINT payout_pages_used_before_expiry"),
    # The worker's privileges on payout_pages: it reads every column, inserts a page unused, and
    # sets used_at and proof_attempts only.
    ("payout page used_at inserted by the worker",
     "    webhook_secret, webhook_secret_nonce) ON payout_pages",
     "    webhook_secret, webhook_secret_nonce, used_at) ON payout_pages"),
    ("payout page expires_at updated by the worker",
     "GRANT UPDATE (used_at, proof_attempts) ON payout_pages TO honist_worker;",
     "GRANT UPDATE (used_at, proof_attempts, expires_at) ON payout_pages TO honist_worker;"),
    ("payout page columns all updated by the worker",
     "GRANT UPDATE (used_at, proof_attempts) ON payout_pages TO honist_worker;",
     "GRANT UPDATE ON payout_pages TO honist_worker;"),
    ("payout_pages not read by the worker",
     "    order_history, messages, payout_pages\n    TO honist_worker;",
     "    order_history, messages\n    TO honist_worker;"),
    # A link page is used only before its expiry.
    ("link_pages_used_before_expiry dropped",
     ",\n    CONSTRAINT link_pages_used_before_expiry CHECK (expires_at > used_at)\n", "\n"),
    ("link_pages_used_before_expiry takes a page used at its expiry time",
     "CHECK (expires_at > used_at)", "CHECK (expires_at >= used_at)"),
]

# (name, [(text, replacement), ...]) for a mutant that changes two places of
# migrations/0001_schema.sql. Each text appears exactly once when its edit runs.
HAND_SCHEMA_EDITS = [
    ("fingerprint delete check reads the chain before it takes the chain lock", [
        ("    PERFORM pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(OLD.chain_id));\n", ""),
        ("    END IF;\n    RETURN NULL;\nEND\n$$;\n\nCREATE CONSTRAINT TRIGGER block_fingerprints_no_gap",
         "    END IF;\n    PERFORM pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(OLD.chain_id));\n"
         "    RETURN NULL;\nEND\n$$;\n\nCREATE CONSTRAINT TRIGGER block_fingerprints_no_gap"),
    ]),
    # A block deleted next to another deleted block has no stored block at its own neighbouring
    # number, so a hole of two or more blocks goes unseen.
    ("fingerprint delete check looks only at the neighbouring block numbers", [
        ("number < OLD.number", "number = OLD.number - 1"),
        ("number > OLD.number", "number = OLD.number + 1"),
    ]),
]

# (name, statement) run as honist_owner after the real migrations, each giving a run-time role a
# privilege of its database that the schema withholds, or, as a default privilege, a privilege on
# every object a later migration creates.
HAND_SQL_MUTANTS = [
    ("worker creates objects in schema public", "GRANT CREATE ON SCHEMA public TO honist_worker"),
    ("HTTP role creates schemas in its database",
     "DO $$ BEGIN EXECUTE format('GRANT CREATE ON DATABASE %I TO honist_http', current_database()); END $$"),
    ("HTTP role moves the payment record sequence",
     "GRANT USAGE, UPDATE ON SEQUENCE payment_records_id_seq TO honist_http"),
    ("HTTP role reads payout pages through a view that runs as its owner",
     "CREATE VIEW payout_pages_for_http AS SELECT * FROM payout_pages;\n"
     "GRANT SELECT ON payout_pages_for_http TO honist_http"),
    ("worker deletes payout pages", "GRANT DELETE ON payout_pages TO honist_worker"),
    ("worker truncates payout pages", "GRANT TRUNCATE ON payout_pages TO honist_worker"),
    ("HTTP role reads the token hash column of payout pages", "GRANT SELECT (token_hash) ON payout_pages TO honist_http"),
    ("HTTP role inserts payout pages",
     "GRANT INSERT (token_hash, app_id, created_at, expires_at) ON payout_pages TO honist_http"),
    ("PUBLIC reads payout pages", "GRANT SELECT ON payout_pages TO PUBLIC"),
    ("payout_pages row-level security on with no policy", "ALTER TABLE payout_pages ENABLE ROW LEVEL SECURITY"),
    *[(f"new {kind.lower()} granted ALL to {grantee} by default",
       f"ALTER DEFAULT PRIVILEGES FOR ROLE honist_owner IN SCHEMA public GRANT ALL ON {kind} TO {grantee}")
      for kind in ("TABLES", "SEQUENCES", "FUNCTIONS")
      for grantee in ("honist_http", "honist_worker", "PUBLIC")],
]

# (name, text added to the end of roles.sql) run by the superuser on the cluster, each giving a
# run-time role a privilege that outlives one database.
HAND_ROLES_MUTANTS = [
    ("worker sets session_replication_role", "GRANT SET ON PARAMETER session_replication_role TO honist_worker;\n"),
    ("template1 lets the worker create in schema public",
     "\\c template1\nGRANT CREATE ON SCHEMA public TO honist_worker;\n\\c postgres\n"),
]

# The body of `honist_db::migrate`, which the migrate mutants below replace.
MIGRATE_CALL = "    MIGRATOR.run(owner).await\n"

# (name, file under the crate, text, replacement). Each text appears exactly once in its file.
RUST_MUTANTS = [
    ("check_role accepts a superuser", "src/lib.rs",
     "actual == expected && !superuser && bypasses_rls == expected_bypasses_rls",
     "actual == expected && bypasses_rls == expected_bypasses_rls"),
    ("check_role ignores BYPASSRLS", "src/lib.rs",
     "actual == expected && !superuser && bypasses_rls == expected_bypasses_rls",
     "actual == expected && !superuser"),
    ("ChainId wraps on write", "src/codec.rs", "Ok(i64::try_from(self.get())?)", "Ok(self.get() as i64)"),
    ("ChainId wraps on read", "src/codec.rs", "Ok(ChainId::new(u64::try_from(raw)?))", "Ok(ChainId::new(raw as u64))"),
    ("Address bytes reversed on write", "src/codec.rs", "Ok(self.0.0)",
     "Ok({ let mut bytes = self.0.0; bytes.reverse(); bytes })"),
    ("Address bytes reversed on read", "src/codec.rs", "Ok(Address::from(raw))",
     "Ok(Address::from({ let mut bytes = raw; bytes.reverse(); bytes }))"),
    ("B256 bytes reversed on write", "src/codec.rs", "Ok(self.0)\n",
     "Ok({ let mut bytes = self.0; bytes.reverse(); bytes })\n"),
    ("B256 bytes reversed on read", "src/codec.rs", "Ok(B256::from(raw))",
     "Ok(B256::from({ let mut bytes = raw; bytes.reverse(); bytes }))"),
    ("Type::compatible accepts every type", "src/codec.rs", "T::Raw::compatible(ty)", "{ let _ = ty; true }"),
    ("text numeric decode drops a fraction", "src/codec.rs",
     "if !fraction.bytes().all(|b| b == b'0') {", "if false && !fraction.bytes().all(|b| b == b'0') {"),
    ("Deadline read saturates above u64::MAX", "src/codec.rs",
     "u64::try_from(raw.0)?", "u64::try_from(raw.0).unwrap_or(u64::MAX)"),
    # `honist_db::migrate` is sqlx's `Migrator::run` of the crate's migrations, which creates the
    # history table `_sqlx_migrations` and, for each migration the history lacks, runs its SQL and
    # writes its history row. Every other test starts from a copy of honist-test-db's template, so
    # migrate::migrate_makes_on_an_empty_database_what_a_copy_of_the_template_holds is the test
    # that runs `honist_db::migrate`.
    ("migrate does nothing", "src/lib.rs", MIGRATE_CALL, "    let _ = (&MIGRATOR, owner);\n    Ok(())\n"),
    ("migrate leaves out its last migration", "src/lib.rs", MIGRATE_CALL,
     "    let last = MIGRATOR.iter().map(|m| m.version).max().expect(\"a migration\");\n"
     "    MIGRATOR.run_to(last - 1, owner).await\n"),
    ("migrate writes each history row without running the migration's SQL", "src/lib.rs", MIGRATE_CALL,
     "    MIGRATOR.skip(owner, None).await\n"),
    ("migrate runs each migration's SQL and keeps no history", "src/lib.rs", MIGRATE_CALL,
     "    for migration in MIGRATOR.iter() {\n"
     "        sqlx::raw_sql(migration.sql.clone()).execute(owner).await?;\n"
     "    }\n    Ok(())\n"),
    ("migrate keeps its history in another table than _sqlx_migrations", "src/lib.rs", MIGRATE_CALL,
     "    let mut migrator = Migrator::with_migrations(MIGRATOR.iter().cloned().collect());\n"
     "    migrator.dangerous_set_table_name(\"_honist_migrations\");\n"
     "    migrator.run(owner).await\n"),
]

# Mutants no test can catch, by name, with the reason the engine behaves the same.
EQUIVALENT = {
    "operand checkout_contracts_check_change: drop `TG_OP = 'UPDATE'` from `TG_OP = 'UPDATE' AND OLD.verified_at IS NOT NULL AND NEW.verified_at IS DISTINCT FROM OLD.verified_at`":
        "on INSERT, OLD is null, so OLD.verified_at IS NOT NULL is already false",
    "operand checkout_contracts_check_change: drop `TG_OP = 'UPDATE'` from `TG_OP = 'UPDATE' AND OLD.retired_at IS NOT NULL AND NEW.retired_at IS DISTINCT FROM OLD.retired_at`":
        "on INSERT, OLD is null, so OLD.retired_at IS NOT NULL is already false",
    "operand block_fingerprints_check_new: drop `FOUND` from `FOUND AND NEW.number <> tip.number + 1`":
        "with no stored row, tip is all null, so NEW.number <> tip.number + 1 is null and the IF is not taken",
    "operand block_fingerprints_check_new: drop `FOUND` from `FOUND AND NEW.parent_hash <> tip.hash`":
        "with no stored row, tip is all null, so NEW.parent_hash <> tip.hash is null and the IF is not taken",
    "operand orders_check_history: drop `new_status = NEW.status` from `order_id = NEW.id AND sequence = NEW.sequence AND old_status = OLD.status AND new_status = NEW.status`":
        "order_history_current_status makes the row of sequence n carry the status update n set, and only update n has sequence n",
    "operand order_message_kind: drop `old_status = 'unsafe'` from `event = 'status_change' AND old_status = 'unsafe' AND new_status = 'waiting'`":
        "orders_status_step allows only unsafe to waiting into waiting, and orders_update_has_history makes a row's old status the order's",
    "operand order_message_kind: drop `new_status = 'waiting'` from `event = 'status_change' AND old_status = 'unsafe' AND new_status = 'waiting'`":
        "the arms before it answer every status_change into unsafe, finalized, or expired, so a status_change "
        "from unsafe that reaches this arm goes to waiting",
    "operand order_message_kind: drop `event = 'status_change'` from `event = 'status_change' AND old_status = 'unsafe' AND new_status = 'waiting'`":
        "order_history_status_change_check makes every stored row from unsafe to waiting a status_change",
    "where payout_wallet_for_new_order: `id = app` made true":
        "row-level security binds the function's owner too, so it shows the function only the app the inserting "
        "transaction set, and the orders policy makes NEW.app_id that app",
    "operand orders_check_new: drop `app_id = NEW.app_id` from `app_id = NEW.app_id AND user_id = NEW.receiving_user_id`":
        "row-level security shows the inserting transaction only its own app's wallet links, and the orders policy makes NEW.app_id that app",
    "hand fingerprint delete check takes a shared chain lock":
        "a shared lock still waits for an insert's lock, so an insert and a delete of one chain still run one at a "
        "time; two deletes need not, because a hole needs a stored block on each side of the deleted one, which "
        "neither delete removed, so each delete's check at commit finds both",
    "constraint block_fingerprints_pkey":
        "block_fingerprints_check_new refuses every number but the one after the stored tip, under the chain lock "
        "and at READ COMMITTED (block_fingerprints_read_committed), and no run-time role may update a fingerprint, "
        "so a second row of one number never reaches the key",
    "constraint block_fingerprints_chain_id_not_null":
        "Postgres refuses to drop the NOT NULL of a primary key column, so the mutant changes nothing, and the key "
        "that holds it, block_fingerprints_pkey, is equivalent",
    "constraint block_fingerprints_number_not_null":
        "Postgres refuses to drop the NOT NULL of a primary key column, so the mutant changes nothing, and the key "
        "that holds it, block_fingerprints_pkey, is equivalent",
    "privilege payout_pages row-level security on with no policy":
        "no role meets it: honist_worker has BYPASSRLS, honist_http and PUBLIC hold no privilege on payout_pages, "
        "so their statements fail with 42501 either way, and row-level security binds the table's owner, "
        "honist_owner, only with FORCE ROW LEVEL SECURITY",
}


@dataclass
class Mutant:
    name: str
    kind: str
    # An extra migration that runs after the real ones.
    sql: str | None = None
    # The whole text of 0001_schema.sql, changed.
    schema: str | None = None
    # The whole text of roles.sql, changed.
    roles: str | None = None
    # Test binaries built from changed Rust source.
    binaries: list[str] | None = None
    # A catalog mutant that removes an object others depend on may need CASCADE.
    may_cascade: bool = False
    # Removing an enum label can make the migration fail to apply, which every test then shows.
    may_not_build: bool = False
    status: str = ""
    passed: int = 0
    caught_by: str = ""
    detail: str = ""


# ---------------------------------------------------------------------------------------------
# Postgres clusters, one per slot


class Slot:
    def __init__(self, index: int, socket_root: str):
        self.index = index
        self.data = WORK / "clusters" / f"slot-{index}"
        self.socket = f"{socket_root}/{index}"
        self.url = f"postgres://postgres@localhost/postgres?host={self.socket}"

    def start(self):
        shutil.rmtree(self.data, ignore_errors=True)
        self.data.parent.mkdir(parents=True, exist_ok=True)
        os.makedirs(self.socket, mode=0o700, exist_ok=True)
        run(["initdb", f"--pgdata={self.data}", "--username=postgres", "--auth=trust", "--no-instructions"])
        options = (
            f"-c listen_addresses='' -c unix_socket_directories='{self.socket}' "
            f"-c max_connections={MAX_CONNECTIONS} -c fsync=off -c synchronous_commit=off "
            "-c full_page_writes=off -c autovacuum=off"
        )
        run(["pg_ctl", f"--pgdata={self.data}", f"--log={self.data}.log", "--wait", "start", "-o", options])

    def stop(self):
        subprocess.run(["pg_ctl", f"--pgdata={self.data}", "--mode=immediate", "--wait", "stop"],
                       capture_output=True)
        shutil.rmtree(self.data, ignore_errors=True)

    def psql(self, sql: str, database: str = "postgres", user: str = "postgres", single_transaction=False,
             extra: list[str] = ()):
        command = ["psql", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", *extra,
                   "-h", self.socket, "-U", user, "-d", database, "-f", "-"]
        if single_transaction:
            command.insert(1, "-1")
        return subprocess.run(command, input=sql, capture_output=True, text=True)

    def query(self, sql: str, database: str = "postgres") -> list[list[str]]:
        """Rows end with a zero byte and fields with a unit separator, because a constraint's
        definition can span lines."""
        result = self.psql(sql, database, extra=["-0", "-F", FIELD_SEPARATOR])
        if result.returncode != 0:
            sys.exit(f"query failed on slot {self.index}: {result.stderr}\n{sql}")
        return [row.split(FIELD_SEPARATOR) for row in result.stdout.split("\0") if row.strip("\n")]

    def reset(self, roles_sql: str):
        """Drops every database the last run left, and makes the three roles again from roles_sql.
        A killed test binary leaves server processes behind that may still create or drop a
        database, so each is ended first, and a reset that races one is tried again. A roles
        mutant may grant a role a privilege on template1 or on a configuration parameter, which
        DROP OWNED revokes, so DROP ROLE then succeeds."""
        drop_owned = ("SELECT format('DROP OWNED BY %I', rolname) FROM pg_roles "
                      f"WHERE rolname IN ({', '.join(repr(role) for role in ROLES.values())}) \\gexec\n")
        for attempt in range(RESET_ATTEMPTS):
            result = self.psql(
                f"SELECT pg_terminate_backend(pid, {BACKEND_EXIT_WAIT_MS}) FROM pg_stat_activity "
                "WHERE backend_type = 'client backend' AND pid <> pg_backend_pid();\n"
                "SELECT format('DROP DATABASE IF EXISTS %I WITH (FORCE)', datname) FROM pg_database "
                "WHERE datname <> 'postgres' AND NOT datistemplate \\gexec\n"
                "\\c template1\n" + drop_owned + "\\c postgres\n" + drop_owned +
                "DROP ROLE IF EXISTS honist_http, honist_worker, honist_owner;\n" + roles_sql
            )
            if result.returncode == 0:
                return
            time.sleep(attempt + 1)
        raise RuntimeError(f"slot {self.index} reset failed: {result.stderr}")

    def apply(self, database: str, migrations_dir: Path) -> str | None:
        """Runs each migration file as honist_owner, as sqlx does, and returns the first error."""
        for path in sorted(migrations_dir.glob("*.sql")):
            result = self.psql(path.read_text(), database, ROLES["owner"], single_transaction=True)
            if result.returncode != 0:
                return result.stderr.strip()
        return None

    def probe(self, migrations_dir: Path) -> str | None:
        """Applies the migrations to a scratch database and returns the first error, if any."""
        self.psql("CREATE DATABASE honist_probe OWNER honist_owner")
        try:
            return self.apply("honist_probe", migrations_dir)
        finally:
            self.psql("DROP DATABASE honist_probe WITH (FORCE)")


def run(command, **kwargs):
    result = subprocess.run(command, capture_output=True, text=True, **kwargs)
    if result.returncode != 0:
        sys.exit(f"{' '.join(map(str, command))} failed:\n{result.stdout}\n{result.stderr}")
    return result.stdout


# ---------------------------------------------------------------------------------------------
# Test binaries


def test_binaries(workspace: Path, env=None) -> dict[str, str]:
    """Builds the honist-db unit tests and database tests and returns their paths."""
    out = run(["cargo", "test", "-p", "honist-db", "--lib", "--test", "db", "--no-run", "--locked",
               "--message-format=json"], cwd=workspace, env=env)
    binaries = {}
    for line in out.splitlines():
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact" or not message.get("executable"):
            continue
        target = message["target"]
        if target["name"] == "db":
            binaries["db"] = message["executable"]
        elif target["name"] == "honist_db" and message["profile"]["test"]:
            binaries["lib"] = message["executable"]
    if set(binaries) != {"db", "lib"}:
        sys.exit(f"cargo built {binaries}, not the unit and database test binaries")
    return binaries


def build_rust_mutants(mutants: list[Mutant]) -> dict[str, str]:
    """Builds the test binaries of each Rust mutant from a copy of the workspace, and of the
    unchanged copy, which the baseline runs. Every build first rewrites each file a mutant
    changes, so its time is newer than the last build's and cargo rebuilds the crate."""
    shutil.rmtree(RUST_COPY, ignore_errors=True)
    RUST_COPY.mkdir(parents=True)
    for name in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]:
        shutil.copy2(REPO / name, RUST_COPY / name)
    # honist-checkout reads the contract interface from contracts/src at compile time.
    for directory in ["crates", "test-vectors", "contracts/src"]:
        shutil.copytree(REPO / directory, RUST_COPY / directory, ignore=shutil.ignore_patterns("target"))
    BIN_DIR.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CARGO_TARGET_DIR=str(RUST_TARGET))
    files = sorted({file for _, file, _, _ in RUST_MUTANTS})
    originals = {file: (CRATE / file).read_text() for file in files}

    def build(slug: str, changes: dict[str, str]) -> list[str]:
        for file in files:
            (RUST_COPY / "crates" / "honist-db" / file).write_text(changes.get(file, originals[file]))
        built = test_binaries(RUST_COPY, env)
        paths = []
        for kind in ["lib", "db"]:
            path = BIN_DIR / f"{slug}-{kind}"
            shutil.copy2(built[kind], path)
            paths.append(str(path))
        return paths

    baseline = build("baseline", {})
    for index, (name, file, text, replacement) in enumerate(RUST_MUTANTS):
        count = originals[file].count(text)
        if count != 1:
            sys.exit(f"Rust mutant {name!r}: {text!r} appears {count} times in {file}, not once")
        print(f"building Rust mutant {index + 1}/{len(RUST_MUTANTS)}: {name}")
        binaries = build(f"rust-{index:02d}", {file: originals[file].replace(text, replacement)})
        mutants.append(Mutant(name=f"rust {name}", kind="rust", binaries=binaries))
    return {"lib": baseline[0], "db": baseline[1]}


# ---------------------------------------------------------------------------------------------
# Mutants from the catalog


def catalog_mutants(slot: Slot, roles_sql: str) -> list[Mutant]:
    slot.reset(roles_sql)
    slot.psql("CREATE DATABASE honist_catalog OWNER honist_owner")
    error = slot.apply("honist_catalog", CRATE / "migrations")
    if error:
        sys.exit(f"the real migrations fail: {error}")
    q = lambda sql: slot.query(sql, "honist_catalog")
    mutants = []

    for rel, domain, name, deferrable, definition in q("""
            SELECT coalesce(conrelid::regclass::text, ''), coalesce(nullif(contypid, 0)::regtype::text, ''),
                   conname, condeferrable, pg_get_constraintdef(oid)
            FROM pg_constraint WHERE connamespace = 'public'::regnamespace AND contype <> 't'
            ORDER BY conname"""):
        if domain:
            mutants.append(Mutant(f"constraint {name}", "catalog", sql=f"ALTER DOMAIN {domain} DROP CONSTRAINT {name}"))
            continue
        mutants.append(Mutant(f"constraint {name}", "catalog", sql=f"ALTER TABLE {rel} DROP CONSTRAINT {name}",
                              may_cascade=True))
        if deferrable == "t":
            immediate = re.sub(r"\s*DEFERRABLE( INITIALLY DEFERRED)?", "", definition)
            mutants.append(Mutant(f"constraint {name} checked per statement", "catalog",
                                  sql=f"ALTER TABLE {rel} DROP CONSTRAINT {name};\n"
                                      f"ALTER TABLE {rel} ADD CONSTRAINT {name} {immediate}"))

    for (index,) in q("""
            SELECT i.indexrelid::regclass::text FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid
            WHERE c.relnamespace = 'public'::regnamespace AND i.indisunique
              AND NOT EXISTS (SELECT FROM pg_constraint k WHERE k.conindid = i.indexrelid)"""):
        mutants.append(Mutant(f"index {index}", "catalog", sql=f"DROP INDEX {index}"))

    for name, rel in q("SELECT polname, polrelid::regclass::text FROM pg_policy ORDER BY 1"):
        mutants.append(Mutant(f"policy {name}", "catalog", sql=f"DROP POLICY {name} ON {rel}"))
        mutants.append(Mutant(f"policy {name} shows every app", "catalog",
                              sql=f"ALTER POLICY {name} ON {rel} USING (true)"))

    for rel, enabled, forced in q("""
            SELECT relname, relrowsecurity, relforcerowsecurity FROM pg_class
            WHERE relnamespace = 'public'::regnamespace AND relkind = 'r' ORDER BY 1"""):
        if enabled == "t":
            mutants.append(Mutant(f"rls-enable {rel}", "catalog", sql=f"ALTER TABLE {rel} DISABLE ROW LEVEL SECURITY"))
        if forced == "t":
            mutants.append(Mutant(f"rls-force {rel}", "catalog", sql=f"ALTER TABLE {rel} NO FORCE ROW LEVEL SECURITY"))

    for name, rel, deferrable, definition in q("""
            SELECT tgname, tgrelid::regclass::text, tgdeferrable, pg_get_triggerdef(oid)
            FROM pg_trigger WHERE NOT tgisinternal ORDER BY 1"""):
        mutants.append(Mutant(f"trigger {name}", "catalog", sql=f"DROP TRIGGER {name} ON {rel}"))
        if deferrable == "t":
            immediate = definition.replace("DEFERRABLE INITIALLY DEFERRED", "NOT DEFERRABLE INITIALLY IMMEDIATE")
            mutants.append(Mutant(f"trigger {name} checked per statement", "catalog",
                                  sql=f"DROP TRIGGER {name} ON {rel};\n{immediate}"))

    # A trigger function that reads an app-owned table must run as the caller: as its owner,
    # row-level security would show it no row in a worker transaction.
    app_owned = "|".join(APP_OWNED)
    for signature, body in q("""
            SELECT p.oid::regprocedure::text, replace(p.prosrc, E'\\n', ' ') FROM pg_proc p
            WHERE p.pronamespace = 'public'::regnamespace AND NOT p.prosecdef
              AND p.prorettype = 'trigger'::regtype ORDER BY 1"""):
        if re.search(rf"\bFROM\s+({app_owned})\b", body):
            mutants.append(Mutant(f"function {signature} runs as its owner", "catalog",
                                  sql=f"ALTER FUNCTION {signature} SECURITY DEFINER"))

    tables = [row[0] for row in q("""
            SELECT relname FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind = 'r'
              AND relname <> '_sqlx_migrations' ORDER BY 1""")]
    for short, role in GRANTEES.items():
        for table in tables:
            for privilege in TABLE_PRIVILEGES:
                [[held]] = q(f"SELECT has_table_privilege('{role}', '{table}', '{privilege}')")
                if held == "t":
                    continue
                mutants.append(Mutant(f"grant {short} {privilege} {table}", "catalog",
                                      sql=f"GRANT {privilege} ON {table} TO {role}"))
                if privilege not in COLUMN_PRIVILEGES:
                    continue
                [[held_some]] = q(f"SELECT has_any_column_privilege('{role}', '{table}', '{privilege}')")
                # A role that holds no column of the table is covered by the table grant above.
                if held_some == "t":
                    for (column,) in q(f"""
                            SELECT attname FROM pg_attribute
                            WHERE attrelid = '{table}'::regclass AND attnum > 0 AND NOT attisdropped
                              AND NOT has_column_privilege('{role}', '{table}', attname, '{privilege}')
                            ORDER BY attnum"""):
                        mutants.append(Mutant(f"grant {short} {privilege} ({column}) {table}", "catalog",
                                              sql=f"GRANT {privilege} ({column}) ON {table} TO {role}"))
        for (function,) in q(f"""
                SELECT oid::regprocedure::text FROM pg_proc
                WHERE pronamespace = 'public'::regnamespace
                  AND NOT has_function_privilege('{role}', oid, 'EXECUTE') ORDER BY 1"""):
            mutants.append(Mutant(f"grant {short} EXECUTE {function}", "catalog",
                                  sql=f"GRANT EXECUTE ON FUNCTION {function} TO {role}"))

    for rel, column, default, type_name, labels in q("""
            SELECT c.relname, a.attname, pg_get_expr(d.adbin, d.adrelid), format_type(a.atttypid, a.atttypmod),
                   coalesce((SELECT string_agg(enumlabel, ',' ORDER BY enumsortorder) FROM pg_enum
                             WHERE enumtypid = a.atttypid), '')
            FROM pg_attrdef d
            JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum
            JOIN pg_class c ON c.oid = d.adrelid
            WHERE c.relnamespace = 'public'::regnamespace AND a.attgenerated = '' ORDER BY 1, 2"""):
        mutants.append(Mutant(f"default {rel}.{column} dropped", "catalog",
                              sql=f"ALTER TABLE {rel} ALTER COLUMN {column} DROP DEFAULT"))
        if labels:
            current = default.split("'")[1]
            others = [f"'{label}'::{type_name}" for label in labels.split(",") if label != current]
        elif type_name == "timestamp with time zone":
            others = ["now() - interval '1 day'"]
        else:
            others = [f"({default}) + 1"]
        for other in others:
            mutants.append(Mutant(f"default {rel}.{column} = {other}", "catalog",
                                  sql=f"ALTER TABLE {rel} ALTER COLUMN {column} SET DEFAULT {other}"))

    for enum, label in q("SELECT enumtypid::regtype::text, enumlabel FROM pg_enum ORDER BY 1, enumsortorder"):
        mutants.append(Mutant(f"enum {enum} label '{label}' misspelled", "catalog",
                              sql=f"ALTER TYPE {enum} RENAME VALUE '{label}' TO '{label}_misspelled'"))

    slot.psql("DROP DATABASE honist_catalog WITH (FORCE)")
    return mutants


# ---------------------------------------------------------------------------------------------
# Mutants from the schema text


def mask(text: str) -> str:
    """The text with each comment blanked and each quoted literal's inside replaced by '_', so
    the scanners below see only code, at the same offsets."""
    out = list(text)
    i = 0
    while i < len(text):
        if text.startswith("--", i):
            end = text.find("\n", i)
            end = len(text) if end < 0 else end
            out[i:end] = " " * (end - i)
            i = end
        elif text[i] == "'":
            end = text.find("'", i + 1)
            out[i + 1:end] = "_" * (end - i - 1)
            i = end + 1
        else:
            i += 1
    return "".join(out)


def matching_paren(masked: str, open_index: int) -> int:
    depth = 0
    for i in range(open_index, len(masked)):
        if masked[i] == "(":
            depth += 1
        elif masked[i] == ")":
            depth -= 1
            if depth == 0:
                return i
    raise ValueError(f"no closing parenthesis after {open_index}")


def regions(masked: str) -> list[tuple[int, int]]:
    """Spans holding conditions: function bodies, CHECK expressions, and exclusion predicates."""
    spans = []
    for match in re.finditer(r"AS \$\$(.*?)\$\$;", masked, re.S):
        spans.append(match.span(1))
    for match in re.finditer(r"\bRETURN CASE\b.*?\bEND;|\bBEGIN ATOMIC\b.*?\bEND;", masked, re.S):
        spans.append(match.span())
    for match in re.finditer(r"\bCHECK\s*\(|\bEXCLUDE\b[^;]*?\bWHERE\s*\(", masked):
        open_index = match.end() - 1
        spans.append((open_index + 1, matching_paren(masked, open_index)))
    return sorted(spans)


SEGMENT_BOUNDARIES = {"CASE", "WHEN", "THEN", "ELSE", "END", "IF", "ELSIF", "WHERE", "SELECT", "FROM",
                      "INTO", "ORDER", "LIMIT", "FOR", "RETURN", "RAISE", "USING", "BEGIN", "DECLARE"}
TOKEN = re.compile(r"\(|\)|,|;|:=|\b[A-Za-z_][A-Za-z_0-9]*\b")


def segments(masked: str, start: int, end: int) -> list[tuple[int, int, str]]:
    """Splits a region into the stretches between keywords, commas, and parentheses, each with
    the keyword that opened it. A stretch inside parentheses is its own, and the stretch around
    the parentheses holds them whole."""
    stack = [(start, "")]
    out = []
    previous_word = ""
    for token in TOKEN.finditer(masked, start, end):
        value = token.group()
        upper = value.upper()
        if value == "(":
            stack.append((token.end(), "("))
        elif value == ")":
            begin, opener = stack.pop()
            out.append((begin, token.start(), opener))
        elif value in {",", ";", ":="} or (upper in SEGMENT_BOUNDARIES and value == upper
                                           and not (upper == "FROM" and previous_word == "DISTINCT")):
            begin, opener = stack[-1]
            out.append((begin, token.start(), opener))
            stack[-1] = (token.end(), upper if value not in {",", ";", ":="} else value)
        if value[0].isalpha():
            previous_word = upper
    for begin, opener in stack:
        out.append((begin, end, opener))
    return [(b, e, o) for b, e, o in out if masked[b:e].strip()]


def operands(masked: str, start: int, end: int) -> list[tuple[int, int]]:
    """The top-level OR operands of a stretch, or else its top-level AND operands, trimmed. The
    AND of BETWEEN x AND y is not an operator."""
    for operator in ("OR", "AND"):
        cuts = []
        depth = 0
        between = False
        for token in TOKEN.finditer(masked, start, end):
            value = token.group()
            if value == "(":
                depth += 1
            elif value == ")":
                depth -= 1
            elif depth == 0 and value == "BETWEEN":
                between = True
            elif depth == 0 and value == operator:
                if operator == "AND" and between:
                    between = False
                    continue
                cuts.append(token.span())
        if cuts:
            spans = []
            begin = start
            for cut_start, cut_end in cuts + [(end, end)]:
                text = masked[begin:cut_start]
                left = len(text) - len(text.lstrip())
                right = len(text.rstrip())
                spans.append((begin + left, begin + right))
                begin = cut_end
            return spans
    return []


def context(text: str, position: int) -> str:
    """The name of the function, domain, or constraint that holds a position."""
    best = (-1, "")
    for pattern in (r"CREATE (?:FUNCTION|DOMAIN) (\w+)", r"CONSTRAINT (\w+)", r"CREATE TABLE (\w+)"):
        for match in re.finditer(pattern, text[:position]):
            if match.start() > best[0]:
                best = (match.start(), match.group(1))
    return best[1]


def squash(text: str) -> str:
    return " ".join(text.split())


def text_mutants(schema: str) -> list[Mutant]:
    masked = mask(schema)
    mutants = []
    seen = set()

    def add(name: str, start: int, end: int, replacement: str, **kwargs):
        changed = schema[:start] + replacement + schema[end:]
        # The same condition in two places gets the number of its place.
        base, n = name, 1
        while name in seen:
            n += 1
            name = f"{base} #{n}"
        seen.add(name)
        mutants.append(Mutant(name, "text", schema=changed, **kwargs))

    for region_start, region_end in regions(masked):
        owner = context(masked, region_start)
        for begin, end, opener in segments(masked, region_start, region_end):
            spans = operands(masked, begin, end)
            whole = squash(schema[spans[0][0]:spans[-1][1]]) if spans else squash(schema[begin:end])
            for k, (op_start, op_end) in enumerate(spans):
                cut = (op_start, spans[k + 1][0]) if k < len(spans) - 1 else (spans[k - 1][1], op_end)
                add(f"operand {owner}: drop `{squash(schema[op_start:op_end])}` from `{whole}`", *cut, "")
            if opener == "WHERE" and not spans:
                text = schema[begin:end]
                add(f"where {owner}: `{squash(text)}` made true", begin + len(text) - len(text.lstrip()),
                    begin + len(text.rstrip()), "true")
        # Each IF ... THEN RAISE check switched off.
        for match in re.finditer(r"\bIF\b((?:(?!\bIF\b|\bTHEN\b).)*)\bTHEN\s+RAISE", masked[region_start:region_end], re.S):
            start, end = region_start + match.start(1), region_start + match.end(1)
            add(f"check {owner}: `IF {squash(schema[start:end])}` switched off", start, end, " false ")
        # Each CASE arm removed, when the CASE has two or more.
        for match in re.finditer(r"\bCASE\b", masked[region_start:region_end]):
            arms = []
            depth = 0
            nested = 0
            for token in TOKEN.finditer(masked, region_start + match.end(), region_end):
                value = token.group()
                if value == "(":
                    depth += 1
                elif value == ")":
                    depth -= 1
                elif value == "CASE" and depth == 0:
                    nested += 1
                elif value == "END" and depth == 0:
                    if nested:
                        nested -= 1
                        continue
                    arms.append(token.start())
                    break
                elif value in ("WHEN", "ELSE") and depth == 0 and not nested:
                    arms.append(token.start())
            whens = [a for a in arms[:-1] if masked.startswith("WHEN", a)]
            if len(arms) >= 3:
                for k in range(len(arms) - 1):
                    arm = squash(schema[arms[k]:arms[k + 1]])
                    if whens == [arms[k]]:
                        # A CASE keeps at least one WHEN, so its only WHEN never holds instead.
                        then = masked.index("THEN", arms[k])
                        add(f"case {owner}: arm `{arm}` never taken", arms[k] + len("WHEN"), then, " false ")
                    else:
                        add(f"case {owner}: arm `{arm}` removed", arms[k], arms[k + 1], "")
        # Each IN-list element removed.
        for match in re.finditer(r"\bIN\s*\(", masked[region_start:region_end]):
            open_index = region_start + match.end() - 1
            close_index = matching_paren(masked, open_index)
            commas = []
            depth = 0
            for i in range(open_index + 1, close_index):
                if masked[i] == "(":
                    depth += 1
                elif masked[i] == ")":
                    depth -= 1
                elif masked[i] == "," and depth == 0:
                    commas.append(i)
            bounds = [open_index] + commas + [close_index]
            if len(bounds) < 3:
                continue
            for k in range(len(bounds) - 1):
                element = squash(schema[bounds[k] + 1:bounds[k + 1]])
                cut = (bounds[k] + 1, bounds[k + 1] + 1) if k < len(bounds) - 2 else (bounds[k], bounds[k + 1])
                add(f"in-list {owner}: `{element}` removed", *cut, "")

    # Each event of a trigger removed.
    for match in re.finditer(r"CREATE (?:CONSTRAINT )?TRIGGER (\w+)\s+(?:BEFORE|AFTER)\s+"
                             r"((?:INSERT|UPDATE|DELETE|TRUNCATE)(?:\s+OR\s+(?:INSERT|UPDATE|DELETE|TRUNCATE))+)", masked):
        events = match.group(2).split(" OR ")
        for event in events:
            kept = " OR ".join(e for e in events if e != event)
            add(f"trigger {match.group(1)}: event {event} removed", match.start(2), match.end(2), kept)

    # Each enum label removed.
    for match in re.finditer(r"CREATE TYPE (\w+) AS ENUM \((.*?)\);", masked, re.S):
        open_index = match.start(2)
        labels = list(re.finditer(r"'[^']*'", schema[match.start(2):match.end(2)]))
        for k, label in enumerate(labels):
            start, end = open_index + label.start(), open_index + label.end()
            if k < len(labels) - 1:
                end = open_index + labels[k + 1].start()
            else:
                start = open_index + labels[k - 1].end()
            add(f"enum {match.group(1)} label {label.group()} removed", start, end, "", may_not_build=True)

    # Each column of a checked value type changed to the type under it. A text edit, because
    # Postgres refuses to change the type of a column that a SQL-standard function body reads.
    bases = dict(re.findall(r"CREATE DOMAIN (\w+) AS (\w+)", masked))
    for table in re.finditer(r"CREATE TABLE (\w+) \((.*?)\n\);", masked, re.S):
        for column in re.finditer(r"^    (\w+) (\w+)\b", table.group(2), re.M):
            domain = column.group(2)
            if domain in bases:
                start = table.start(2) + column.start(2)
                add(f"column {table.group(1)}.{column.group(1)} as {bases[domain]}, not {domain}",
                    start, start + len(domain), bases[domain])

    # Each function's pinned search_path removed, and pg_temp moved first, where a temporary
    # table hides a real one.
    for match in re.finditer(r"SET search_path = ([a-z_, ]+?)(?=\n| *$)", masked, re.M):
        owner = context(masked, match.start())
        schemas = [name.strip() for name in match.group(1).split(",")]
        add(f"search_path {owner}: not pinned", match.start(), match.end(), "")
        first = ", ".join(["pg_temp"] + [name for name in schemas if name != "pg_temp"])
        add(f"search_path {owner}: pg_temp first", match.start(), match.end(), f"SET search_path = {first}")

    for name, text, replacement in HAND_SCHEMA_MUTANTS:
        count = schema.count(text)
        if count != 1:
            sys.exit(f"hand mutant {name!r}: {text!r} appears {count} times, not once")
        start = schema.index(text)
        add(f"hand {name}", start, start + len(text), replacement)
    for name, edits in HAND_SCHEMA_EDITS:
        changed = schema
        for text, replacement in edits:
            count = changed.count(text)
            if count != 1:
                sys.exit(f"hand mutant {name!r}: {text!r} appears {count} times, not once")
            changed = changed.replace(text, replacement)
        mutants.append(Mutant(f"hand {name}", "text", schema=changed))
    return mutants


def sql_mutants() -> list[Mutant]:
    return [Mutant(f"privilege {name}", "sql", sql=statement) for name, statement in HAND_SQL_MUTANTS]


def roles_mutants(roles_sql: str) -> list[Mutant]:
    mutants = []
    for short, role in ROLES.items():
        match = re.search(rf"CREATE ROLE {role} LOGIN([A-Z ]*);", roles_sql)
        attributes = match.group(1).split()
        line = match.group()
        variants = [(f"+{a}", f"CREATE ROLE {role} LOGIN {' '.join(attributes + [a])};")
                    for a in ROLE_ATTRIBUTES if a not in attributes]
        variants += [(f"-{a}", f"CREATE ROLE {role} LOGIN{''.join(' ' + b for b in attributes if b != a)};")
                     for a in attributes]
        variants.append(("NOLOGIN", line.replace(" LOGIN", " NOLOGIN")))
        for label, changed in variants:
            mutants.append(Mutant(f"role {role} {label}", "roles", roles=roles_sql.replace(line, changed)))
    for name, added in HAND_ROLES_MUTANTS:
        mutants.append(Mutant(f"cluster {name}", "roles", roles=roles_sql + added))
    return mutants


# ---------------------------------------------------------------------------------------------
# Running


def run_binary(binary: str, filters: list[str], slot: Slot, migrations_dir: Path, log) -> tuple[str | None, int, bool]:
    """Runs one test binary and stops it at the first failing test. Returns that test, the number
    of tests that passed, and whether the run timed out."""
    env = dict(os.environ, HONIST_TEST_DATABASE_URL=slot.url, HONIST_DB_TEST_MIGRATIONS=str(migrations_dir),
               RUST_BACKTRACE="0")
    process = subprocess.Popen([binary, *filters, "--test-threads", str(TEST_THREADS), "--nocapture"],
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env)
    timed_out = threading.Event()

    def stop():
        timed_out.set()
        process.kill()

    timer = threading.Timer(MUTANT_TIMEOUT_SECONDS, stop)
    timer.start()
    failed = None
    passed = 0
    for line in process.stdout:
        log.write(line)
        if PASSED_LINE.search(line):
            passed += 1
        match = FAILED_LINE.search(line)
        if match and failed is None:
            failed = match.group(1)
            process.kill()
    process.wait()
    timer.cancel()
    return failed, passed, timed_out.is_set()


def runs(binaries: list[str]) -> list[tuple[str, list[str]]]:
    """The catalog tests of tests/db/schema.rs first, because they are quick and catch many
    mutants, and then the rest. Unit tests run before either."""
    out = []
    for binary in binaries:
        if Path(binary).name.startswith("db") or binary.endswith("-db"):
            out += [(binary, [SCHEMA_TESTS]), (binary, ["--skip", SCHEMA_TESTS])]
        else:
            out.append((binary, []))
    return out


def first_panic(log_text: str, test: str) -> str:
    match = re.search(rf"thread '{re.escape(test)}'.*?panicked at (\S+):\n(.*)", log_text)
    return f"{match.group(1)} {match.group(2).strip()[:200]}" if match else ""


def run_mutant(index: int, mutant: Mutant, slots: "queue.Queue[Slot]", binaries: dict[str, str],
               roles_sql: str) -> Mutant:
    slot = slots.get()
    directory = WORK / "migrations" / f"{index:04d}"
    try:
        slot.reset(mutant.roles or roles_sql)
        shutil.rmtree(directory, ignore_errors=True)
        shutil.copytree(CRATE / "migrations", directory)
        if mutant.schema is not None:
            (directory / SCHEMA_FILE).write_text(mutant.schema)
        if mutant.sql is not None:
            (directory / MUTANT_MIGRATION).write_text(mutant.sql + ";\n")
        error = slot.probe(directory) if mutant.schema is not None or mutant.sql is not None else None
        if error and mutant.may_cascade:
            mutant.sql += " CASCADE"
            (directory / MUTANT_MIGRATION).write_text(mutant.sql + ";\n")
            cascade_error = slot.probe(directory)
            if cascade_error is None:
                mutant.name += " (cascade)"
                error = None
        if error:
            held = re.search(r'column "(\w+)" is in a primary key', error)
            if held:
                mutant.status = "kept by primary key"
                mutant.detail = "Postgres keeps a primary key column NOT NULL while the key stands"
            elif mutant.may_not_build:
                mutant.status = "caught"
                mutant.caught_by = "every test: the migration fails"
                mutant.detail = error.splitlines()[0]
            else:
                mutant.status = "does not apply"
                mutant.detail = error.splitlines()[0]
            return mutant
        to_run = mutant.binaries or [binaries["db"]]
        with open(LOG_DIR / f"{index:04d}.log", "w") as log:
            log.write(f"-- {mutant.name}\n-- {mutant.sql or ''}\n")
            for binary, filters in runs(to_run):
                failed, passed, timed_out = run_binary(binary, filters, slot, directory, log)
                mutant.passed += passed
                if failed or timed_out:
                    break
        log_text = (LOG_DIR / f"{index:04d}.log").read_text()
        if timed_out:
            mutant.status = "timed out"
            mutant.detail = f"no test ended within {MUTANT_TIMEOUT_SECONDS} s"
        elif failed:
            panic = first_panic(log_text, failed)
            mutant.status = "infra error" if INFRA_ERROR.search(panic) else "caught"
            mutant.caught_by = failed
            mutant.detail = panic
        else:
            mutant.status = "NOT CAUGHT"
        return mutant
    except Exception as error:  # A crash of the harness itself must show, not hide a mutant.
        mutant.status = "harness error"
        mutant.detail = str(error)[:300]
        return mutant
    finally:
        shutil.rmtree(directory, ignore_errors=True)
        slots.put(slot)


def check_tools():
    for tool in ["initdb", "pg_ctl", "psql"]:
        if shutil.which(tool) is None:
            sys.exit(f"{tool} is not on PATH; check-db-mutants needs PostgreSQL {PG_MAJOR}")
    version = run(["pg_ctl", "--version"])
    if f"PostgreSQL) {PG_MAJOR}." not in version:
        sys.exit(f"check-db-mutants needs PostgreSQL {PG_MAJOR}, and pg_ctl on PATH is: {version}")


def main():
    started = time.monotonic()
    check_tools()
    shutil.rmtree(LOG_DIR, ignore_errors=True)
    shutil.rmtree(WORK / "migrations", ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    roles_sql = (CRATE / "roles.sql").read_text()
    schema = (CRATE / "migrations" / SCHEMA_FILE).read_text()

    print("building the test binaries")
    binaries = test_binaries(REPO)
    rust = []
    copy_binaries = build_rust_mutants(rust)

    # A socket path holds about 100 bytes, so the sockets go in a short directory of TMPDIR.
    socket_root = tempfile.mkdtemp(prefix="hdbm")
    slots = [Slot(i, socket_root) for i in range(SLOTS)]
    try:
        with concurrent.futures.ThreadPoolExecutor(SLOTS) as pool:
            list(pool.map(Slot.start, slots))
        free: "queue.Queue[Slot]" = queue.Queue()
        for slot in slots:
            free.put(slot)

        baselines = [Mutant("baseline", "baseline"), Mutant("baseline of the workspace copy", "baseline",
                                                            binaries=[copy_binaries["lib"], copy_binaries["db"]])]
        for index, baseline in enumerate(baselines):
            run_mutant(9000 + index, baseline, free, binaries, roles_sql)
            if baseline.status != "NOT CAUGHT" or baseline.passed == 0:
                sys.exit(f"{baseline.name} does not pass: {baseline.status} {baseline.caught_by} {baseline.detail}")
            print(f"{baseline.name}: {baseline.passed} tests pass")

        mutants = (catalog_mutants(slots[0], roles_sql) + text_mutants(schema) + sql_mutants()
                   + roles_mutants(roles_sql) + rust)
        if sys.argv[1:]:
            mutants = [m for m in mutants if any(word in m.name for word in sys.argv[1:])]
        names = [m.name for m in mutants]
        duplicates = sorted({n for n in names if names.count(n) > 1})
        if duplicates:
            sys.exit(f"mutant names repeat: {duplicates}")
        print(f"{len(mutants)} mutants on {SLOTS} slots of {TEST_THREADS} test threads")
        done = 0
        with concurrent.futures.ThreadPoolExecutor(SLOTS) as pool:
            futures = [pool.submit(run_mutant, i, m, free, binaries, roles_sql) for i, m in enumerate(mutants)]
            for future in concurrent.futures.as_completed(futures):
                done += 1
                if done % 50 == 0:
                    print(f"  {done}/{len(mutants)} mutants run")
                future.result()
    finally:
        for slot in slots:
            slot.stop()
        shutil.rmtree(socket_root, ignore_errors=True)
        shutil.rmtree(WORK / "migrations", ignore_errors=True)

    report(mutants, started)


def report(mutants: list[Mutant], started: float):
    caught = {m.name for m in mutants if m.status == "caught"}
    for m in mutants:
        if m.status == "kept by primary key":
            # The NOT NULL falls with its table's primary key, whose own mutant stands for it.
            keys = [n for n in caught if n.split(" (")[0].endswith("_pkey")
                    and m.name.startswith(n.split(" (")[0].removesuffix("pkey"))]
            m.status = "caught" if keys else "NOT CAUGHT"
            m.caught_by = f"with {keys[0]}" if keys else ""
        if m.name in EQUIVALENT:
            m.status = "equivalent" if m.status == "NOT CAUGHT" else f"equivalent but {m.status}"
            m.detail = EQUIVALENT[m.name]

    lines = [f"{'status':<22} {'kind':<8} mutant  <-  first failing test: where it failed"]
    order = {"rust": 0, "roles": 1, "sql": 2, "catalog": 3, "text": 4}
    for m in sorted(mutants, key=lambda m: (order[m.kind], m.name)):
        lines.append(f"{m.status:<22} {m.kind:<8} {m.name}  <-  {m.caught_by}: {m.detail}")
    stale = [] if sys.argv[1:] else sorted(set(EQUIVALENT) - {m.name for m in mutants})
    bad = [m for m in mutants if m.status not in ("caught", "equivalent")]
    counts = {}
    for m in mutants:
        counts[m.status] = counts.get(m.status, 0) + 1
    lines.append("")
    lines.append(f"mutants: {len(mutants)}; " + ", ".join(f"{k}: {v}" for k, v in sorted(counts.items())))
    lines.append(f"listed as equivalent but absent: {stale or 'none'}")
    lines.append(f"required and not caught: {[m.name for m in bad] or 'none'}")
    lines.append(f"took {time.monotonic() - started:.0f} s")
    text = "\n".join(lines)
    (WORK / "results.txt").write_text(text + "\n")
    print(text)
    sys.exit(1 if bad or stale else 0)


if __name__ == "__main__":
    main()
