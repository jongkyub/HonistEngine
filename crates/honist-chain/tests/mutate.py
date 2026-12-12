#!/usr/bin/env python3
"""Shows that the honist-chain tests fail for a wrong chain reader, one wrong version at a time.

A wrong version is the source of crates/honist-chain/src with a change that would cost money or
safety: block facts compared on fewer fields, a block stored while the providers disagree or past
such a block, the tip's block not read again, a walk-back past the finalized block, too few or
too many fingerprints deleted, a recovery split into two transactions, a write through another
connection than the one holding the chain's lock, a transaction-level lock, one lock key for two
chains, a contract or token row left out of the log request, logs read for the wrong blocks or
by block number, a log answer for another block accepted, a reader that stops advancing without
an alert, a recovery that stores more than one poll range, a read that waits for a lock without
a bound, a provider URL in a text, a head that is not a hex string taken as a number, a payment
that pays without its transfer, a transfer that counts for two payments or matches on fewer
fields, a dropped payment that still pays, a reversal while another payment matches, an order
change that commits apart from its block, a message without its status change, a late payment
without an alert, a database step without its time bound, a block stored after a contract or
token row was added during its poll, a held or second payment sent again when its block comes
back, a check of every poll that never reaches a record, a payment record that cannot be read once
its block's fingerprint is pruned, a start that waits on a stalled connection, and more.
WRONG_VERSIONS below lists them. `just check-chain-mutants` runs this script.

Work folder. The script copies the workspace's Cargo files, crates/, test-vectors/, contracts/src,
contracts/test/utils, and contracts/foundry.toml into target/chain-mutants/workspace, with fresh
modification times, links contracts/dependencies there, and builds there with a target folder of
its own, so it never edits the repository's own files and never touches the repository's build.

One wrong version. The script checks that every file the wrong version edits has the sha256 of
the repository's file, applies the wrong version's text edits (each old text must occur exactly
once), builds the crate's unit test binary and the chain test binary, writes the original bytes
back, and checks the sha256 again. A wrong version that does not build stops the script: it must
be a reader that runs. Then both test binaries run, and the wrong version is caught when at least
one named test fails.

Before the first wrong version, the unchanged copy must build and pass every test.

The tests need the throwaway Postgres of `just db-up` (HONIST_TEST_DATABASE_URL, which the
justfile exports) and anvil (Foundry 1.10.1) on PATH. Each test makes a database and an anvil of
its own, so test runs of two wrong versions overlap.

Each test binary runs in a process group of its own. A binary that runs longer than
RUN_TIMEOUT_SECONDS has its group ended, and its wrong version counts as timed out, never as
caught. An interrupt (Ctrl-C) ends the group of every test binary that runs at that moment, starts
no other, and stops the script at once.

Usage: python3 -I crates/honist-chain/tests/mutate.py [WORD...]
With words, it runs only the wrong versions whose name holds one of them.
Logs and results.txt go to target/chain-mutants. Exit status 0 only when every wrong version is
caught and every file is restored.
"""

import concurrent.futures
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

sys.stdout.reconfigure(line_buffering=True)

REPO = Path(__file__).resolve().parents[3]
WORK = REPO / "target" / "chain-mutants"
COPY = WORK / "workspace"
TARGET = WORK / "cargo-target"
BIN_DIR = WORK / "bin"
LOG_DIR = WORK / "logs"
CRATE = "crates/honist-chain"
DATABASE_URL_VAR = "HONIST_TEST_DATABASE_URL"

# Test runs that overlap. Each run makes about two dozen databases of a few connections each, and
# the throwaway Postgres takes 400 connections.
RUNNERS = 2
# The slowest test waits for DATABASE_STEP_TIMEOUT, and a whole run takes about 30 seconds.
RUN_TIMEOUT_SECONDS = 300
# The test binaries: the crate's unit tests and the chain tests, as cargo names their targets.
TEST_TARGETS = ("honist_chain", "chain")
INFRA_RETRIES = 2

FAILED_LINE = re.compile(r"^test (\S+) \.\.\. FAILED", re.M)
PASSED_LINE = re.compile(r"^test \S+ \.\.\. ok", re.M)
# A failure caused by the test machine rather than by the wrong version.
INFRA_ERROR = re.compile(r"too many clients|PoolTimedOut|Connection refused \(os error|start anvil")


@dataclass
class Wrong:
    name: str
    file: str
    edits: list[tuple[str, str]]
    status: str = ""
    caught_by: list[str] = field(default_factory=list)
    seconds: float = 0.0


def wrong(name: str, file: str, *edits: tuple[str, str]) -> Wrong:
    return Wrong(name, f"{CRATE}/src/{file}", list(edits))


TO_LINE = ("        let to = head.min(from.saturating_add(MAX_BLOCKS_PER_POLL - 1));\n"
           "        let Some(views) = self.both(|p| p.blocks(from, to, contracts)).await else {\n")
CHAIN_LOG_TAIL = "        transaction_hash,\n        log_index,\n    })"
LOG_CHECK = ("    if block_hash != block.hash\n        || number != block.number\n        || log.removed\n"
             "        || !addresses.contains(&address)\n    {")
LOG_ERROR = "                    blocks.truncate(position);\n                    return Ok(());\n"
STALL_CHECK = "        if progress.stored == 0 && (far_behind || below_tip) {"
BELOW_TIP = "        let below_tip = tip.is_some_and(|tip| ahead < tip.number);"
BLOOM_READS = ".filter(|&position| contracts.may_hold_checkout_log(&blocks[position].logs_bloom))"
FINALIZED_READ = ("        let Some(finalized) = self.both(Provider::finalized).await else {\n"
                  "            return Ok(Progress::NONE);\n        };")
TIP_CONFLICT = ("        let Some(first_hash) = agreed.first().map(|block| block.hash) else {\n"
                "            return Ok(Progress::NONE);\n        };")
LINK_CHECK = ("        if parent.is_some_and(|hash| hash != block.parent_hash) {\n            break;\n        }\n"
              "        parent = Some(block.hash);")
CONTRACT_STEP = ("        let Some(contracts) = self\n            .step(Waited::ContractRows, async |conn| {\n"
                 "                store::contracts(conn, chain).await\n            })\n")
POLL_CONTRACTS = (f"{CONTRACT_STEP}            .await?\n        else {{\n            return Ok(Polled::Idle);\n"
                  "        };")
STORE_EACH = ("        for block in &blocks {\n"
              "            self.write(None, std::slice::from_ref(block), contracts, block.number)\n"
              "                .await?;\n        }")
SPLIT_HASHES = ("            let stored = self\n                .step(Waited::StoredBlocks, async |conn| {\n"
                "                    store::hashes(conn, chain, low, high).await\n                })\n"
                "                .await?;")
LOWEST_STEP = ("        let lowest = self\n            .step(Waited::StoredBlocks, async |conn| {\n"
               "                store::lowest(conn, chain).await\n            })\n            .await?\n")
CHECK_STEP = "            .await?;\n        self.checked = next;"
LOG_ADDRESSES = "        self.checkout_addresses()\n            .chain(self.tokens.iter().copied())\n            .collect()"
SESSION_LOCK_TIMEOUT = '.bind(format!("{}ms", LOCK_TIMEOUT.as_millis()))'
SESSION_CHECK_INTERVAL = '.bind(format!(\n        "{}ms",\n        CLIENT_CONNECTION_CHECK_INTERVAL.as_millis()\n    ))'
BEGIN_WRITE = '    sqlx::Connection::begin_with(conn, "BEGIN ISOLATION LEVEL READ COMMITTED").await\n}'
DELETE_FROM = '"DELETE FROM block_fingerprints WHERE chain_id = $1 AND number >= $2"'
TRANSFER_MATCH = ("                    moved.from == payment.payer\n                        && moved.to == payment.receiver\n"
                  "                        && moved.value == payment.amount\n")
WRITE_UPDATE = ("    let Some(sequence) = store::update_order(tx, order, change).await? else {\n"
                "        return Ok(false);\n    };\n")
WRITE_HISTORY = "    store::insert_history(tx, order, sequence, change, cause).await?;\n"
UNAPPLIED = "r.dropped_at IS NULL AND r.applied_at IS NULL"
EARLIEST = ("WHERE r.checkout_contract_id = $1 AND r.terms_digest = $2 AND r.dropped_at IS NULL \\\n"
            "             AND r.transfer_log_index IS NOT NULL")
MOVE_CHANGE = ("                        pointer: Pointer::Set {\n                            record: other.id,\n"
               "                            payer: other.payer,\n                        },\n"
               "                        message: None,\n")
BODY_CALL = "body(order, change.status, sequence, data, jiff::Timestamp::now())"
APPLY_COMMIT = ("                orders::apply_records(&mut tx, chain, &pending, &mut alerts).await?;\n"
                "                tx.commit().await?;\n                Ok(Written::Committed(alerts))")
ROW_COMPARE = "if !rows.is_some_and(|rows| rows.same_rows(contracts)) {\n"
ROW_CHECK = ("                let rows = store::contracts(&mut tx, chain).await?;\n"
             f"                {ROW_COMPARE}"
             "                    tx.rollback().await?;\n                    return Ok(Written::RowsChanged);\n"
             "                }\n")
BLOCKS_READ = "        let Some(views) = self.both(|p| p.blocks(from, to, contracts)).await else {\n"
SAME_ROWS = "        self.checkouts == other.checkouts && self.tokens == other.tokens\n"
RECORDED_EVENT = "AND event = $3::order_history_event)"


def unbounded(signature: str) -> tuple[str, str]:
    """The edit that takes the provider call whose signature ends in `signature` out of its time
    bound."""
    return (f"{signature}\n        self.bounded(async {{", f"{signature}\n        (async {{")


def lock_wait_stops(indent: str) -> str:
    """The end of a step call, at `indent`, that turns a statement that waited too long for a lock
    into an error that stops the reader, in place of an alert that ends the poll."""
    return (f"{indent}.await\n{indent}.map_err(|stop| match stop {{\n"
            f"{indent}    Stop::Waited(_) => Stop::Error(ReaderError::Closed {{ chain: chain.get() }}),\n"
            f"{indent}    Stop::RowsChanged => Stop::RowsChanged,\n"
            f"{indent}    Stop::Error(error) => Stop::Error(error),\n{indent}}})?")

WRONG_VERSIONS = [
    # Two providers agree on a block exactly when their block facts are equal.
    wrong("agreement compares block hashes only", "facts.rs",
          ("if ours != theirs {", "if ours.hash != theirs.hash {")),
    wrong("agreement ignores the logs", "facts.rs",
          ("if ours != theirs {",
           "if (ours.number, ours.hash, ours.parent_hash, ours.time)\n"
           "            != (theirs.number, theirs.hash, theirs.parent_hash, theirs.time)\n        {")),
    wrong("agreement ignores the block time", "facts.rs",
          ("if ours != theirs {",
           "if (ours.number, ours.hash, ours.parent_hash, &ours.logs)\n"
           "            != (theirs.number, theirs.hash, theirs.parent_hash, &theirs.logs)\n        {")),
    wrong("agreement ignores the parent hash", "facts.rs",
          ("if ours != theirs {",
           "if (ours.number, ours.hash, ours.time, &ours.logs)\n"
           "            != (theirs.number, theirs.hash, theirs.time, &theirs.logs)\n        {")),
    wrong("a disagreeing block is stored", "facts.rs",
          ("            return (agreed, Some(conflict));",
           "            agreed.push(ours);\n            return (agreed, Some(conflict));")),
    wrong("agreement ignores the logs bloom", "facts.rs",
          ("if ours != theirs {",
           "if (BlockFacts { logs_bloom: Bloom::ZERO, ..ours.clone() })\n"
           "            != (BlockFacts { logs_bloom: Bloom::ZERO, ..theirs.clone() })\n        {")),
    wrong("a disagreeing block and every block after it are stored", "facts.rs",
          ("    let mut agreed = Vec::with_capacity(primary.len().min(secondary.len()));",
           "    let mut agreed = Vec::with_capacity(primary.len().min(secondary.len()));\n"
           "    let mut first = None;"),
          ("            return (agreed, Some(conflict));",
           "            first.get_or_insert(conflict);\n            agreed.push(ours);\n            continue;"),
          ("    (agreed, None)\n}", "    (agreed, first)\n}")),
    # Each field of the block facts comes from the provider's answer.
    wrong("log data left out of the block facts", "provider.rs",
          ("data: log.inner.data.data,", "data: Default::default(),")),
    wrong("log topics left out of the block facts", "provider.rs",
          ("topics: log.inner.data.topics().to_vec(),", "topics: Vec::new(),")),
    wrong("log address left out of the block facts", "provider.rs",
          ("Ok(ChainLog {\n        address,\n", "Ok(ChainLog {\n        address: Address::ZERO,\n")),
    wrong("log index left out of the block facts", "provider.rs",
          (CHAIN_LOG_TAIL, "        transaction_hash,\n        log_index: 0,\n    })")),
    wrong("transaction hash left out of the block facts", "provider.rs",
          (CHAIN_LOG_TAIL, "        transaction_hash: B256::ZERO,\n        log_index,\n    })")),
    wrong("block time left out of the block facts", "provider.rs",
          ("time: header.timestamp.0,", "time: 0,")),
    # Which blocks' logs are read, and how.
    wrong("the bloom test left out so no block's logs are read", "provider.rs",
          (BLOOM_READS, ".filter(|_| false)")),
    wrong("the bloom test left out so every block's logs are read", "provider.rs",
          (BLOOM_READS, ".filter(|_| true)")),
    wrong("the bloom of every block taken as empty", "provider.rs",
          ("logs_bloom: header.logs_bloom,", "logs_bloom: Bloom::ZERO,")),
    wrong("the bloom test also on the token addresses", "store.rs",
          ("        self.checkout_addresses()\n            .any(",
           "        self.checkout_addresses()\n            .chain(self.tokens.iter().copied())\n            .any(")),
    wrong("a log request by number in place of the hash", "provider.rs",
          (".at_block_hash(blocks[position].hash)",
           ".from_block(blocks[position].number)\n                    .to_block(blocks[position].number)")),
    wrong("an error on the log request taken as an empty list", "provider.rs",
          (LOG_ERROR, "                    Vec::new()\n")),
    wrong("an error on the log request fails the provider", "provider.rs",
          ("Err(error) if error.is_error_resp() => {", "Err(error) if false && error.is_error_resp() => {")),
    wrong("logs left in the provider's order", "provider.rs",
          ("            chain_logs.sort_by_key(|log| log.log_index);\n", "")),
    wrong("a log of another block hash is accepted", "provider.rs",
          (LOG_CHECK, LOG_CHECK.replace("block_hash != block.hash\n        || ", ""))),
    wrong("a log of another block number is accepted", "provider.rs",
          (LOG_CHECK, LOG_CHECK.replace("        || number != block.number\n", ""))),
    wrong("a removed log is accepted", "provider.rs",
          (LOG_CHECK, LOG_CHECK.replace("        || log.removed\n", ""))),
    wrong("a log of an address not asked for is accepted", "provider.rs",
          (LOG_CHECK, LOG_CHECK.replace("        || !addresses.contains(&address)\n", ""))),
    wrong("equal endpoints accepted", "provider.rs",
          ("if primary == secondary {", "if false && primary == secondary {")),
    wrong("provider calls without a time bound", "provider.rs",
          ("tokio::time::timeout(PROVIDER_CALL_TIMEOUT, call)",
           "tokio::time::timeout(PROVIDER_CALL_TIMEOUT * 100, call)")),
    wrong("the finalized call without a time bound", "provider.rs",
          unbounded("    pub async fn finalized(&self) -> Result<u64, ProviderError> {")),
    wrong("the walk-back's hash read without a time bound", "provider.rs",
          unbounded("    pub async fn hashes(&self, from: u64, to: u64) -> Result<Vec<Option<B256>>, ProviderError> {")),
    wrong("the block read without a time bound", "provider.rs",
          unbounded("    ) -> Result<Vec<BlockFacts>, ProviderError> {")),
    # Every answer is checked against the request.
    wrong("a header's number is not checked against the number asked for", "provider.rs",
          ("    if header.number.0 != number {", "    if false && header.number.0 != number {")),
    wrong("a quantity parsed as leniently as alloy's U64", "provider.rs",
          ("        let text = String::deserialize(deserializer)?;\n",
           "        let text = format!(\"0x{:x}\", alloy_primitives::U64::deserialize(deserializer)?);\n")),
    # No text holds a part of a provider URL.
    wrong("provider errors keep the URL", "provider.rs",
          ("            .unwrap_or(Err(ProviderError::TimedOut))\n            .map_err(|error| error.redacted(&self.url))",
           "            .unwrap_or(Err(ProviderError::TimedOut))")),
    wrong("the Debug output of the endpoints shows the URLs", "provider.rs",
          ("        f.debug_struct(\"Endpoints\").finish_non_exhaustive()",
           "        f.debug_struct(\"Endpoints\")\n            .field(\"primary\", &self.primary)\n"
           "            .field(\"secondary\", &self.secondary)\n            .finish()")),
    wrong("the query of a provider URL is left in the text", "provider.rs",
          ("        parts.extend(url.query().map(str::to_owned));\n", ""),
          ("                .flat_map(|query| query.split(['&', '=']))", "                .flat_map(|_| [\"\"])"),
          ("                .flat_map(|(name, value)| [name.into_owned(), value.into_owned()]),",
           "                .flat_map(|_| [String::new()]),")),
    # One reader per chain.
    wrong("the lock is taken on a connection the writes do not use", "reader.rs",
          ("                .bind(key)\n                .fetch_one(conn)",
           "                .bind(key)\n                .fetch_one(&mut **Box::leak(Box::new(pool.detach().await?)))")),
    wrong("a transaction-level lock", "reader.rs",
          ("pg_try_advisory_lock($1)", "pg_try_advisory_xact_lock($1)")),
    wrong("one lock key for two chains", "reader.rs", (".bind(key)", ".bind(key >> 32)")),
    wrong("a provider's chain id is not checked", "reader.rs",
          ("if reported != chain.get() {", "if false && reported != chain.get() {")),
    # Reading forward.
    wrong("the head is taken from the provider further ahead", "reader.rs",
          ("let head = heads.primary.min(heads.secondary);", "let head = heads.primary.max(heads.secondary);")),
    wrong("the tip's block is not read again", "reader.rs",
          ("Some(tip) => tip.number.min(head),", "Some(tip) => (tip.number + 1).min(head),")),
    wrong("the tip's hash is not compared", "reader.rs",
          ("Some(hash) if hash == first_hash => {", "Some(_) if true => {")),
    wrong("a reorg to a shorter chain counts as lag", "reader.rs",
          ("Some(tip) => tip.number.min(head),", "Some(tip) => tip.number,")),
    wrong("no limit of blocks per poll", "reader.rs",
          (TO_LINE, TO_LINE.replace("head.min(from.saturating_add(MAX_BLOCKS_PER_POLL - 1))", "head"))),
    wrong("a block naming another parent than the tip starts no walk-back", "reader.rs",
          ("return self.recover(tip.number + 1, head, tip, contracts).await;", "return Ok(Progress::NONE);")),
    wrong("a disagreement on the stored tip's own block starts a recovery", "reader.rs",
          (TIP_CONFLICT, TIP_CONFLICT.replace("return Ok(Progress::NONE);",
                                              "return self.recover(from, head, tip, contracts).await;"))),
    wrong("no parent check between the blocks of one answer", "reader.rs",
          (LINK_CHECK, LINK_CHECK.replace("parent = Some(block.hash);", "parent = None;"))),
    wrong("two blocks in one transaction", "reader.rs",
          (STORE_EACH, "        for pair in blocks.chunks(2) {\n"
                       "            self.write(None, pair, contracts, pair[0].number).await?;\n        }")),
    wrong("the contract rows are read once and kept", "reader.rs",
          ("    checked: CheckPosition,\n}", "    checked: CheckPosition,\n    contracts: Option<Contracts>,\n}"),
          ("            checked: CHECK_START,\n        })",
           "            checked: CHECK_START,\n            contracts: None,\n        })"),
          (POLL_CONTRACTS,
           "        if self.contracts.is_none() {\n"
           "            self.contracts = self\n                .step(Waited::ContractRows, async |conn| {\n"
           "                    store::contracts(conn, chain).await\n                })\n"
           "                .await?;\n        }\n"
           "        let Some(contracts) = self.contracts.clone() else {\n"
           "            return Ok(Polled::Idle);\n        };")),
    wrong("a failed provider raises no alert", "reader.rs",
          ("if let Some(error) = failed {", "if let Some(error) = failed.filter(|_| false) {")),
    wrong("a disagreement alert for every read of the block", "reader.rs",
          ("        if self.disagreed.contains(&number) {", "        if false && self.disagreed.contains(&number) {")),
    wrong("a disagreement alert once per reader, not per poll", "reader.rs",
          ("        self.disagreed.clear();\n        match self.poll_once().await {",
           "        match self.poll_once().await {")),
    # A reader that stops advancing says so.
    wrong("the stall alert is never raised", "reader.rs",
          (STALL_CHECK, STALL_CHECK.replace("if progress.stored == 0", "if false && progress.stored == 0"))),
    wrong("the stall alert is raised at a gap of one poll range", "reader.rs",
          ("next.saturating_add(MAX_BLOCKS_PER_POLL);", "next.saturating_add(MAX_BLOCKS_PER_POLL - 1);")),
    wrong("the stall alert measures from the provider further behind", "reader.rs",
          ("let ahead = heads.primary.max(heads.secondary);", "let ahead = heads.primary.min(heads.secondary);")),
    wrong("the stall alert is raised while blocks are stored", "reader.rs",
          (STALL_CHECK, STALL_CHECK.replace("progress.stored == 0 && ", ""))),
    wrong("both providers below the stored tip raise no stall alert", "reader.rs",
          (BELOW_TIP, "        let below_tip = tip.is_some_and(|_| false);")),
    wrong("a head at the stored tip counts as below it", "reader.rs",
          (BELOW_TIP, BELOW_TIP.replace("ahead < tip.number", "ahead <= tip.number"))),
    # Walking back.
    wrong("finalized is taken from the provider further ahead", "reader.rs",
          ("finalized.primary.min(finalized.secondary)", "finalized.primary.max(finalized.secondary)")),
    wrong("finalized is taken from the primary alone", "reader.rs",
          ("finalized.primary.min(finalized.secondary)", "finalized.primary")),
    wrong("the walk-back goes below the finalized block", "reader.rs",
          ("let floor = lowest.max(finalized.saturating_add(1));", "let floor = lowest;")),
    wrong("the walk-back takes the finalized block as a split point", "reader.rs",
          ("let floor = lowest.max(finalized.saturating_add(1));", "let floor = lowest.max(finalized);")),
    wrong("no split point replaces the whole stored chain even at the finalized block", "reader.rs",
          ("Walk::NotFound if lowest > finalized => (lowest, None),", "Walk::NotFound => (lowest, None),")),
    wrong("the walk-back trusts the primary alone", "reader.rs",
          ("if primary != secondary {", "if false && primary != secondary {")),
    wrong("a failed finalized call counts as finalized block 0", "reader.rs",
          (FINALIZED_READ, "        let finalized = self\n            .both(Provider::finalized)\n"
                           "            .await\n            .unwrap_or(Pair { primary: 0, secondary: 0 });")),
    wrong("no parent check between the split point and the recovery", "reader.rs",
          ("Walk::Split(split) => (split.number + 1, Some(split.hash)),", "Walk::Split(split) => (split.number + 1, None),")),
    wrong("the recovery stores the primary's blocks", "reader.rs",
          ("let new_chain = linked(self.agreed(views), parent);", "let new_chain = linked(views.primary, parent);")),
    wrong("a recovery reads to the head without a bound", "reader.rs",
          ("let to = head.min(start.saturating_add(MAX_BLOCKS_PER_POLL - 1));", "let to = head;")),
    wrong("the recovery commits its delete alone", "reader.rs",
          ("store::delete_from(&mut tx, chain, from).await?;",
           "store::delete_from(&mut tx, chain, from).await?;\n"
           "                    tx.commit().await?;\n"
           "                    tx = store::begin_write(conn).await?;")),
    # A statement that waits for a lock ends the poll with an alert.
    wrong("a statement that waits for a lock ends the reader", "reader.rs",
          ("            if store::is_lock_wait(&error) {", "            if false && store::is_lock_wait(&error) {")),
    wrong("a read of the contract rows that waits for a lock ends the reader", "reader.rs",
          (POLL_CONTRACTS, POLL_CONTRACTS.replace("            .await?\n", lock_wait_stops("            ") + "\n"))),
    wrong("the reader's session has no lock_timeout", "store.rs",
          (SESSION_LOCK_TIMEOUT, '.bind("0".to_owned())')),
    # The database statements.
    wrong("retired contract rows left out of the log request", "store.rs",
          ("FROM checkout_contracts WHERE chain_id = $1 \\\n",
           "FROM checkout_contracts WHERE chain_id = $1 AND retired_at IS NULL \\\n")),
    wrong("other chains' contract rows in the log request", "store.rs",
          ("FROM checkout_contracts WHERE chain_id = $1 \\\n", "FROM checkout_contracts WHERE chain_id = $1 OR true \\\n")),
    wrong("the log request names at most 1000 rows", "store.rs",
          (LOG_ADDRESSES, LOG_ADDRESSES.replace(".collect()", ".take(1000)\n            .collect()"))),
    wrong("token addresses left out of the log request", "store.rs",
          (LOG_ADDRESSES, "        self.checkout_addresses().collect()")),
    wrong("checkout contract addresses left out of the log request", "store.rs",
          (LOG_ADDRESSES, "        self.tokens.clone()")),
    wrong("other chains' token rows in the log request", "store.rs",
          ("SELECT address FROM tokens WHERE chain_id = $1 ORDER BY id\"",
           "SELECT address FROM tokens WHERE chain_id = $1 OR true ORDER BY id\"")),
    wrong("the recovery deletes too few fingerprints", "store.rs",
          (DELETE_FROM, DELETE_FROM.replace("number >= $2", "number > $2"))),
    wrong("the recovery deletes too many fingerprints", "store.rs",
          (DELETE_FROM, DELETE_FROM.replace("number >= $2", "number >= $2 - 1"))),
    wrong("lock_timeout set in each write transaction only", "store.rs",
          ("set_config('lock_timeout', $1, false)", "set_config('lock_timeout', $1, true)"),
          (BEGIN_WRITE,
           "    let mut tx =\n"
           "        sqlx::Connection::begin_with(conn, \"BEGIN ISOLATION LEVEL READ COMMITTED\").await?;\n"
           "    sqlx::query(\"SELECT set_config('lock_timeout', $1, true)\")\n"
           "        .bind(format!(\"{}ms\", LOCK_TIMEOUT.as_millis()))\n"
           "        .execute(&mut *tx)\n        .await?;\n    Ok(tx)\n}")),
    # Carried over from the chain reader's own check, which found these wrong versions passing.
    wrong("X25 the whole stored chain is replaced when its lowest block is the finalized block", "reader.rs",
          ("Walk::NotFound if lowest > finalized => (lowest, None),",
           "Walk::NotFound if lowest >= finalized => (lowest, None),")),
    wrong("X27 a finalized call answered with null counts as finalized block 0", "provider.rs",
          ("            let header =\n"
           "                header.ok_or_else(|| ProviderError::BadAnswer(\"no finalized block\".to_owned()))?;\n"
           "            Ok(header.number.0)",
           "            Ok(header.map(|h| h.number.0).unwrap_or(0))")),
    wrong("X36 a poll that stored part of its range reports Behind", "reader.rs",
          ("if full && to < head {", "if to < head {")),
    wrong("X43 a lock wait on the walk-back's read of the stored hashes ends the reader", "reader.rs",
          (SPLIT_HASHES, SPLIT_HASHES.replace("                .await?;", lock_wait_stops("                ") + ";"))),
    wrong("X44 a lock wait on the read of the lowest stored block ends the reader", "reader.rs",
          (LOWEST_STEP, LOWEST_STEP.replace("            .await?\n", lock_wait_stops("            ") + "\n"))),
    wrong("X48 the lock timeout is 30 seconds", "lib.rs",
          ("pub const LOCK_TIMEOUT: Duration = Duration::from_secs(1);",
           "pub const LOCK_TIMEOUT: Duration = Duration::from_secs(30);")),
    wrong("X49 the provider call bound is 20 seconds", "lib.rs",
          ("pub const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(2);",
           "pub const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(20);")),
    wrong("X63 the walk-back accepts a header of another number", "provider.rs",
          ("                    header\n                        .map(|h| checked(number, h))\n"
           "                        .transpose()?\n                        .map(|h| h.hash),",
           "                    header.map(|h| h.hash),")),
    wrong("X66 a log without its index is skipped", "provider.rs",
          ("            let mut chain_logs = logs\n                .into_iter()\n",
           "            let mut chain_logs = logs\n                .into_iter()\n"
           "                .filter(|log| log.log_index.is_some())\n")),
    # A payment record comes from an OrderPaid log, with the token transfer that pays it.
    wrong("a Retired log raises the unreadable log alert", "payments.rs",
          ("        if log.topics.first() == Some(&RETIRED_TOPIC0) {\n            continue;\n        }\n", "")),
    wrong("an OrderPaid log of amount 0 makes a record", "payments.rs",
          ("                if payment.amount == U256::ZERO {", "                if false && payment.amount == U256::ZERO {")),
    wrong("an unreadable checkout log raises no alert", "orders.rs",
          ("    alerts.extend(unreadable);\n", "    drop(unreadable);\n")),
    wrong("one transfer counts for two payments", "payments.rs",
          ("                && !taken\n                    .iter()\n"
           "                    .any(|record| record.transfer == Some(log.log_index))\n", "")),
    wrong("a transfer of at least the amount matches", "payments.rs",
          (TRANSFER_MATCH, TRANSFER_MATCH.replace("moved.value == payment.amount", "moved.value >= payment.amount"))),
    wrong("a transfer of at most the amount matches", "payments.rs",
          (TRANSFER_MATCH, TRANSFER_MATCH.replace("moved.value == payment.amount", "moved.value <= payment.amount"))),
    wrong("a transfer from another payer matches", "payments.rs",
          (TRANSFER_MATCH, TRANSFER_MATCH.replace("moved.from == payment.payer\n                        && ", ""))),
    wrong("a transfer to another receiver matches", "payments.rs",
          (TRANSFER_MATCH, TRANSFER_MATCH.replace("                        && moved.to == payment.receiver\n", ""))),
    wrong("a transfer of another token matches", "payments.rs",
          ("                && log.address == payment.token\n", "")),
    wrong("a transfer before the OrderPaid log matches", "payments.rs",
          ("log.log_index > log_index", "log.log_index != log_index")),
    wrong("a transfer of another transaction matches", "payments.rs",
          ("            log.transaction_hash == transaction\n                && ", "            ")),
    # What a payment record means for its order.
    wrong("a payment without its transfer pays the order", "payments.rs",
          ("    if !record.has_transfer {\n        return Meaning::Fact(order, PaymentFact::Held);\n    }\n", "")),
    wrong("the terms digest left out of the match", "payments.rs",
          ("    record.contract_id == order.contract_id && record.terms_digest == order.terms_digest",
           "    record.contract_id == order.contract_id")),
    wrong("a payment on another checkout contract counts as other terms", "payments.rs",
          ("    if order.contract_id != record.contract_id {\n        return Meaning::OtherContract(order);\n    }\n", "")),
    wrong("a second payment counts as the order's own", "payments.rs",
          ("        Some(first) if first.id != record.id => Meaning::Fact(",
           "        Some(first) if false && first.id != record.id => Meaning::Fact(")),
    wrong("a payment in a block at the deadline counts as late", "payments.rs",
          ("    !order.deadline.admits(block_time)", "    block_time >= order.deadline.unix_seconds()")),
    wrong("a paid order whose payment moved to a replacement block is reversed", "payments.rs",
          ("OrderStatus::Paid => earliest.map_or(Decision::Dropped, Decision::MoveTo),",
           "OrderStatus::Paid => earliest.map_or(Decision::Dropped, |_| Decision::Dropped),")),
    wrong("a payment for an unknown order id is marked applied", "orders.rs",
          ("            Meaning::UnknownOrder => {\n",
           "            Meaning::UnknownOrder => {\n                store::mark_applied(tx, record.id).await?;\n")),
    wrong("a payment for an unknown order id alerts at every check", "orders.rs",
          ("                if *new {", "                if true || *new {")),
    wrong("a payment on another checkout contract raises no alert", "orders.rs",
          ("                alerts.push(Alert::KnownOrderIdOnAnotherCheckoutContract(\n"
           "                    PaymentAlert::of(chain, record),\n                ));\n", "")),
    wrong("a late payment raises no alert", "orders.rs",
          ("                if matching\n", "                if false && matching\n")),
    wrong("a late second payment raises no late alert", "orders.rs",
          ("let matching = matches!(fact, PaymentFact::Matching | PaymentFact::Second { .. });",
           "let matching = matches!(fact, PaymentFact::Matching);")),
    wrong("an applied payment stays not applied", "orders.rs",
          ("                    });\n                }\n                store::mark_applied(tx, record.id).await?;\n",
           "                    });\n                }\n")),
    # The check and the earliest match read a record joined with the fingerprint of the block whose
    # hash it names, and a recovery drops a record in the transaction that deletes that block, so
    # leaving `r.dropped_at IS NULL` out of either read changes nothing a test can see.
    wrong("the check applies payments already applied", "store.rs", (UNAPPLIED, "r.dropped_at IS NULL")),
    wrong("the every-poll check left out", "reader.rs", ("        self.check().await?;\n", "")),
    wrong("a lock wait on the payment records ends the reader", "reader.rs",
          (CHECK_STEP, lock_wait_stops("            ") + ";\n        self.checked = next;")),
    # The grid's alerts and stops.
    wrong("a held payment raises no alert", "write.rs",
          ("        PaymentFact::Held => Some(FactAlert::TokenTransferMissing),", "        PaymentFact::Held => None,")),
    wrong("a duplicate payment raises no alert", "write.rs",
          ("        PaymentFact::Second { .. } => Some(FactAlert::DuplicatePayment),",
           "        PaymentFact::Second { .. } => None,")),
    wrong("an illegal pair raises no alert", "write.rs",
          ("                alert: Some(FactAlert::IllegalStatusEvent),\n                stops:",
           "                alert: None,\n                stops:")),
    wrong("a dropped finalized payment does not stop the reader", "write.rs",
          ("stops: illegal.stops_chain_reading(),", "stops: false,")),
    wrong("a finalized order with a dropped payment lets the recovery commit", "reader.rs",
          ("                if !finalized.is_empty() {", "                if false && !finalized.is_empty() {")),
    wrong("a recovery that drops a finalized payment commits", "reader.rs",
          ("                    tx.rollback().await?;\n                    return Ok(Written::FinalizedDrops(finalized));",
           "                    tx.commit().await?;\n                    return Ok(Written::FinalizedDrops(finalized));")),
    wrong("a dropped finalized payment records no illegal event", "reader.rs",
          ("                for drop in &drops {\n"
           "                    orders::record_finalized_drop(&mut tx, chain, *drop, &mut alerts).await?;\n"
           "                }\n", "")),
    # The one write path: the update, then its history row, then its message, in one transaction.
    wrong("the order update left out of the write path", "write.rs",
          (WRITE_UPDATE, "    let sequence = order.sequence + 1;\n")),
    wrong("the history row before the order update", "write.rs",
          (WRITE_UPDATE + WRITE_HISTORY,
           "    store::insert_history(tx, order, order.sequence + 1, change, cause).await?;\n" + WRITE_UPDATE)),
    wrong("a status change without its history row", "write.rs", (WRITE_HISTORY, "")),
    wrong("a status change without its message", "write.rs",
          ("        store::insert_message(tx, order, sequence, data.kind(), &text).await?;",
           "        let _ = (sequence, &text);")),
    wrong("the order changes commit apart from their block", "reader.rs",
          (APPLY_COMMIT, "                tx.commit().await?;\n"
                         "                let mut tx = store::begin_write(conn).await?;\n" + APPLY_COMMIT)),
    wrong("a write transaction at REPEATABLE READ", "store.rs",
          ('"BEGIN ISOLATION LEVEL READ COMMITTED"', '"BEGIN ISOLATION LEVEL REPEATABLE READ"')),
    # Reorg recovery.
    wrong("a recovery drops the payments after deleting their blocks", "reader.rs",
          ("                    dropped = store::drop_records(&mut tx, chain, from).await?;\n"
           "                    store::delete_from(&mut tx, chain, from).await?;",
           "                    store::delete_from(&mut tx, chain, from).await?;\n"
           "                    dropped = store::drop_records(&mut tx, chain, from).await?;")),
    wrong("a recovery takes a dropped payment for live", "orders.rs",
          ("            let own_live = store::is_live(tx, own.id).await?;", "            let own_live = true;")),
    wrong("a move to a replacement payment keeps the pointer", "orders.rs",
          (MOVE_CHANGE, "                        pointer: Pointer::Keep,\n                        message: None,\n")),
    wrong("a move to a replacement payment sends paid", "orders.rs",
          (MOVE_CHANGE, MOVE_CHANGE.replace(
              "message: None,", "message: Some(crate::message::MessageData::Paid { payer: other.payer }),"))),
    wrong("a dropped second payment writes no history row", "orders.rs",
          ("        for record in carried {\n            if Some(record.id) != own.map(|own| own.id) {\n"
           "                record_event(tx, record, HistoryEvent::RecordDropped).await?;\n            }\n        }\n", "")),
    wrong("a restored payment writes no restore row", "orders.rs",
          ("        if !new {\n            record_event(tx, &row, HistoryEvent::RecordRestored).await?;\n        }\n", "")),
    wrong("a block that comes back leaves its payment dropped", "store.rs",
          ("SET dropped_at = NULL, applied_at = NULL", "SET applied_at = NULL")),
    wrong("the earliest match may lack its transfer", "store.rs",
          (EARLIEST, EARLIEST.replace(" \\\n             AND r.transfer_log_index IS NOT NULL", ""))),
    wrong("the earliest match ignores the terms", "store.rs",
          (EARLIEST, EARLIEST.replace("r.terms_digest = $2", "(r.terms_digest = $2 OR true)"))),
    # The rows a block's log request named are the rows when its transaction stores it. The same
    # read and comparison moved just before BEGIN, after the read of the blocks, is the same reader at
    # READ COMMITTED: a row that commits after it carries only orders signed after it, whose payments
    # lie in blocks produced after the blocks already read. The wrong place before the transaction is
    # ahead of the read of the blocks.
    wrong("the row check left out", "reader.rs", (ROW_CHECK, "")),
    wrong("the check before the transaction begins, ahead of the read of the blocks", "reader.rs",
          (ROW_CHECK, ""),
          (BLOCKS_READ,
           "        let rows = self\n"
           "            .step(Waited::ContractRows, async |conn| store::contracts(conn, chain).await)\n"
           "            .await?;\n"
           "        if !rows.is_some_and(|rows| rows.same_rows(contracts)) {\n"
           "            return Err(Stop::RowsChanged);\n"
           "        }\n" + BLOCKS_READ)),
    wrong("the check after the block is stored", "reader.rs",
          (ROW_CHECK, ""),
          (APPLY_COMMIT, APPLY_COMMIT.replace(
              "                Ok(Written::Committed(alerts))",
              "                let rows = store::contracts(conn, chain).await?;\n"
              f"                {ROW_COMPARE}"
              "                    return Ok(Written::RowsChanged);\n"
              "                }\n"
              "                Ok(Written::Committed(alerts))"))),
    wrong("the check in the per-block write and not in the recovery", "reader.rs",
          (ROW_CHECK, ROW_CHECK.replace("if !rows", "if replace_from.is_none() && !rows"))),
    wrong("checkout rows compared and token rows not", "store.rs",
          (SAME_ROWS, "        self.checkouts == other.checkouts\n")),
    wrong("token rows compared and checkout rows not", "store.rs",
          (SAME_ROWS, "        self.tokens == other.tokens\n")),
    wrong("a count of rows compared in place of the rows", "store.rs",
          (SAME_ROWS, "        self.checkouts.len() == other.checkouts.len() && self.tokens.len() == other.tokens.len()\n")),
    # The rows compared in an order that a retire changes.
    wrong("a changed retired_at treated as a new row", "store.rs",
          ("         ORDER BY id\",", "         ORDER BY retired_at IS NOT NULL, id\",")),
    wrong("the poll after a row change waits for the poll interval", "reader.rs",
          ("Err(Stop::RowsChanged) => Ok(Polled::Behind),", "Err(Stop::RowsChanged) => Ok(Polled::Idle),")),
    # A held payment or a second payment is recorded and sent once per payment record.
    wrong("the once-per-record read left out", "orders.rs",
          ("    let recorded = store::recorded(tx, order, record.id, event_of(fact)).await?;\n",
           "    let recorded = false;\n")),
    wrong("the once-per-record read ignores the event kind", "store.rs",
          (RECORDED_EVENT, "AND (event = $3::order_history_event OR true))")),
    wrong("the once-per-record read ignores the record id", "store.rs",
          ("AND payment_record_id = $2 AND", "AND (payment_record_id = $2 OR true) AND")),
    wrong("a status change suppressed by the once-per-record read", "write.rs",
          ("    if recorded && event != HistoryEvent::StatusChange {", "    if recorded {")),
    wrong("a late second payment that comes back alerts again", "orders.rs",
          ("                    && applied != Applied::Recorded\n", "")),
    # Writes that change no row, the check of every poll, drops, and what a record stores.
    wrong("a write that changed no row marks the record applied", "orders.rs",
          ("                    Applied::NotWritten => continue,\n"
           "                    Applied::Done | Applied::Recorded | Applied::Stops => {}",
           "                    Applied::NotWritten | Applied::Done | Applied::Recorded | Applied::Stops => {}")),
    wrong("the alerts of a write that changed no row are raised", "orders.rs",
          ("    if !write(tx, order, &plan.change, record.id).await? {\n        return Ok(Applied::NotWritten);\n    }",
           "    let _ = write(tx, order, &plan.change, record.id).await?;")),
    wrong("the check reads the newest records first", "store.rs",
          ('ORDER BY r.block_number, r.log_index LIMIT $4"', 'ORDER BY r.block_number DESC, r.log_index DESC LIMIT $4"')),
    wrong("the check never goes on after a full batch", "reader.rs",
          ("Some(last) if records.len() == MAX_RECORDS_PER_CHECK as usize => (",
           "Some(last) if false && records.len() == MAX_RECORDS_PER_CHECK as usize => (")),
    wrong("the check goes on only after a batch fuller than full", "reader.rs",
          ("records.len() == MAX_RECORDS_PER_CHECK as usize", "records.len() > MAX_RECORDS_PER_CHECK as usize")),
    wrong("the check applies one record per poll", "lib.rs",
          ("pub const MAX_RECORDS_PER_CHECK: u32 = 100;", "pub const MAX_RECORDS_PER_CHECK: u32 = 1;")),
    wrong("the check raises no alert", "reader.rs",
          ("        self.checked = next;\n        alerts.iter().for_each(raise);", "        self.checked = next;")),
    wrong("the check runs only when both providers answer the heads", "reader.rs",
          ("        self.check().await?;\n        let Some(heads) = self.both(Provider::head).await else {\n"
           "            return Ok(Polled::Idle);\n        };",
           "        let Some(heads) = self.both(Provider::head).await else {\n"
           "            return Ok(Polled::Idle);\n        };\n        self.check().await?;")),
    wrong("a held record read from the database has its transfer", "store.rs",
          ('r.transfer_log_index IS NOT NULL";', 'true";')),
    wrong("a recovery decides an order once per dropped record", "orders.rs",
          ("        if decided.contains(&first.order_id) {\n            continue;\n        }\n", "")),
    wrong("a finalized order's dropped payment is recorded as a held one", "orders.rs",
          ("        apply_fact(tx, chain, &order, &PaymentFact::Dropped, &record, alerts).await?;",
           "        apply_fact(tx, chain, &order, &PaymentFact::Held, &record, alerts).await?;")),
    wrong("a record stores an amount one more than the contract emitted", "store.rs",
          (".bind(Db(payment.amount))", ".bind(Db(payment.amount.saturating_add(U256::from(1u8))))")),
    wrong("a record stores another deadline", "store.rs",
          (".bind(Db(payment.deadline))", ".bind(Db(honist_checkout::Deadline::from_unix_seconds(1)))")),
    wrong("a record stores its receiver as its token", "store.rs",
          (".bind(Db(payment.token))", ".bind(Db(payment.receiver))")),
    wrong("a dropped payment's order moves to the latest match", "store.rs",
          ('ORDER BY r.block_number, r.log_index LIMIT 1"', 'ORDER BY r.block_number DESC, r.log_index DESC LIMIT 1"')),
    wrong("a message carries a fixed time", "write.rs",
          ("jiff::Timestamp::now()", "jiff::Timestamp::UNIX_EPOCH")),
    wrong("a deadlock stops the reader", "store.rs",
          ("code == LOCK_NOT_AVAILABLE || code == DEADLOCK_DETECTED", "code == LOCK_NOT_AVAILABLE")),
    wrong("a transfer log with more data matches", "payments.rs",
          ("AbiDecoderConfig::new().strict(true)", "AbiDecoderConfig::new().strict(false)")),
    wrong("only the record just before excludes the transfer it took", "payments.rs",
          ("                    .iter()\n                    .any(|record| record.transfer == Some(log.log_index))",
           "                    .last()\n                    .is_some_and(|record| record.transfer == Some(log.log_index))")),
    # A payment record is read from its own row, so a prune of its block's fingerprint below the
    # finalized block neither fails nor hides the read.
    wrong("the order's own record is read through its block fingerprint", "store.rs",
          ('"SELECT {RECORD_COLUMNS} FROM payment_records r WHERE r.id = $1"',
           '"SELECT {RECORD_COLUMNS} FROM payment_records r JOIN block_fingerprints f ON {RECORD_BLOCK} \\\n'
           '         WHERE r.id = $1"')),
    wrong("the earliest match is read through its block fingerprint", "store.rs",
          ("         WHERE r.checkout_contract_id = $1 AND",
           "             JOIN block_fingerprints f ON {RECORD_BLOCK} \\\n         WHERE r.checkout_contract_id = $1 AND")),
    wrong("the check reads only records whose block fingerprint is stored", "store.rs",
          ("             LEFT JOIN block_fingerprints f ON {RECORD_BLOCK} \\",
           "             JOIN block_fingerprints f ON {RECORD_BLOCK} \\")),
    # The start of a reader is bounded as each database step is.
    wrong("the start takes the lock without the database step bound", "reader.rs",
          ("        let locked: bool = bounded(&mut conn, async |conn| {\n"
           "            store::set_session_limits(&mut *conn).await?;\n"
           "            sqlx::query_scalar(\"SELECT pg_try_advisory_lock($1)\")\n"
           "                .bind(key)\n                .fetch_one(conn)\n                .await\n        })\n        .await\n"
           "        .map_err(|OutOfTime| StartError::DatabaseStepTimedOut { chain: chain.get() })??;",
           "        let locked: bool = {\n            store::set_session_limits(&mut conn).await?;\n"
           "            sqlx::query_scalar(\"SELECT pg_try_advisory_lock($1)\")\n"
           "                .bind(key)\n                .fetch_one(&mut *conn)\n                .await?\n        };")),
    # Message bodies.
    wrong("the paid message names the payer in lower case", "message.rs",
          ('"payer": payer.to_checksum(None)}', '"payer": payer.to_string().to_lowercase()}')),
    wrong("the amount in a message is a JSON number", "message.rs",
          ('"amount": order.amount.get().to_string(),', '"amount": order.amount.get().to::<u64>(),')),
    wrong("the duplicate message names the two payments in the other order", "message.rs",
          ("[first.json(), second.json()]", "[second.json(), first.json()]")),
    wrong("a send's message leaves out the receiving user", "message.rs",
          ('        fields.insert("receiving_user_id".to_owned(), json!(receiving));\n',
           "        let _ = (receiving, fields);\n")),
    wrong("the snapshot holds the status before the change", "write.rs",
          (BODY_CALL, BODY_CALL.replace("change.status", "order.status"))),
    wrong("the snapshot holds the sequence before the change", "write.rs",
          (BODY_CALL, BODY_CALL.replace(" sequence,", " order.sequence,"))),
    # The database step bound.
    wrong("the database step without a time bound", "reader.rs",
          ("tokio::time::timeout(DATABASE_STEP_TIMEOUT, step(conn))",
           "tokio::time::timeout(DATABASE_STEP_TIMEOUT * 1000, step(conn))")),
    wrong("the reader's own steps without the database step bound", "reader.rs",
          ("        let result = bounded(conn, step).await;",
           "        let result: Result<_, OutOfTime> = Ok(step(conn).await);")),
    wrong("a step that ran out of time keeps its connection", "reader.rs", ("                self.conn = None;\n", "")),
    wrong("a step that ran out of time raises no alert", "reader.rs",
          ("                raise(&Alert::DatabaseStepTimeout { chain, waited });\n", "")),
    wrong("the reader's session has no client_connection_check_interval", "store.rs",
          (SESSION_CHECK_INTERVAL, '.bind("0".to_owned())')),
]


class Abort(Exception):
    pass


class Interrupted(Exception):
    """Raised in a runner thread whose test binary an interrupt ended, or would have started."""


# The test binaries that run now, by process id. Each leads a process group of its own. An
# interrupt reaches the main thread only, while most binaries run in runner threads, so the main
# thread ends these groups itself (`end_running_tests`), and STOPPING keeps a runner thread from
# starting another binary afterwards.
RUNNING: dict[int, subprocess.Popen] = {}
RUNNING_LOCK = threading.Lock()
STOPPING = threading.Event()


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def copy_workspace():
    """Copies what the chain tests build from, with fresh modification times, so cargo never
    takes a copied file for one it built before."""
    shutil.rmtree(COPY, ignore_errors=True)
    COPY.mkdir(parents=True)
    for name in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]:
        shutil.copy(REPO / name, COPY / name)
    # honist-checkout reads the contract interface from contracts/src at compile time. The chain
    # tests build Checkout.sol and the test token of contracts/test/utils with forge, which needs
    # foundry.toml and the downloaded dependencies (`just setup`), linked rather than copied.
    for directory in ["crates", "test-vectors", "contracts/src", "contracts/test/utils"]:
        shutil.copytree(REPO / directory, COPY / directory, copy_function=shutil.copy,
                        ignore=shutil.ignore_patterns("target"))
    shutil.copy(REPO / "contracts/foundry.toml", COPY / "contracts/foundry.toml")
    (COPY / "contracts/dependencies").symlink_to(REPO / "contracts/dependencies", target_is_directory=True)


def build(slug: str) -> list[Path]:
    """Builds the crate's unit test binary and the chain test binary in the copy and keeps them
    under `slug`."""
    env = dict(os.environ, CARGO_TARGET_DIR=str(TARGET))
    result = subprocess.run(
        ["cargo", "test", "-p", "honist-chain", "--lib", "--test", "chain", "--no-run", "--locked",
         "--message-format=json"],
        cwd=COPY, env=env, capture_output=True, text=True)
    if result.returncode != 0:
        errors = [json.loads(line).get("message", {}).get("rendered", "") for line in result.stdout.splitlines()
                  if line.startswith("{") and '"compiler-message"' in line and '"level":"error"' in line]
        raise Abort(f"{slug} does not build:\n{''.join(errors) or result.stderr[-3000:]}")
    binaries = {}
    for line in result.stdout.splitlines():
        message = json.loads(line)
        name = message.get("target", {}).get("name")
        if message.get("reason") == "compiler-artifact" and message.get("executable") and name in TEST_TARGETS:
            binary = BIN_DIR / f"{slug}-{name}"
            shutil.copy2(message["executable"], binary)
            binaries[name] = binary
    if set(binaries) != set(TEST_TARGETS):
        raise Abort(f"cargo built the test binaries {sorted(binaries)} for {slug}, not {list(TEST_TARGETS)}")
    return [binaries[name] for name in TEST_TARGETS]


def apply(w: Wrong, originals: dict[str, bytes]):
    path = COPY / w.file
    if sha256(path.read_bytes()) != sha256(originals[w.file]):
        raise Abort(f"{w.file} is not the original before {w.name!r}")
    text = originals[w.file].decode()
    for old, new in w.edits:
        count = text.count(old)
        if count != 1:
            raise Abort(f"{w.name!r}: {w.file} holds {count} copies of this text, and the edit needs one:\n{old}")
        text = text.replace(old, new)
    path.write_text(text)


def restore(w: Wrong, originals: dict[str, bytes]):
    path = COPY / w.file
    path.write_bytes(originals[w.file])
    if sha256(path.read_bytes()) != sha256(originals[w.file]):
        raise Abort(f"restoring {w.file} after {w.name!r} left it changed")


def run_binary(binary: Path) -> tuple[int, str]:
    """Runs one test binary in a process group of its own. When a time-out or an interrupt stops
    it, this ends the whole group, because a killed test binary runs no `Drop`, so the anvils its
    tests started would outlive it. In a runner thread, `end_running_tests` ends the group at an
    interrupt, and this raises Interrupted."""
    with RUNNING_LOCK:
        if STOPPING.is_set():
            raise Interrupted()
        process = subprocess.Popen([str(binary)], cwd=REPO / CRATE, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True, start_new_session=True)
        RUNNING[process.pid] = process
    with process:
        try:
            stdout, stderr = process.communicate(timeout=RUN_TIMEOUT_SECONDS)
        except BaseException as e:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            if isinstance(e, subprocess.TimeoutExpired):
                return -1, f"timed out after {RUN_TIMEOUT_SECONDS} s\n{e.stdout or ''}{e.stderr or ''}"
            raise
        finally:
            with RUNNING_LOCK:
                del RUNNING[process.pid]
    if STOPPING.is_set():
        raise Interrupted()
    return process.returncode, stdout + stderr


def end_running_tests():
    """Ends the process group of every test binary that runs now and keeps the runner threads
    from starting another. A binary that has ended and been waited for is skipped, because its
    process id may already belong to another process."""
    with RUNNING_LOCK:
        STOPPING.set()
        for pid, process in RUNNING.items():
            if process.returncode is None:
                try:
                    os.killpg(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass


def run_tests(slug: str, binaries: list[Path]) -> tuple[int, str, float]:
    """Runs each test binary in turn. The exit status is the first that is not 0, or 0."""
    log = LOG_DIR / f"{slug}.log"
    for attempt in range(INFRA_RETRIES + 1):
        started = time.monotonic()
        code, output = 0, ""
        for binary in binaries:
            binary_code, binary_output = run_binary(binary)
            output += f"== {binary.name}\n{binary_output}"
            if code == 0:
                code = binary_code
        seconds = time.monotonic() - started
        log.write_text(output)
        if not INFRA_ERROR.search(output) or attempt == INFRA_RETRIES:
            return code, output, seconds
    return code, output, seconds


def judge(w: Wrong, slug: str, binaries: list[Path]):
    code, output, w.seconds = run_tests(slug, binaries)
    w.caught_by = FAILED_LINE.findall(output)
    if code == -1:
        w.status = "TIMED OUT"
    elif w.caught_by:
        w.status = "caught"
    elif code == 0:
        w.status = "NOT CAUGHT"
    else:
        w.status = "FAILED WITHOUT A NAMED TEST"
    print(f"{w.status:<12} {w.name}  <-  {', '.join(w.caught_by[:3]) or '-'} ({w.seconds:.0f} s)")


def main():
    started = time.monotonic()
    if not os.environ.get(DATABASE_URL_VAR):
        sys.exit(f"{DATABASE_URL_VAR} is not set: run `just check-chain-mutants`, or `just db-up` and export it")
    if shutil.which("anvil") is None:
        sys.exit("anvil is not on PATH")
    wrongs = WRONG_VERSIONS
    if sys.argv[1:]:
        wrongs = [w for w in wrongs if any(word in w.name for word in sys.argv[1:])]
    names = [w.name for w in WRONG_VERSIONS]
    if len(set(names)) != len(names):
        sys.exit("wrong version names repeat")

    shutil.rmtree(LOG_DIR, ignore_errors=True)
    shutil.rmtree(BIN_DIR, ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    BIN_DIR.mkdir(parents=True)
    copy_workspace()
    originals = {w.file: (REPO / w.file).read_bytes() for w in WRONG_VERSIONS}
    for file, data in originals.items():
        print(f"{file} sha256 {sha256(data)}")

    print("building and running the unchanged copy")
    baseline = build("baseline")
    code, output, seconds = run_tests("baseline", baseline)
    passed = len(PASSED_LINE.findall(output))
    if code != 0 or passed == 0:
        sys.exit(f"the unchanged copy does not pass ({FAILED_LINE.findall(output)}); see {LOG_DIR}/baseline.log")
    print(f"baseline: {passed} tests pass in {seconds:.0f} s")

    runners = concurrent.futures.ThreadPoolExecutor(RUNNERS)
    try:
        pending = []
        for index, w in enumerate(wrongs):
            slug = f"wrong-{index:02d}"
            apply(w, originals)
            try:
                binaries = build(slug)
            finally:
                restore(w, originals)
            pending.append(runners.submit(judge, w, slug, binaries))
        for future in pending:
            future.result()
        runners.shutdown()
    except KeyboardInterrupt:
        # Waiting for the runner threads would wait for their test binaries, so their groups end
        # first, and no queued run starts.
        end_running_tests()
        runners.shutdown(wait=False, cancel_futures=True)
        raise
    except Abort as e:
        runners.shutdown()
        sys.exit(f"stopped: {e}")
    finally:
        for file, data in originals.items():
            (COPY / file).write_bytes(data)

    lines = [f"{'status':<12} wrong version  <-  failing tests"]
    lines += [f"{w.status:<12} {w.name}  <-  {', '.join(w.caught_by) or '-'}" for w in wrongs]
    bad = [w.name for w in wrongs if w.status != "caught"]
    lines.append("")
    lines.append(f"wrong versions: {len(wrongs)}; caught: {len(wrongs) - len(bad)}")
    lines.append(f"not caught: {bad or 'none'}")
    lines.append(f"took {time.monotonic() - started:.0f} s")
    text = "\n".join(lines)
    (WORK / "results.txt").write_text(text + "\n")
    print(text)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
