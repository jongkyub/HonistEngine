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
a bound, a provider URL in a text, a head that is not a hex string taken as a number, and more.
WRONG_VERSIONS below lists them. `just check-chain-mutants` runs this script.

Work folder. The script copies the workspace's Cargo files, crates/, test-vectors/, contracts/src,
contracts/test/utils, and contracts/foundry.toml into target/chain-mutants/workspace, with fresh
modification times, links contracts/dependencies there, and builds there with a target folder of
its own, so it never edits the repository's own files and never touches the repository's build.

One wrong version. The script checks that every file the wrong version edits has the sha256 of
the repository's file, applies the wrong version's text edits (each old text must occur exactly
once), builds the chain test binary, writes the original bytes back, and checks the sha256 again.
A wrong version that does not build stops the script: it must be a reader that runs. Then the
test binary runs, and the wrong version is caught when at least one named test fails.

Before the first wrong version, the unchanged copy must build and pass every test.

The tests need the throwaway Postgres of `just db-up` (HONIST_TEST_DATABASE_URL, which the
justfile exports) and anvil (Foundry 1.10.1) on PATH. Each test makes a database and an anvil of
its own, so test runs of two wrong versions overlap.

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
import subprocess
import sys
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
# The slowest test waits for PROVIDER_CALL_TIMEOUT twice, and a whole run takes about 10 seconds.
RUN_TIMEOUT_SECONDS = 300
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
LOG_ERROR = ("                Err(error) if error.is_error_resp() => {\n                    blocks.truncate(position);\n"
             "                    return Ok(());\n                }")
STALL_CHECK = "        if progress.stored == 0 && (far_behind || below_tip) {"
BELOW_TIP = "        let below_tip = tip.is_some_and(|tip| ahead < tip.number);"
BLOOM_READS = ".filter(|&position| contracts.may_hold_checkout_log(&blocks[position].logs_bloom))"
FINALIZED_READ = ("        let Some(finalized) = self.both(Provider::finalized).await else {\n"
                  "            return Ok(Progress::NONE);\n        };")
TIP_CONFLICT = ("        let Some(first_hash) = agreed.first().map(|block| block.hash) else {\n"
                "            return Ok(Progress::NONE);\n        };")
LINK_CHECK = ("        if parent.is_some_and(|hash| hash != block.parent_hash) {\n            break;\n        }\n"
              "        parent = Some(block.hash);")
POLL_CONTRACTS = ("        let Some(contracts) = store::contracts(&mut self.conn, chain)\n            .await\n"
                  "            .waited(Waited::ContractRows)?\n        else {\n            return Ok(Polled::Idle);\n        };")
STORE_EACH = ("        for block in &blocks {\n            self.write(None, std::slice::from_ref(block), block.number)\n"
              "                .await?;\n        }")


def unbounded(signature: str) -> tuple[str, str]:
    """The edit that takes the provider call whose signature ends in `signature` out of its time
    bound."""
    return (f"{signature}\n        self.bounded(async {{", f"{signature}\n        (async {{")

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
          ("        self.checkouts\n            .iter()\n            .any(",
           "        self.checkouts\n            .iter()\n            .chain(&self.tokens)\n            .any(")),
    wrong("a log request by number in place of the hash", "provider.rs",
          (".at_block_hash(blocks[position].hash)",
           ".from_block(blocks[position].number)\n                    .to_block(blocks[position].number)")),
    wrong("an error on the log request taken as an empty list", "provider.rs",
          (LOG_ERROR, "                Err(error) if error.is_error_resp() => Vec::new(),")),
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
          ("            .bind(key)\n            .fetch_one(&mut *conn)",
           "            .bind(key)\n            .fetch_one(&mut **Box::leak(Box::new(pool.detach().await?)))")),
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
                       "            self.write(None, pair, pair[0].number).await?;\n        }")),
    wrong("the contract rows are read once and kept", "reader.rs",
          ("    disagreed: Vec<u64>,\n}", "    disagreed: Vec<u64>,\n    contracts: Option<Contracts>,\n}"),
          ("            disagreed: Vec::new(),\n        })",
           "            disagreed: Vec::new(),\n            contracts: None,\n        })"),
          (POLL_CONTRACTS,
           "        if self.contracts.is_none() {\n"
           "            self.contracts = store::contracts(&mut self.conn, chain)\n"
           "                .await\n                .waited(Waited::ContractRows)?;\n        }\n"
           "        let Some(contracts) = self.contracts.clone() else {\n"
           "            return Ok(Polled::Idle);\n        };")),
    wrong("a failed provider raises no alert", "reader.rs",
          ("if let Some(error) = failed {", "if let Some(error) = failed.filter(|_| false) {")),
    wrong("a disagreement alert for every read of the block", "reader.rs",
          ("        if self.disagreed.contains(&number) {", "        if false && self.disagreed.contains(&number) {")),
    wrong("a disagreement alert once per reader, not per poll", "reader.rs",
          ("        self.disagreed.clear();\n        let polled = self.poll_once().await;",
           "        let polled = self.poll_once().await;")),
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
           "                tx.commit().await?;\n"
           "                tx = store::begin_write(&mut self.conn).await?;")),
    # A statement that waits for a lock ends the poll with an alert.
    wrong("a statement that waits for a lock ends the reader", "reader.rs",
          ("            if store::is_lock_timeout(&error) {", "            if false && store::is_lock_timeout(&error) {")),
    wrong("a read of the contract rows that waits for a lock ends the reader", "reader.rs",
          (POLL_CONTRACTS, POLL_CONTRACTS.replace(".waited(Waited::ContractRows)?",
                                                  ".map_err(|error| Stop::Error(error.into()))?"))),
    wrong("the reader's session has no lock_timeout", "reader.rs",
          ("        store::set_lock_timeout(&mut conn).await?;\n", "")),
    # The database statements.
    wrong("retired contract rows left out of the log request", "store.rs",
          ("FROM checkout_contracts WHERE chain_id = $1\"",
           "FROM checkout_contracts WHERE chain_id = $1 AND retired_at IS NULL\"")),
    wrong("other chains' contract rows in the log request", "store.rs",
          ("FROM checkout_contracts WHERE chain_id = $1\"", "FROM checkout_contracts WHERE chain_id = $1 OR true\"")),
    wrong("the log request names at most 1000 rows", "store.rs",
          ("self.checkouts.iter().chain(&self.tokens).copied().collect()",
           "self.checkouts.iter().chain(&self.tokens).take(1000).copied().collect()")),
    wrong("token addresses left out of the log request", "store.rs",
          ("self.checkouts.iter().chain(&self.tokens).copied().collect()", "self.checkouts.clone()")),
    wrong("checkout contract addresses left out of the log request", "store.rs",
          ("self.checkouts.iter().chain(&self.tokens).copied().collect()", "self.tokens.clone()")),
    wrong("other chains' token rows in the log request", "store.rs",
          ("SELECT address FROM tokens WHERE chain_id = $1\"", "SELECT address FROM tokens WHERE chain_id = $1 OR true\"")),
    wrong("the recovery deletes too few fingerprints", "store.rs", ("number >= $2", "number > $2")),
    wrong("the recovery deletes too many fingerprints", "store.rs", ("number >= $2", "number >= $2 - 1")),
    wrong("lock_timeout set in each write transaction only", "store.rs",
          ("set_config('lock_timeout', $1, false)", "set_config('lock_timeout', $1, true)"),
          ("    sqlx::Connection::begin(conn).await\n}",
           "    let mut tx = sqlx::Connection::begin(conn).await?;\n"
           "    sqlx::query(\"SELECT set_config('lock_timeout', $1, true)\")\n"
           "        .bind(format!(\"{}ms\", LOCK_TIMEOUT.as_millis()))\n"
           "        .execute(&mut *tx)\n        .await?;\n    Ok(tx)\n}")),
]


class Abort(Exception):
    pass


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


def build(slug: str) -> Path:
    """Builds the chain test binary in the copy and keeps it under `slug`."""
    env = dict(os.environ, CARGO_TARGET_DIR=str(TARGET))
    result = subprocess.run(
        ["cargo", "test", "-p", "honist-chain", "--test", "chain", "--no-run", "--locked",
         "--message-format=json"],
        cwd=COPY, env=env, capture_output=True, text=True)
    if result.returncode != 0:
        errors = [json.loads(line).get("message", {}).get("rendered", "") for line in result.stdout.splitlines()
                  if line.startswith("{") and '"compiler-message"' in line and '"level":"error"' in line]
        raise Abort(f"{slug} does not build:\n{''.join(errors) or result.stderr[-3000:]}")
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if (message.get("reason") == "compiler-artifact" and message.get("executable")
                and message["target"]["name"] == "chain"):
            binary = BIN_DIR / slug
            shutil.copy2(message["executable"], binary)
            return binary
    raise Abort(f"cargo built no chain test binary for {slug}")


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


def run_tests(slug: str, binary: Path) -> tuple[int, str, float]:
    log = LOG_DIR / f"{slug}.log"
    for attempt in range(INFRA_RETRIES + 1):
        started = time.monotonic()
        try:
            result = subprocess.run([str(binary)], cwd=REPO / CRATE, capture_output=True, text=True,
                                    timeout=RUN_TIMEOUT_SECONDS)
            code, output = result.returncode, result.stdout + result.stderr
        except subprocess.TimeoutExpired as e:
            code, output = -1, f"timed out after {RUN_TIMEOUT_SECONDS} s\n{e.stdout or ''}{e.stderr or ''}"
        seconds = time.monotonic() - started
        log.write_text(output)
        if not INFRA_ERROR.search(output) or attempt == INFRA_RETRIES:
            return code, output, seconds
    return code, output, seconds


def judge(w: Wrong, slug: str, binary: Path):
    code, output, w.seconds = run_tests(slug, binary)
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

    try:
        with concurrent.futures.ThreadPoolExecutor(RUNNERS) as runners:
            pending = []
            for index, w in enumerate(wrongs):
                slug = f"wrong-{index:02d}"
                apply(w, originals)
                try:
                    binary = build(slug)
                finally:
                    restore(w, originals)
                pending.append(runners.submit(judge, w, slug, binary))
            for future in pending:
                future.result()
    except Abort as e:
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
