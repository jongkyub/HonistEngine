#!/usr/bin/env python3
"""Shows that the honist-api tests fail for a wrong version of the API's source, one wrong
version at a time.

A wrong version is one text edit to a file under crates/honist-api/src that breaks a rule the API
keeps for money or for app isolation: a signature that leaves before its order is committed or
before the commit reaches the disk, terms signed that differ from the terms stored, a deadline from
the wrong clock or block, a request hash that skips a field or part of one, an id stored other than
as sent, a reply that takes a field from the request's own reads instead of the stored row, a key
check that lets a wrong key in, a body read before the key is checked in full, a key replaced while
the body was held back and not checked again, a reply that is not JSON, a list that shows another
user's orders, a wallet proof that checks a message other than the engine's own or takes one node
provider's word, a payout page that works twice or after its expiry, a used mark outside the
proof's transaction, a secret in a log line, and so on. MUTANTS below lists them, each with what
it gets wrong.
`just check-api-mutants` runs this script.

Usage: python3 -I crates/honist-api/tests/mutate.py [WORD...]
With words, it runs only the wrong versions whose name holds one of them.

Work folder. The script copies the workspace's manifests, crates/, test-vectors/, and
contracts/src (honist-checkout reads the contract interface from there at compile time) into
target/api-mutants/workspace and builds there with a target folder of its own. shutil.copy gives
every copied file a fresh modification time, so cargo builds from the copy and not from a stale
fingerprint. The script never edits the repository's own files.

One wrong version. The script checks that the file has the sha256 of the repository's file,
writes the edited text (the old text must occur exactly once), builds the API test binary, which
must succeed, runs it against the Postgres at HONIST_TEST_DATABASE_URL (the server of `just
db-up`), writes the original bytes back, and checks the sha256 again. A wrong version is caught
when at least one test fails.

Before the first wrong version, the unchanged copy must build and pass. The exit status is 0 only
when every wrong version builds and is caught and every file is restored. Logs and results.tsv go
to target/api-mutants.
"""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

sys.stdout.reconfigure(line_buffering=True)

REPO = Path(__file__).resolve().parents[3]
CRATE = Path("crates") / "honist-api"
WORK = REPO / "target" / "api-mutants"
COPY = WORK / "workspace"
CARGO_TARGET = WORK / "cargo-target"
LOG_DIR = WORK / "logs"
DATABASE_URL_VAR = "HONIST_TEST_DATABASE_URL"
COPIED_FILES = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]
COPIED_DIRECTORIES = ["crates", "test-vectors", "contracts/src"]
# A full run of the API tests takes one to two minutes; a request that hangs fails at its 30 s
# timeout.
RUN_TIMEOUT_SECONDS = 600
BUILD_ERROR_TAIL = 2000
FAILURE_NAMES_SHOWN = 3

FAILED_LINE = re.compile(r"^test (\S+) \.\.\. FAILED", re.M)
# A failure the test server caused rather than the wrong version: the run is repeated once, and a
# second such failure is a problem, never a catch.
INFRA_ERROR = re.compile(r"too many clients|Connection refused|No such file or directory \(os error 2\)")
INFRA_ATTEMPTS = 2

LIB = "src/lib.rs"
KEY = "src/key.rs"
REQUEST = "src/request.rs"
STORE = "src/store.rs"
REFUSAL = "src/refusal.rs"
ORIGIN = "src/origin.rs"
PROOF = "src/wallet_proof/mod.rs"
MESSAGE = "src/wallet_proof/message.rs"
PROVIDERS = "src/wallet_proof/providers.rs"
PAGE = "src/payout_page/mod.rs"
OPERATOR = "src/payout_page/operator.rs"

# The proof route's body and its wallet proof, from the end of `ProofBody` to the proof's check.
PROOF_ROUTE_START = "    signature: String,\n}\n\n#[derive(Serialize)]\nstruct ProofReply {"
PROOF_CHECK = ("    prove(&api.providers, &message, &signature)\n"
               "        .await\n"
               "        .map_err(proof_refusal)?;\n")


def client_message() -> tuple[str, str]:
    """The proof route with a `message` field the client may send: the engine checks the
    signature over the client's text when the signature recovers to the address."""
    text = (REPO / CRATE / PAGE).read_text()
    start = text.index(PROOF_ROUTE_START)
    end = text.index(PROOF_CHECK, start) + len(PROOF_CHECK)
    old = text[start:end]
    new = old.replace("    signature: String,\n}", "    signature: String,\n    message: Option<String>,\n}", 1)
    new = new.replace(PROOF_CHECK, (
        "    let text = body.message.clone().unwrap_or_else(|| message.text());\n"
        "    let recovered = alloy_primitives::Signature::from_raw(&signature)\n"
        "        .ok()\n"
        "        .and_then(|s| s.recover_address_from_msg(text.as_bytes()).ok());\n"
        "    if recovered != Some(address) {\n" + PROOF_CHECK + "    }\n"))
    return old, new


# The registration's page insert, which an early app insert goes before.
REGISTRATION_INSERT = ("        \"INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at, name, "
                       "webhook_url, \\\n")
EARLY_APP = ("        \"WITH early_app AS (INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, \\\n"
             "             webhook_url, api_key_hash, webhook_secret, webhook_secret_nonce) \\\n"
             "             VALUES ($2, $4, '\\\\x0000000000000000000000000000000000000001', now(), $5, $6, $7, \\\n"
             "             $8)) \\\n"
             "         INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at, name, "
             "webhook_url, \\\n")
# The proof route's transaction, which marks the page used and writes the app.
PROOF_TRANSACTION = "        .map_err(proof_refusal)?;\n\n    let mut tx = api.worker.begin().await?;"
# The proof's mark: a page only while unused and unexpired.
USE_PAGE = "WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \\\n         RETURNING"
OPEN_PAGE = "WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now()\","
ERC1271_CHECK = "CallAnswer::Returned(bytes) if bytes[..] == ERC1271_MAGIC_WORD[..] => Ok(Proof::Contract),"
VALIDATOR_CHECK = "CallAnswer::Returned(bytes) if bytes[..] == VALIDATOR_VALID => Ok(Proof::Undeployed),"
VALIDATOR_BRANCH = ("            " + VALIDATOR_CHECK + "\n"
                    "            CallAnswer::Returned(_) | CallAnswer::Reverted => Err(ProofError::NotProven),\n")
BOTH_ANSWERS = "        let (primary, secondary) = (primary?, secondary?);\n"
BOTH_AT_ONCE = ("        let (primary, secondary) = tokio::join!(\n"
                "            self.primary.call(chain_id, &request),\n"
                "            self.secondary.call(chain_id, &request)\n"
                "        );\n")
REVERT_TEST = "payload.code == REVERTED_CODE || payload.message.starts_with(REVERTED_MESSAGE)"
STATEMENT_CHARACTERS = 'b" -._~:/?#[]@!$&\'()*+,;="'
# The proof's write of the app's row: a payout change's update and a registration's insert, each
# with its check that it wrote one row.
SET_WALLET = ('        "UPDATE apps SET payout_wallet = $2, payout_wallet_proven_at = now() WHERE id = $1",\n'
              "    )\n"
              "    .bind(Db(app))\n"
              "    .bind(Db(payout_wallet))\n"
              "    .execute(&mut **tx)\n"
              "    .await?;\n"
              "    if updated.rows_affected() != 1 {\n")
INSERT_APP = ('         FROM payout_pages WHERE token_hash = $1",\n'
              "    )\n"
              "    .bind(Db(sha256(token.as_bytes())))\n"
              "    .bind(Db(payout_wallet))\n"
              "    .execute(&mut **tx)\n"
              "    .await?;\n"
              "    if inserted.rows_affected() != 1 {\n")
REFUSAL_OF_PROVIDERS = ("        ProofError::ProvidersDisagree | ProofError::ProviderUnavailable(_) => {\n"
                        "            Refusal::ProvidersUnavailable\n"
                        "        }\n")
PAGE_LOOKUP = "    let (Db(app), registration, created_at, expires_at) = page.ok_or(Refusal::PageUnavailable)?;"
MESSAGE_BODY = "        MAX_MESSAGE_BODY_BYTES,\n"
PROOF_BODY = "        MAX_PROOF_BODY_BYTES,\n"
LIFETIME_BOUNDS = ".filter(|&seconds| seconds > 0 && lifetime <= MAX_PAGE_LIFETIME)"
VALIDATOR_CODE = '"608060405234801561001057600080fd5b50604051610d65380380610d6583398101604081905261002f91610124565b"'

# The read-back of the order a request id names, right after the insert.
READ_BACK = ("    let stored = store::order_by_request_id(&mut insert, app, &request_id)\n"
             "        .await?\n"
             "        .ok_or_else(|| internal(\"no order after the insert\", &request_id.as_str()))?;\n")


def read_back_then(line: str) -> str:
    """The read-back with `line` after it, which overwrites a field of the order read back."""
    return READ_BACK.replace("let stored", "let mut stored") + line


@dataclass
class Mutant:
    name: str
    file: str
    old: str
    new: str


# (what the wrong version gets wrong, file under the crate, text, replacement). Each text appears
# exactly once in its file.
#
# Left out, because no test can tell them from the right version:
# - The key route for signatures of 65 bytes or more (`>=` for `==` before `Signature::from_raw`).
#   `from_raw` refuses every length but 65 ("expected exactly 65 bytes", alloy-primitives 1.7.3),
#   and both versions then make the same EIP-1271 call.
# - A commit in place of the rollback after the message route's `open_page`. The transaction ran
#   one SELECT and wrote nothing, so the commit and the rollback leave the same rows.
# - The validator built with `optimizer_runs = 201`, and a comment of ValidateSigOffchain.sol
#   changed. forge builds the same init code from either: erc6492/foundry.toml appends no metadata,
#   so a comment cannot reach the code, and this contract's code is the same at 200 and 201 runs.
# - Row-level security turned on for payout_pages with no policy: crates/honist-db/tests/mutate.py
#   lists it among its equivalent versions, with the reason.
MUTANTS = [Mutant(*m) for m in [
    # A signature leaves before its order is committed.
    ("replies with the signature when the commit fails", LIB,
     "insert.commit().await.map_err(insert_refusal)?;", "let _ = insert.commit().await;"),
    ("replies with the signature without committing", LIB,
     "insert.commit().await.map_err(insert_refusal)?;", "drop(insert);"),
    ("ignores a failed insert and goes on to read the order back", LIB,
     "    .await\n    .map_err(insert_refusal)?;",
     "    .await\n    .ok();"),
    ("commits the order with the server's synchronous_commit", STORE,
     "    sqlx::query(\"SET LOCAL synchronous_commit = on\")\n        .execute(&mut *conn)\n        .await?;\n", ""),
    ("commits the order with synchronous_commit off", STORE,
     "\"SET LOCAL synchronous_commit = on\"", "\"SET LOCAL synchronous_commit = off\""),
    ("turns synchronous_commit off again just before the commit", LIB,
     "    insert.commit().await.map_err(insert_refusal)?;\n",
     "    sqlx::query(\"SET LOCAL synchronous_commit = off\").execute(&mut *insert).await?;\n"
     "    insert.commit().await.map_err(insert_refusal)?;\n"),
    ("sets synchronous_commit for the pooled connection, not for the transaction", STORE,
     "\"SET LOCAL synchronous_commit = on\"", "\"SET synchronous_commit = on\""),
    # The stored terms differ from the signed terms.
    ("stores a deadline one second later than it signs", STORE,
     ".bind(Db(terms.deadline))",
     ".bind(Db(Deadline::from_unix_seconds(terms.deadline.unix_seconds() + 1)))"),
    ("stores an amount one unit higher than it signs", STORE,
     ".bind(Db(terms.amount))",
     ".bind(Db(Amount::new(terms.amount.get() + U256::from(1)).unwrap()))"),
    ("stores a terms digest other than the one it signs", STORE,
     ".bind(Db(order.signed.terms_digest()))",
     ".bind(Db(alloy_primitives::keccak256(order.signed.terms_digest())))"),
    ("gives every order the same order id", LIB,
     "order_id: OrderId::new_v7(),", "order_id: OrderId::from_uuid(Uuid::from_u128(1)),"),
    ("stores the token's row id as the contract's and the contract's as the token's", LIB,
     "            token_id: token.id,\n            contract_id: contract.id,",
     "            token_id: contract.id,\n            contract_id: token.id,"),
    ("stores token row 1 whatever token was signed", LIB,
     "            token_id: token.id,", "            token_id: 1,"),
    ("stores checkout contract row 1 whatever contract was signed for", LIB,
     "            contract_id: contract.id,", "            contract_id: 1,"),
    # The deadline and the created block.
    ("counts the deadline from the server clock", LIB,
     "let deadline = u64::try_from(block.time)",
     "let deadline = u64::try_from(alloy_primitives::U256::from(std::time::SystemTime::now()"
     ".duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()))"),
    ("leaves the order lifetime out of the deadline", LIB,
     "time.checked_add(api.order_lifetime_seconds)", "time.checked_add(0)"),
    ("wraps a deadline above 2^64 - 1 around to a small one", LIB,
     "time.checked_add(api.order_lifetime_seconds)", "Some(time.wrapping_add(api.order_lifetime_seconds))"),
    ("counts the deadline from the oldest stored block", STORE,
     "ORDER BY number DESC LIMIT 1", "ORDER BY number ASC LIMIT 1"),
    ("counts the deadline from the newest block of any chain", STORE,
     "FROM block_fingerprints WHERE chain_id = $1 \\", "FROM block_fingerprints WHERE $1::bigint IS NOT NULL \\"),
    ("stores the block before the newest as the created block", LIB,
     "created_block: block.number,", "created_block: block.number - 1,"),
    # The request id and its request hash.
    ("request hash skips the user id", REQUEST,
     "        hash.update(self.user_id.as_str().as_bytes());\n", ""),
    ("request hash skips the amount", REQUEST,
     "        hash.update(self.amount.get().to_be_bytes::<{ U256::BYTES }>());\n", ""),
    ("request hash skips the token address", REQUEST,
     "        hash.update(self.token.as_slice());\n", ""),
    ("request hash skips the chain id", REQUEST,
     "        hash.update(self.chain_id.get().to_be_bytes());\n", ""),
    ("request hash keeps only the low 32 bits of the chain id", REQUEST,
     "hash.update(self.chain_id.get().to_be_bytes());", "hash.update((self.chain_id.get() as u32).to_be_bytes());"),
    ("request hash keeps only the low 16 bytes of the amount", REQUEST,
     "hash.update(self.amount.get().to_be_bytes::<{ U256::BYTES }>());",
     "hash.update(&self.amount.get().to_be_bytes::<{ U256::BYTES }>()[16..]);"),
    ("request hash ignores the case of the user id", REQUEST,
     "hash.update(self.user_id.as_str().as_bytes());", "hash.update(self.user_id.as_str().to_lowercase().as_bytes());"),
    ("request hash skips the last byte of the token address", REQUEST,
     "hash.update(self.token.as_slice());", "hash.update(&self.token.as_slice()[..19]);"),
    ("request hash covers only the first 64 bytes of the user id", REQUEST,
     "hash.update(self.user_id.as_str().as_bytes());",
     "hash.update(&self.user_id.as_str().as_bytes()[..self.user_id.as_str().len().min(64)]);"),
    ("request hash covers only the first 200 bytes of the user id", REQUEST,
     "hash.update(self.user_id.as_str().as_bytes());",
     "hash.update(&self.user_id.as_str().as_bytes()[..self.user_id.as_str().len().min(200)]);"),
    ("trims the spaces around a user id", REQUEST,
     "            return Err(Refusal::InvalidUserId);\n        }\n        Ok(Self(id))",
     "            return Err(Refusal::InvalidUserId);\n        }\n        Ok(Self(id.trim().to_owned()))"),
    ("trims the spaces around a request id", REQUEST,
     "            return Err(Refusal::InvalidRequestId);\n        }\n        Ok(Self(id))",
     "            return Err(Refusal::InvalidRequestId);\n        }\n        Ok(Self(id.trim().to_owned()))"),
    ("puts a quoted request id in lower case", REQUEST,
     "decode_sf_string(text).ok_or(Refusal::InvalidRequestId)?",
     "decode_sf_string(text).ok_or(Refusal::InvalidRequestId)?.to_lowercase()"),
    ("a reused request id returns the stored order of another request", LIB,
     "if stored.request_hash != request_hash {", "if false && stored.request_hash != request_hash {"),
    ("returns another request's order when that request stored the request id during signing", LIB,
     "insert.commit().await.map_err(insert_refusal)?;\n    created(&api, app, stored, request_hash)",
     "insert.commit().await.map_err(insert_refusal)?;\n"
     "    let same = stored.request_hash;\n    created(&api, app, stored, same)"),
    ("replies with the receiver it read, not the stored one, when another request stored the "
     "request id during signing", LIB, READ_BACK, read_back_then("    stored.receiver = receiver.get();\n")),
    ("replies with the deadline it signed, not the stored one, when another request stored the "
     "request id during signing", LIB, READ_BACK,
     read_back_then("    stored.deadline = signed.terms().deadline;\n")),
    ("replies with the checkout contract it read, not the stored one, when another request stored "
     "the request id during signing", LIB, READ_BACK,
     read_back_then("    stored.contract = contract.deployment.contract;\n")),
    ("stores the request id in lower case", STORE,
     ".bind(order.request_id.as_str())\n    .bind(Db(order.request_hash))",
     ".bind(order.request_id.as_str().to_lowercase())\n    .bind(Db(order.request_hash))"),
    ("stores the user id in lower case", STORE,
     ".bind(order.user_id.as_str())\n    .bind(Db(terms.receiver))",
     ".bind(order.user_id.as_str().to_lowercase())\n    .bind(Db(terms.receiver))"),
    ("skips the stored-order step and signs anew", LIB,
     "store::order_by_request_id(&mut reads, app, &request_id).await? {",
     "store::order_by_request_id(&mut reads, app, &request_id).await?.filter(|_| false) {"),
    ("inserts without ON CONFLICT DO NOTHING", STORE,
     " \\\n         ON CONFLICT (app_id, request_id) DO NOTHING\"", "\""),
    # The token, the checkout contract, and the signer.
    ("accepts a token by its address on any chain", STORE,
     "FROM tokens WHERE chain_id = $1 AND address = $2", "FROM tokens WHERE $1::bigint IS NOT NULL AND address = $2"),
    ("accepts any token of the chain whatever its address", STORE,
     "FROM tokens WHERE chain_id = $1 AND address = $2", "FROM tokens WHERE chain_id = $1 AND $2::bytea IS NOT NULL"),
    ("takes the checkout contract in use on any chain", STORE,
     "WHERE chain_id = $1 AND verified_at IS NOT NULL AND retired_at IS NULL",
     "WHERE $1::bigint IS NOT NULL AND verified_at IS NOT NULL AND retired_at IS NULL"),
    ("counts a retired checkout contract as in use", STORE,
     "WHERE chain_id = $1 AND verified_at IS NOT NULL AND retired_at IS NULL",
     "WHERE chain_id = $1 AND verified_at IS NOT NULL"),
    ("signs when the signer's chain differs from the contract row's", LIB,
     "if *api.signer.deployment() != contract.deployment {",
     "if api.signer.deployment().contract != contract.deployment.contract "
     "|| api.signer.deployment().signer != contract.deployment.signer {"),
    ("signs when the signer's contract address differs from the contract row's", LIB,
     "if *api.signer.deployment() != contract.deployment {",
     "if api.signer.deployment().chain_id != contract.deployment.chain_id "
     "|| api.signer.deployment().signer != contract.deployment.signer {"),
    ("signs when the signer's address differs from the contract row's", LIB,
     "if *api.signer.deployment() != contract.deployment {",
     "if api.signer.deployment().chain_id != contract.deployment.chain_id "
     "|| api.signer.deployment().contract != contract.deployment.contract {"),
    ("answers a signer that gives no signature as an internal error", LIB,
     "tracing::error!(%error, \"the order signer gave no signature\");\n            Refusal::SignerFailed",
     "tracing::error!(%error, \"the order signer gave no signature\");\n            Refusal::Internal"),
    # A change of the payout wallet while the order is created.
    ("answers a payout wallet change during creation as receiver_refused", LIB,
     "Some(\"orders_current_receiver\") => Refusal::PayoutWalletChanged,",
     "Some(\"orders_current_receiver\") => Refusal::ReceiverRefused,"),
    ("answers a payout wallet change during creation as an internal error", LIB,
     "        Some(\"orders_current_receiver\") => Refusal::PayoutWalletChanged,\n", ""),
    ("answers a payout wallet change during creation with 422", REFUSAL,
     "StatusCode::SERVICE_UNAVAILABLE,\n                \"payout_wallet_changed\",",
     "StatusCode::UNPROCESSABLE_ENTITY,\n                \"payout_wallet_changed\","),
    ("answers a receiver that is a contract or a token as a payout wallet change", LIB,
     "Some(\"orders_receiver_is_wallet\") => Refusal::ReceiverRefused,",
     "Some(\"orders_receiver_is_wallet\") => Refusal::PayoutWalletChanged,"),
    ("answers a checkout contract retired during creation as a payout wallet change", LIB,
     "Some(\"orders_contract_in_use\") => Refusal::NoCheckoutContract,",
     "Some(\"orders_contract_in_use\") => Refusal::PayoutWalletChanged,"),
    ("pays the token contract when the user id is longer than 100 bytes", LIB,
     "        receiver,\n        deadline,",
     "        receiver: if purchase.user_id.as_str().len() > 100 {\n"
     "            honist_checkout::WalletAddress::new(token.address.get()).unwrap_or(receiver)\n"
     "        } else {\n            receiver\n        },\n        deadline,"),
    # Amounts.
    ("accepts an amount with a plus sign", REQUEST,
     "fn parse_amount(text: &str) -> Result<Amount, Refusal> {\n",
     "fn parse_amount(text: &str) -> Result<Amount, Refusal> {\n    let text = text.strip_prefix('+').unwrap_or(text);\n"),
    ("accepts an amount with spaces around it", REQUEST,
     "fn parse_amount(text: &str) -> Result<Amount, Refusal> {\n",
     "fn parse_amount(text: &str) -> Result<Amount, Refusal> {\n    let text = text.trim();\n"),
    ("accepts an amount with a zero fraction", REQUEST,
     "fn parse_amount(text: &str) -> Result<Amount, Refusal> {\n",
     "fn parse_amount(text: &str) -> Result<Amount, Refusal> {\n    let text = text.strip_suffix(\".0\").unwrap_or(text);\n"),
    ("reads an amount above 2^256 - 1 as 2^256 - 1", REQUEST,
     "U256::from_str_radix(text, 10).map_err(|_| Refusal::InvalidAmount)?",
     "U256::from_str_radix(text, 10).unwrap_or(U256::MAX)"),
    ("accepts an amount sent as a JSON number", REQUEST,
     "let serde_json::Value::String(amount) = body.amount else {\n            return Err(Refusal::InvalidAmount);\n        };",
     "let amount = match body.amount {\n            serde_json::Value::String(amount) => amount,\n            other => other.to_string(),\n        };"),
    ("accepts a field the engine does not know inside the token", REQUEST,
     "#[derive(Deserialize)]\n#[serde(deny_unknown_fields)]\nstruct TokenBody {",
     "#[derive(Deserialize)]\nstruct TokenBody {"),
    # The body and the replies outside the routes.
    ("reads the body before checking the key", LIB,
     "    let (app, key_check) = authenticate(&api.pool, &head.headers).await?;\n"
     "    key_check.rollback().await?;\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let purchase = Purchase::read(body).await?;\n",
     "    let purchase = Purchase::read(body).await?;\n"
     "    let (app, key_check) = authenticate(&api.pool, &head.headers).await?;\n"
     "    key_check.rollback().await?;\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"),
    ("keeps the key-check transaction open while the body is read", LIB,
     "    key_check.rollback().await?;\n", "    let _open = &key_check;\n"),
    ("keeps the key-check transaction open while the body is read and reads in it", LIB,
     "    key_check.rollback().await?;\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let purchase = Purchase::read(body).await?;\n"
     "    let request_hash = purchase.request_hash();\n\n"
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let purchase = Purchase::read(body).await?;\n"
     "    let request_hash = purchase.request_hash();\n\n"
     "    let mut reads = key_check;\n"),
    ("reads a body of any length", REQUEST,
     "to_bytes(body, MAX_PURCHASE_BODY_BYTES)", "to_bytes(body, usize::MAX)"),
    ("reads one byte less than the body limit", REQUEST,
     "to_bytes(body, MAX_PURCHASE_BODY_BYTES)", "to_bytes(body, MAX_PURCHASE_BODY_BYTES - 1)"),
    ("reads one byte more than the body limit", REQUEST,
     "to_bytes(body, MAX_PURCHASE_BODY_BYTES)", "to_bytes(body, MAX_PURCHASE_BODY_BYTES + 1)"),
    ("answers a body that failed to arrive as a body over the limit", REQUEST,
     "Refusal::InvalidBody(\"the body could not be read\".to_owned())",
     "Refusal::BodyTooLarge(MAX_PURCHASE_BODY_BYTES)"),
    ("answers a body over the limit as invalid_body", REQUEST,
     "                    Refusal::BodyTooLarge(MAX_PURCHASE_BODY_BYTES)\n",
     "                    Refusal::InvalidBody(\"the body is too long\".to_owned())\n"),
    ("answers a body over the limit with a plain-text 413", REFUSAL,
     "        let (status, code, message) = self.parts();\n",
     "        let (status, code, message) = self.parts();\n"
     "        if status == StatusCode::PAYLOAD_TOO_LARGE {\n"
     "            return (status, \"length limit exceeded\").into_response();\n"
     "        }\n"),
    ("answers an unknown path with an empty 404", LIB,
     "        .fallback(not_found)\n", ""),
    ("answers a known path with another method with an empty 405", LIB,
     "        .method_not_allowed_fallback(method_not_allowed)\n", ""),
    ("answers a known path with another method as an unknown path", LIB,
     ".method_not_allowed_fallback(method_not_allowed)", ".method_not_allowed_fallback(not_found)"),
    # API keys.
    ("does not check the key again after the body has arrived", LIB,
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    let mut reads = api.pool.begin(app).await?;\n"),
    ("checks the key again in a transaction other than the one the reads run in", LIB,
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    let (_, recheck) = authenticate(&api.pool, &head.headers).await?;\n"
     "    recheck.rollback().await?;\n"
     "    let mut reads = api.pool.begin(app).await?;\n"),
    ("checks only that an Authorization header is there before the body is read", LIB,
     "    let (app, key_check) = authenticate(&api.pool, &head.headers).await?;\n"
     "    key_check.rollback().await?;\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let purchase = Purchase::read(body).await?;\n"
     "    let request_hash = purchase.request_hash();\n\n"
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    if head.headers.get(axum::http::header::AUTHORIZATION).is_none() {\n"
     "        return Err(Refusal::Unauthorized);\n"
     "    }\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let purchase = Purchase::read(body).await?;\n"
     "    let request_hash = purchase.request_hash();\n\n"
     "    let (app, mut reads) = authenticate(&api.pool, &head.headers).await?;\n"),
    ("returns the stored order of a retry whose key was replaced while its body was held back", LIB,
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    let mut reads = match authenticate(&api.pool, &head.headers).await {\n"
     "        Ok((_, tx)) => tx,\n"
     "        Err(Refusal::Unauthorized) => {\n"
     "            let mut tx = api.pool.begin(app).await?;\n"
     "            if let Some(stored) = store::order_by_request_id(&mut tx, app, &request_id).await? {\n"
     "                return created(&api, app, stored, request_hash);\n"
     "            }\n"
     "            return Err(Refusal::Unauthorized);\n"
     "        }\n"
     "        Err(other) => return Err(other),\n"
     "    };\n"),
    ("accepts any secret for a known app", KEY,
     "if !bool::from(hash_key(key).as_slice().ct_eq(stored.as_slice())) {", "if false {"),
    ("accepts a key that has the app's key as its prefix", KEY,
     "if !bool::from(hash_key(key).as_slice().ct_eq(stored.as_slice())) {",
     "if !bool::from(hash_key(&key[..key.len().min(100)]).as_slice().ct_eq(stored.as_slice())) {"),
    ("compares only the first byte of the key's hash", KEY,
     "hash_key(key).as_slice().ct_eq(stored.as_slice())",
     "hash_key(key).as_slice()[..1].ct_eq(&stored.as_slice()[..1])"),
    ("compares only the first 16 bytes of the key's hash", KEY,
     "hash_key(key).as_slice().ct_eq(stored.as_slice())",
     "hash_key(key).as_slice()[..16].ct_eq(&stored.as_slice()[..16])"),
    ("fills only half of a new key's secret from the random source", KEY,
     "getrandom::fill(&mut secret).map_err(RandomSourceError)?;",
     "getrandom::fill(&mut secret[..SECRET_BYTES / 2]).map_err(RandomSourceError)?;"),
    ("takes a new key's secret from a counter", KEY,
     "getrandom::fill(&mut secret).map_err(RandomSourceError)?;",
     "{\n        use std::sync::atomic::{AtomicU64, Ordering};\n"
     "        static NEXT: AtomicU64 = AtomicU64::new(1);\n"
     "        secret[..8].copy_from_slice(&NEXT.fetch_add(1, Ordering::SeqCst).to_be_bytes());\n"
     "    }"),
    ("accepts a key of an app that does not exist", KEY,
     "let Some(Db(stored)) = stored else {\n        return Err(Refusal::Unauthorized);",
     "let Some(Db(stored)) = stored else {\n        return Ok((app, tx));"),
    ("tells an unknown app apart from a wrong secret", KEY,
     "let Some(Db(stored)) = stored else {\n        return Err(Refusal::Unauthorized);",
     "let Some(Db(stored)) = stored else {\n        return Err(Refusal::OrderNotFound);"),
    ("accepts a key under any authorization scheme", KEY,
     "scheme.eq_ignore_ascii_case(BEARER).then_some(key)", "Some(key).filter(|_| !scheme.is_empty())"),
    ("logs the presented key", KEY,
     "let app = app_of(key).ok_or(Refusal::Unauthorized)?;",
     "tracing::info!(key, \"presented API key\");\n    let app = app_of(key).ok_or(Refusal::Unauthorized)?;"),
    ("puts the database's error text in the reply", REFUSAL,
     "    tracing::error!(%error, \"{what}\");\n    Refusal::Internal",
     "    tracing::error!(%error, \"{what}\");\n    Refusal::InvalidBody(error.to_string())"),
    # A user's orders.
    ("lists every user's orders", STORE,
     "\"o.user_id = $2 AND", "\"$2::text IS NOT NULL AND"),
    ("pages repeat the order named by before", STORE,
     "OR o.id < $3)", "OR o.id <= $3)"),
    ("lists the oldest order first", STORE,
     "ORDER BY o.id DESC LIMIT $4", "ORDER BY o.id ASC LIMIT $4"),
    ("lists by creation time, not by order id", STORE,
     "ORDER BY o.id DESC LIMIT $4", "ORDER BY o.created_at DESC, o.id ASC LIMIT $4"),
    ("a page holds one order more than the page size", LIB,
     "        orders.truncate(page_size);\n", ""),
    ("the next page starts after the newest order of the page", LIB,
     "orders.last().map(|order| order.id.as_uuid())", "orders.first().map(|order| order.id.as_uuid())"),
    ("a full last page names a next page", LIB,
     "let next_before = if orders.len() > page_size {", "let next_before = if orders.len() >= page_size {"),
    # The order reply.
    ("replies waiting whatever the stored status", LIB,
     "status: order.status,", "status: \"waiting\".to_owned(),"),
    ("leaves the payer out of the reply", LIB,
     "payer: order.payer.map(checksummed),", "payer: order.payer.map(|_| None::<String>).flatten(),"),
    ("leaves the app id out of the checkout link", LIB,
     "format!(\"{}/{}/{id}\", api.checkout_page_base, app.as_uuid())",
     "format!(\"{}/{id}\", api.checkout_page_base)"),
    # The message a wallet signs: each field the engine's own, each in the text.
    ("the nonce left out of the message", MESSAGE, "nonce = self.nonce.0,", "nonce = \"00000000\","),
    ("the chain id left out of the message", MESSAGE, "chain_id = self.chain_id,", "chain_id = 31337,"),
    ("the origin left out of the message", MESSAGE,
     "origin = self.origin,", "origin = \"https://engine.example\","),
    ("the issue time left out of the message", MESSAGE,
     "issued_at = self.issued_at.0,", "issued_at = \"2026-01-01T00:00:00Z\","),
    ("the expiry time left out of the message", MESSAGE,
     "expires_at = self.expires_at.0,", "expires_at = \"2026-01-01T00:15:00Z\","),
    ("the statement left out of the message", MESSAGE,
     "statement = self.statement.0,", "statement = \"Sign in.\","),
    ("the address left out of the message", MESSAGE,
     "address = self.address.to_checksum(None),", "address = \"0x0000000000000000000000000000000000000001\","),
    ("the address written in lower case, not EIP-55", MESSAGE,
     "address = self.address.to_checksum(None),", "address = format!(\"{:#x}\", self.address),"),
    ("the page URI left out of the message", MESSAGE, "uri = self.uri,", "uri = \"https://engine.example/\","),
    ("a statement may hold any character", MESSAGE,
     "text.bytes().all(allowed).then_some(Self(text))", "Some(Self(text)).filter(|_| allowed(b' '))"),
    ("a nonce shorter than EIP-4361 allows", MESSAGE, "text.len() >= MIN_NONCE_LEN", "!text.is_empty()"),
    ("the message's chain is not the engine's", PAGE,
     "chain_id: api.signer.deployment().chain_id.get(),", "chain_id: 1,"),
    ("a message from the client", PAGE, *client_message()),
    ("the message's version is 2", MESSAGE, 'const SIGN_IN_VERSION: &str = "1";', 'const SIGN_IN_VERSION: &str = "2";'),
    ("a statement may hold a carriage return", MESSAGE,
     STATEMENT_CHARACTERS, STATEMENT_CHARACTERS.replace(';="', ';=\\r"')),
    ("a statement may not hold a semicolon", MESSAGE, STATEMENT_CHARACTERS, STATEMENT_CHARACTERS.replace(",;=", ",=")),
    ("a nonce may hold any printable character", MESSAGE,
     "text.bytes().all(|b| b.is_ascii_alphanumeric())", "text.bytes().all(|b| b.is_ascii_graphic())"),
    ("the message's URI is the message route", PAGE,
     "uri: api.public_origin.join(PAGE_PATH),", "uri: api.public_origin.join(MESSAGE_PATH),"),
    ("the message's issue time is the page's expiry", PAGE,
     "issued_at: time(page.created_at)?,", "issued_at: time(page.expires_at)?,"),
    ("every page's statement is the registration's", PAGE, "let statement = if page.registration {", "let statement = if true {"),
    # The wallet proof.
    ("any nonzero EIP-1271 answer proves the wallet", PROOF,
     ERC1271_CHECK, ERC1271_CHECK.replace("bytes[..] == ERC1271_MAGIC_WORD[..]", "bytes.iter().any(|b| *b != 0)")),
    ("an EIP-1271 answer checked on its first four bytes", PROOF,
     ERC1271_CHECK, ERC1271_CHECK.replace("bytes[..] == ERC1271_MAGIC_WORD[..]",
                                          "bytes.starts_with(&ERC1271_MAGIC_WORD[..4])")),
    ("a reverting wallet contract proves itself", PROOF,
     "        CallAnswer::Returned(_) | CallAnswer::Reverted => Err(ProofError::NotProven),\n    }\n}",
     "        CallAnswer::Reverted => Ok(Proof::Contract),\n"
     "        CallAnswer::Returned(_) => Err(ProofError::NotProven),\n    }\n}"),
    ("any answer of the ERC-6492 validator proves the wallet", PROOF,
     "CallAnswer::Returned(bytes) if bytes[..] == VALIDATOR_VALID => Ok(Proof::Undeployed),",
     "CallAnswer::Returned(_) => Ok(Proof::Undeployed),"),
    ("an ERC-6492 signature checked as a wallet contract's", PROOF,
     "if signature.ends_with(ERC6492_SUFFIX.as_slice()) {", "if signature.is_empty() {"),
    ("any key's signature proves the address", PROOF, "if recovered == Some(address) {", "if recovered.is_some() {"),
    ("the message hashed without the EIP-191 prefix", PROOF,
     "let hash = eip191_hash_message(message.text());", "let hash = alloy_primitives::keccak256(message.text());"),
    ("an EIP-1271 answer of 32 bytes checked on its first four bytes", PROOF, ERC1271_CHECK,
     ERC1271_CHECK.replace("bytes[..] == ERC1271_MAGIC_WORD[..]",
                           "bytes.len() == 32 && bytes[..4] == ERC1271_MAGIC_WORD[..4]")),
    ("an EIP-1271 answer longer than the word proves when it starts with the word", PROOF, ERC1271_CHECK,
     ERC1271_CHECK.replace("bytes[..] == ERC1271_MAGIC_WORD[..]",
                           "bytes.len() >= 32 && bytes[..32] == ERC1271_MAGIC_WORD[..]")),
    ("an EIP-1271 answer with the magic value in its last four bytes proves too", PROOF, ERC1271_CHECK,
     ERC1271_CHECK.replace("bytes[..] == ERC1271_MAGIC_WORD[..]",
                           "bytes[..] == ERC1271_MAGIC_WORD[..] || (bytes.len() == 32 && bytes[28..] == ERC1271_MAGIC_WORD[..4])")),
    ("a validator answer of several bytes that starts with 1 proves", PROOF,
     VALIDATOR_CHECK, VALIDATOR_CHECK.replace("bytes[..] == VALIDATOR_VALID", "bytes.first() == Some(&1)")),
    ("a reverting validator proves the wallet", PROOF, VALIDATOR_BRANCH,
     "            " + VALIDATOR_CHECK + "\n"
     "            CallAnswer::Returned(_) => Err(ProofError::NotProven),\n"
     "            CallAnswer::Reverted => Ok(Proof::Undeployed),\n"),
    ("the key route skipped", PROOF, "if signature.len() == KEY_SIGNATURE_LEN {", "if false {"),
    ("the ERC-6492 suffix looked for at the start", PROOF,
     "if signature.ends_with(ERC6492_SUFFIX.as_slice()) {", "if signature.starts_with(ERC6492_SUFFIX.as_slice()) {"),
    ("the validator called at the address instead of run as init code", PROOF,
     "providers.call(message.chain_id, None, init.into())", "providers.call(message.chain_id, Some(address), init.into())"),
    ("the validator given a zero hash", PROOF,
     "(address, hash, Bytes::copy_from_slice(signature))",
     "(address, alloy_primitives::B256::ZERO, Bytes::copy_from_slice(signature))"),
    ("the EIP-1271 call sent to the zero address", PROOF,
     ".call(message.chain_id, Some(address), call.abi_encode().into())",
     ".call(message.chain_id, Some(alloy_primitives::Address::ZERO), call.abi_encode().into())"),
    ("one digit of the validator's init code changed", "src/wallet_proof/erc6492.rs",
     VALIDATOR_CODE, VALIDATOR_CODE.replace("91610124565b", "91610125565b")),
    ("the validator source skips the prepare call for a deployed wallet", "erc6492/ValidateSigOffchain.sol",
     "if (contractCodeLen == 0 || tryPrepare) {", "if (contractCodeLen == 0) {"),
    # The two node providers.
    ("one provider only", PROVIDERS,
     BOTH_ANSWERS, "        let primary = primary?;\n        let _ = secondary;\n        let secondary = primary.clone();\n"),
    ("a provider without an answer is skipped", PROVIDERS,
     BOTH_ANSWERS,
     "        let (primary, secondary) = match (primary, secondary) {\n"
     "            (Ok(a), Ok(b)) => (a, b),\n"
     "            (Ok(a), Err(_)) | (Err(_), Ok(a)) => (a.clone(), a),\n"
     "            (Err(e), Err(_)) => return Err(e),\n"
     "        };\n"),
    ("two answers pass on the primary's", PROVIDERS, "            return Err(ProofError::ProvidersDisagree);\n", ""),
    ("a provider on another chain is read", PROVIDERS,
     "            Ok((id, answer)) if id == chain_id => return Ok(answer),",
     "            Ok((_, answer)) => return Ok(answer),"),
    ("no time limit on a provider", PROVIDERS,
     "tokio::time::timeout(PROVIDER_CALL_TIMEOUT, self.read(request))",
     "tokio::time::timeout(Duration::MAX, self.read(request))"),
    ("a provider's error answer counted as a revert", PROVIDERS,
     "            Err(error) if reverted(&error) => CallAnswer::Reverted,\n            Err(_) => return Err(Failure::NoAnswer),",
     "            Err(_) => CallAnswer::Reverted,"),
    ("two equal endpoints accepted as two providers", PROVIDERS, "if primary == secondary {", "if false {"),
    ("the time limit holds the primary only", PROVIDERS,
     "let read = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, self.read(request))",
     "let limit = if self.name == ProviderName::Primary { PROVIDER_CALL_TIMEOUT } else { Duration::MAX };\n"
     "        let read = tokio::time::timeout(limit, self.read(request))"),
    ("the secondary's chain not compared", PROVIDERS,
     "Ok((id, answer)) if id == chain_id => return Ok(answer),",
     "Ok((id, answer)) if id == chain_id || self.name == ProviderName::Secondary => return Ok(answer),"),
    ("a revert told by its message only", PROVIDERS, REVERT_TEST, "payload.message.starts_with(REVERTED_MESSAGE)"),
    ("a revert told by its code only", PROVIDERS, REVERT_TEST, "payload.code == REVERTED_CODE"),
    ("the call run on the pending block", PROVIDERS, 'const LATEST: &str = "latest";', 'const LATEST: &str = "pending";'),
    ("the call run on the finalized block", PROVIDERS, 'const LATEST: &str = "latest";', 'const LATEST: &str = "finalized";'),
    ("the providers asked one after the other", PROVIDERS, BOTH_AT_ONCE,
     "        let primary = self.primary.call(chain_id, &request).await;\n"
     "        let secondary = self.secondary.call(chain_id, &request).await;\n"),
    ("two answers of one kind counted as agreement", PROVIDERS,
     "        if primary != secondary {",
     "        if std::mem::discriminant(&primary) != std::mem::discriminant(&secondary) {"),
    ("two answers that disagree logged whole", PROVIDERS,
     "                primary = %primary.logged(),\n                secondary = %secondary.logged(),\n",
     "                ?primary,\n                ?secondary,\n"),
    # A page works once, before its expiry by the database's clock, and in one transaction.
    ("the used mark outside the proof's transaction", PAGE,
     "        return Err(Refusal::PageUnavailable);\n    };\n    if contract_address(&mut tx, address).await? {",
     "        return Err(Refusal::PageUnavailable);\n    };\n    tx.commit().await?;\n"
     "    let mut tx = api.worker.begin().await?;\n    if contract_address(&mut tx, address).await? {"),
    ("expiry by the engine's read before the chain read, not the database's clock at the use", PAGE,
     USE_PAGE, USE_PAGE.replace(" AND expires_at > now()", "")),
    ("a page that works twice", PAGE,
     "\"UPDATE payout_pages SET used_at = now() \\", "\"UPDATE payout_pages SET used_at = used_at \\"),
    ("a used page taken when it is marked", PAGE, USE_PAGE, USE_PAGE.replace(" AND used_at IS NULL", "")),
    ("a used page still gives its message", PAGE, OPEN_PAGE, OPEN_PAGE.replace(" AND used_at IS NULL", "")),
    ("an expired page still gives its message", PAGE, OPEN_PAGE, OPEN_PAGE.replace(" AND expires_at > now()", "")),
    ("a used page refused unlike a missing one", PAGE,
     "    let Some((Db(app), registration)) = used else {\n        return Err(Refusal::PageUnavailable);",
     "    let Some((Db(app), registration)) = used else {\n        return Err(Refusal::WalletNotProven);"),
    ("a change page inserts an app and a registration page changes one", PAGE,
     "RETURNING app_id, name IS NOT NULL\",", "RETURNING app_id, name IS NULL\","),
    ("the proof writes through honist_http", PAGE,
     PROOF_TRANSACTION, PROOF_TRANSACTION.replace("api.worker.begin()", "api.pool.begin(page.app)")),
    ("the page mark ignores which page", PAGE, USE_PAGE, USE_PAGE.replace("WHERE token_hash = $1 AND", "WHERE (token_hash = $1 OR true) AND")),
    ("the page lookup ignores which page", PAGE, OPEN_PAGE, OPEN_PAGE.replace("WHERE token_hash = $1 AND", "WHERE (token_hash = $1 OR true) AND")),
    ("a refused wallet leaves the page used", PAGE,
     "    if contract_address(&mut tx, address).await? {\n        return Err(Refusal::PayoutWalletRefused);",
     "    if contract_address(&mut tx, address).await? {\n        tx.commit().await?;\n        return Err(Refusal::PayoutWalletRefused);"),
    ("a refusal of two disagreeing providers is wallet_not_proven", PAGE, REFUSAL_OF_PROVIDERS,
     "        ProofError::ProvidersDisagree => Refusal::WalletNotProven,\n"
     "        ProofError::ProviderUnavailable(_) => Refusal::ProvidersUnavailable,\n"),
    ("a refusal of a silent provider is wallet_not_proven", PAGE, REFUSAL_OF_PROVIDERS,
     "        ProofError::ProvidersDisagree => Refusal::ProvidersUnavailable,\n"
     "        ProofError::ProviderUnavailable(_) => Refusal::WalletNotProven,\n"),
    # The payout wallet and the app's row.
    ("a token accepted as a payout wallet", PAGE,
     "    if contract_address(&mut tx, address).await? {", "    if false && contract_address(&mut tx, address).await? {"),
    ("a checkout contract accepted as a payout wallet", PAGE,
     "\"SELECT EXISTS (SELECT 1 FROM checkout_contracts WHERE address = $1) \\",
     "\"SELECT EXISTS (SELECT 1 FROM checkout_contracts WHERE address = $1 AND false) \\"),
    ("the payout wallet's proven time kept", PAGE,
     "\"UPDATE apps SET payout_wallet = $2, payout_wallet_proven_at = now() WHERE id = $1\",",
     "\"UPDATE apps SET payout_wallet = $2 WHERE id = $1\","),
    ("the app row inserted before the proof", OPERATOR, REGISTRATION_INSERT, EARLY_APP),
    ("the order route writes the payout wallet", LIB,
     "    let receiver = store::payout_wallet(&mut reads, app).await?;",
     "    let receiver = store::payout_wallet(&mut reads, app).await?;\n"
     "    sqlx::query(\"UPDATE apps SET payout_wallet = payout_wallet WHERE id = $1\")\n"
     "        .bind(honist_db::Db(app))\n        .execute(&mut *reads)\n        .await?;"),
    ("a payout change sets the wallet of every app", PAGE,
     SET_WALLET, SET_WALLET.replace("WHERE id = $1", "WHERE true OR id = $1").replace("!= 1 {", "== 0 {")),
    ("a registration inserts an app for every registration page", PAGE,
     INSERT_APP, INSERT_APP.replace("WHERE token_hash = $1", "WHERE token_hash = $1 OR name IS NOT NULL")
     .replace("!= 1 {", "== 0 {")),
    ("a token of another chain accepted as a payout wallet", PAGE,
     "OR EXISTS (SELECT 1 FROM tokens WHERE address = $1)",
     "OR EXISTS (SELECT 1 FROM tokens WHERE address = $1 AND chain_id = 31337)"),
    ("a retired checkout contract accepted as a payout wallet", PAGE,
     "SELECT 1 FROM checkout_contracts WHERE address = $1)",
     "SELECT 1 FROM checkout_contracts WHERE address = $1 AND retired_at IS NULL)"),
    ("the reply's wallet in lower case", PAGE,
     "payout_wallet: address.to_checksum(None),", 'payout_wallet: format!("{address:#x}"),'),
    # The nonce: one-way from the page token.
    ("the nonce is part of the token's stored hash", PAGE, "        .chain_update(NONCE_DOMAIN)\n", ""),
    ("every page has one nonce", PAGE, "        .chain_update(token.as_bytes())\n", ""),
    ("a page token of 128 bits", PAGE, "const TOKEN_BYTES: usize = 32;", "const TOKEN_BYTES: usize = 16;"),
    ("a nonce of 8 hex digits", PAGE, "const NONCE_BYTES: usize = 16;", "const NONCE_BYTES: usize = 4;"),
    # The operator's functions.
    ("the webhook URL check left out", OPERATOR,
     "    if !https_or_loopback(&webhook_url) {", "    if false && !https_or_loopback(&webhook_url) {"),
    ("http accepted to any host", ORIGIN, "        HTTP => match url.host() {", "        HTTP => true || match url.host() {"),
    ("the webhook secret sealed for another app", OPERATOR,
     "new_webhook_secret(secret_key, app_id)?", "new_webhook_secret(secret_key, AppId::from_uuid(Uuid::nil()))?"),
    ("the webhook secret stored in the clear", OPERATOR,
     ".bind(&sealed.ciphertext)", ".bind(webhook_secret.reveal().as_bytes().to_vec())"),
    ("the page lives a day", OPERATOR,
     "created_at + $3 * interval '1 second', $4", "created_at + $3 * interval '1 day', $4"),
    ("a page may live for zero seconds", OPERATOR, LIFETIME_BOUNDS, LIFETIME_BOUNDS.replace("seconds > 0", "seconds >= 0")),
    ("a page may live longer than a day", OPERATOR, LIFETIME_BOUNDS, LIFETIME_BOUNDS.replace(" && lifetime <= MAX_PAGE_LIFETIME", "")),
    ("a host that ends in localhost is loopback", ORIGIN,
     "name.eq_ignore_ascii_case(LOCALHOST)", "name.ends_with(LOCALHOST)"),
    ("0.0.0.0 is loopback", ORIGIN,
     "Some(Host::Ipv4(ip)) => ip.is_loopback(),", "Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),"),
    ("the public origin may carry a path", ORIGIN, 'url.path() == "/"', "true"),
    ("the public origin may carry a user name", ORIGIN, "url.username().is_empty()", "true"),
    ("the public origin may carry a query", ORIGIN, "&& url.query().is_none()\n", "\n"),
    ("the public origin may carry a fragment", ORIGIN, "&& url.fragment().is_none();", ";"),
    # Secrets out of logs and Debug output, and the page out of frames.
    ("the page token logged", PAGE,
     "        payout_wallet = %address,\n", "        payout_wallet = %address,\n        page = %body.page,\n"),
    ("the page address shown in Debug", PAGE, "f.write_str(\"PageAddress(..)\")", "f.write_str(&self.0)"),
    ("the page can be framed", PAGE, "            (X_FRAME_OPTIONS, \"DENY\"),\n", ""),
    ("the page address puts the token in the query", PAGE,
     'Self(format!("{}#{}", origin.join(PAGE_PATH), token.0))', 'Self(format!("{}?{}", origin.join(PAGE_PATH), token.0))'),
    ("the page may be cached", PAGE, '(CACHE_CONTROL, "no-store"),', '(CACHE_CONTROL, "no-cache"),'),
    ("the page sends no nosniff header", PAGE, '            (X_CONTENT_TYPE_OPTIONS, "nosniff"),\n', ""),
    ("the page policy lets any source in", PAGE, "default-src 'none';", "default-src *;"),
    ("the page may connect anywhere", PAGE, "connect-src 'self';", "connect-src *;"),
    ("the page sends its address as referrer", PAGE, '(REFERRER_POLICY, "no-referrer"),', '(REFERRER_POLICY, "origin"),'),
    ("the page token logged when no page has it", PAGE, PAGE_LOOKUP,
     "    if page.is_none() {\n        tracing::warn!(page = %token, \"no payout page has this token\");\n    }\n" + PAGE_LOOKUP),
    # The bodies of the payout page routes.
    ("the message route reads up to the proof route's bound", PAGE, MESSAGE_BODY, PROOF_BODY),
    ("the proof route reads one byte more than its bound", PAGE, PROOF_BODY, "        MAX_PROOF_BODY_BYTES + 1,\n"),
    ("a payout page route reads a body of any length", PAGE, "to_bytes(body, limit)", "to_bytes(body, usize::MAX)"),
    ("the message route takes fields it does not know", PAGE,
     "#[serde(deny_unknown_fields)]\nstruct MessageBody {", "struct MessageBody {"),
    ("the proof route takes fields it does not know", PAGE,
     "#[serde(deny_unknown_fields)]\nstruct ProofBody {", "struct ProofBody {"),
]]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def run(command: list[str], cwd: Path, env: dict[str, str], timeout: int | None = None):
    return subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)


def copy_workspace():
    shutil.rmtree(COPY, ignore_errors=True)
    COPY.mkdir(parents=True)
    for name in COPIED_FILES:
        shutil.copy(REPO / name, COPY / name)
    for directory in COPIED_DIRECTORIES:
        shutil.copytree(REPO / directory, COPY / directory, copy_function=shutil.copy,
                        ignore=shutil.ignore_patterns("target"))


def build(env: dict[str, str]) -> tuple[str | None, str]:
    """Builds the API test binary in the copy. Returns its path, or None and the compiler's
    output."""
    result = run(["cargo", "test", "-p", "honist-api", "--test", "api", "--no-run", "--locked",
                  "--message-format=json"], COPY, env)
    if result.returncode != 0:
        return None, result.stderr + "\n".join(
            json.loads(line).get("message", {}).get("rendered") or ""
            for line in result.stdout.splitlines() if line.startswith("{"))
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if (message.get("reason") == "compiler-artifact" and message.get("executable")
                and message["target"]["name"] == "api"):
            return message["executable"], ""
    return None, "cargo built no api test binary"


@dataclass
class TestRun:
    failed: list[str]
    output: str
    # Why the run says nothing about the wrong version, when it does not.
    problem: str = ""


def run_tests(binary: str, env: dict[str, str]) -> TestRun:
    for _ in range(INFRA_ATTEMPTS):
        try:
            result = run([binary], COPY / CRATE, env, RUN_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired as timeout:
            return TestRun([], str(timeout.stdout or ""), f"timed out after {RUN_TIMEOUT_SECONDS} s")
        output = result.stdout + result.stderr
        failed = FAILED_LINE.findall(output)
        if failed and INFRA_ERROR.search(output):
            continue
        if result.returncode != 0 and not failed:
            return TestRun([], output, f"exit {result.returncode} with no failing test")
        return TestRun(failed, output)
    return TestRun([], output, "the test server failed twice")


def check_mutants_apply(originals: dict[str, bytes]):
    names = [mutant.name for mutant in MUTANTS]
    if len(set(names)) != len(names):
        sys.exit(f"mutant names repeat: {sorted({n for n in names if names.count(n) > 1})}")
    for mutant in MUTANTS:
        text = originals[mutant.file].decode()
        count = text.count(mutant.old)
        if count != 1:
            sys.exit(f"{mutant.name}: {mutant.file} holds {count} copies of {mutant.old!r}, not one")
        if mutant.old == mutant.new:
            sys.exit(f"{mutant.name}: the edit changes nothing")


def main():
    started = time.monotonic()
    if not os.environ.get(DATABASE_URL_VAR):
        sys.exit(f"{DATABASE_URL_VAR} is not set: run `just check-api-mutants`, which starts `db-up`")
    words = sys.argv[1:]
    selected = [m for m in MUTANTS if not words or any(word in m.name for word in words)]
    if not selected:
        sys.exit(f"no mutant name holds any of: {words}")
    files = sorted({mutant.file for mutant in MUTANTS})
    originals = {file: (REPO / CRATE / file).read_bytes() for file in files}
    check_mutants_apply(originals)

    shutil.rmtree(LOG_DIR, ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    copy_workspace()
    env = dict(os.environ, CARGO_TARGET_DIR=str(CARGO_TARGET))

    # Control: the unchanged copy builds and passes.
    binary, errors = build(env)
    if binary is None:
        sys.exit(f"the unchanged copy does not build:\n{errors[-BUILD_ERROR_TAIL:]}")
    control = run_tests(binary, env)
    if control.failed or control.problem or "test result: ok" not in control.output:
        sys.exit(f"the unchanged copy fails its tests:\n{control.output[-BUILD_ERROR_TAIL:]}")
    print(f"control (unchanged): the API tests pass; {len(selected)} wrong versions to run")

    rows, survivors, problems = [], [], []
    for index, mutant in enumerate(selected, 1):
        path = COPY / CRATE / mutant.file
        original = originals[mutant.file]
        if sha256(path.read_bytes()) != sha256(original):
            sys.exit(f"{mutant.file} is not the original before {mutant.name!r}")
        log = [f"=== {mutant.name}\n--- {mutant.file}: {mutant.old!r} -> {mutant.new!r}"]
        try:
            path.write_bytes(original.decode().replace(mutant.old, mutant.new).encode())
            binary, errors = build(env)
            if binary is None:
                status, failed = "PROBLEM: does not build", []
                log.append(errors)
                problems.append(mutant.name)
            else:
                tests = run_tests(binary, env)
                failed = tests.failed
                log.append(tests.output)
                if tests.problem:
                    status = f"PROBLEM: {tests.problem}"
                    problems.append(mutant.name)
                elif failed:
                    status = "CAUGHT"
                else:
                    status = "NOT CAUGHT"
                    survivors.append(mutant.name)
        finally:
            path.write_bytes(original)
            (LOG_DIR / f"{index:02d}.log").write_text("\n".join(log))
        if sha256(path.read_bytes()) != sha256(original):
            sys.exit(f"restoring {mutant.file} after {mutant.name!r} left it changed")
        shown = ", ".join(failed[:FAILURE_NAMES_SHOWN]) + (" ..." if len(failed) > FAILURE_NAMES_SHOWN else "")
        print(f"{index:02d} {status:<10} {mutant.name} | {len(failed)} failing: {shown}")
        rows.append("\t".join([f"{index:02d}", mutant.name, mutant.file, status, str(len(failed)), ", ".join(failed)]))

    (WORK / "results.tsv").write_text(
        "\t".join(["#", "wrong version", "file", "result", "failing tests", "names"]) + "\n"
        + "\n".join(rows) + "\n")
    for file in files:
        if sha256((COPY / CRATE / file).read_bytes()) != sha256(originals[file]):
            sys.exit(f"{file} differs from the original at the end")
    caught = len(selected) - len(survivors) - len(problems)
    print(f"\n{caught} of {len(selected)} wrong versions caught; every file restored; "
          f"took {time.monotonic() - started:.0f} s")
    if survivors:
        print("NOT CAUGHT: " + "; ".join(survivors))
    if problems:
        print("PROBLEM: " + "; ".join(problems))
    sys.exit(1 if survivors or problems else 0)


if __name__ == "__main__":
    main()
