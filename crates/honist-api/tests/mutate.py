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
provider's word, a payout page or a link page that works twice or after its expiry, a payout
change page that works after a newer payout change of its app, a used mark outside the proof's
transaction, a link without its `wallet_linked` message or a message without its link, a link
route on the worker role, a send signed for a wallet other than the receiving user's current link,
a send's transaction held open while the signer signs, a relink during a send answered with
another code or with the signature, a body read past its limit, a secret in a log line, a public
route that takes no place among its 16, a page proof past its tenth attempt or with its count
rolled back, a kept receiver check answered for another block, and so on. MUTANTS below lists
them, each with what it gets wrong.
`just check-api-mutants` runs this script, after tests/pages/mutate.js, which holds the wrong
versions of the link page's and the payout page's scripts.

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
when at least one test fails; a wrong version that names its tests is caught only when one of them
fails, so the catch comes from an assertion about what it breaks.

Before the first wrong version, the unchanged copy must build and pass. The exit status is 0 only
when every wrong version builds and is caught and every file is restored. Logs and results.tsv go
to target/api-mutants.
"""

import hashlib
import json
import os
import re
import shutil
import signal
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
# The checkout page, which the API embeds and its tests run under Node and in Chrome, and the
# checkout contract's dependencies and settings, which the page's browser tests build it with.
COPIED_DIRECTORIES += ["checkout-page", "contracts/dependencies"]
CONTRACT_SETTINGS = "contracts/foundry.toml"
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
LINK = "src/link_page/mod.rs"
TRANSACTION = "src/transaction.rs"
CHECKOUT_ROUTES = "src/checkout_page/mod.rs"
PUBLIC = "src/public.rs"
# The checkout page's own files sit outside the crate, at the workspace root.
PAGE_DIR = "../../checkout-page/"
PAGE_CHECKOUT = PAGE_DIR + "checkout.mjs"
PAGE_MAIN = PAGE_DIR + "main.mjs"
PAGE_AMOUNT = PAGE_DIR + "amount.mjs"
PAGE_KECCAK = PAGE_DIR + "keccak.mjs"
PAGE_EIP712 = PAGE_DIR + "eip712.mjs"
PAGE_WALLETS = PAGE_DIR + "wallets.mjs"
PAGE_RPC = PAGE_DIR + "rpc.mjs"
PAGE_ABI = PAGE_DIR + "abi.mjs"
PAGE_LINK = PAGE_DIR + "link.mjs"
PAGE_WALLETCONNECT = PAGE_DIR + "walletconnect.mjs"

# The proof route's body and its wallet proof, from the end of `ProofBody` to the proof's check.
PROOF_ROUTE_START = "    signature: String,\n}\n\n#[derive(Serialize)]\nstruct ProofReply {"
PROOF_CHECK = ("    prove(&api.providers, &message, &signature)\n"
               "        .await\n"
               "        .map_err(proof_refusal)?;\n")


def client_message(file: str = PAGE) -> tuple[str, str]:
    """The proof route of `file` with a `message` field the client may send: the engine checks
    the signature over the client's text when the signature recovers to the address."""
    text = (REPO / CRATE / file).read_text()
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
OPEN_PAGE = ("WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \\\n"
             "             AND proof_attempts < $2\",")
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
# The end of the proof route's page lookup, where the page token is in scope and the row may be
# missing.
COUNT_ATTEMPT_END = "    open_row(page)\n}\n\n/// Gives back the proof attempt"
PAGE_SECRET_LOGS = "payout_pages::no_reply_header_or_log_line_holds_a_page_secret"
MESSAGE_BODY = "        MAX_MESSAGE_BODY_BYTES,\n"
PROOF_BODY = "        MAX_PROOF_BODY_BYTES,\n"
LIFETIME_BOUNDS = "(MIN_PAGE_LIFETIME..=MAX_PAGE_LIFETIME).contains(&lifetime)"
VALIDATOR_CODE = '"608060405234801561001057600080fd5b50604051610d65380380610d6583398101604081905261002f91610124565b"'

# A link page's use in the proof's transaction, and its read in the message and proof routes.
USE_LINK_PAGE = ("WHERE token_hash = $1 AND app_id = $2 AND used_at IS NULL AND expires_at > now() \\\n"
                 "         RETURNING user_id")
OPEN_LINK_PAGE = ("WHERE token_hash = $1 AND app_id = $2 AND used_at IS NULL AND expires_at > now() \\\n"
                  "             AND proof_attempts < $3\",")
# The link proof's transaction, which begins once the wallet proof has passed.
LINK_WRITE = "    let mut tx = api.pool.begin(app).await?;\n    let linked = link("
# The message route's read of its page.
LINK_MESSAGE_READ = ("    let mut tx = api.pool.begin(app).await?;\n"
                     "    let page = open_page(&mut tx, app, &body.page).await;\n"
                     "    let page = roll_back(tx, page).await?;\n"
                     "    let message = sign_in_message(&api, app, &body.page, &page, address)?;\n"
                     "    Ok(Json(MessageReply {")


def server_clock_expiry() -> tuple[str, str]:
    """The link proof checks the page's expiry it read before the chain read against the server's
    clock, and its write no longer checks the expiry by the database's clock."""
    text = (REPO / CRATE / LINK).read_text()
    start = text.index(PROOF_CHECK)
    end = text.index(USE_LINK_PAGE, start) + len(USE_LINK_PAGE)
    old = text[start:end]
    new = old.replace(PROOF_CHECK, PROOF_CHECK + (
        "    let now = std::time::SystemTime::now()\n"
        "        .duration_since(std::time::UNIX_EPOCH)\n"
        "        .unwrap()\n"
        "        .as_secs() as i64;\n"
        "    if page.expires_at <= now {\n"
        "        return Err(Refusal::LinkPageUnavailable);\n"
        "    }\n"), 1).replace(" AND expires_at > now()", "")
    return old, new


LINK_UPSERT_START = "\"INSERT INTO wallet_links (app_id, user_id, address, proven_at) \\\n"
LINK_UPSERT_END = "to_char(clock_timestamp() AT TIME ZONE 'UTC', $4)\","


def message_without_link() -> tuple[str, str]:
    """The link proof reads the user's current link and the clock in place of the upsert, so it
    writes the message and leaves the link as it was."""
    text = (REPO / CRATE / LINK).read_text()
    start = text.index(LINK_UPSERT_START)
    end = text.index(LINK_UPSERT_END, start) + len(LINK_UPSERT_END)
    new = ("\"WITH input AS (SELECT $1::uuid AS app_id, $2::text AS user_id, $3::bytea AS address) \\\n"
           "             SELECT (SELECT w.address FROM wallet_links w, input i \\\n"
           "                     WHERE w.app_id = i.app_id AND w.user_id = i.user_id), \\\n"
           "                 to_char(clock_timestamp() AT TIME ZONE 'UTC', $4), \\\n"
           "                 to_char(clock_timestamp() AT TIME ZONE 'UTC', $4) FROM input\",")
    return text[start:end], new


def old_address_from_snapshot() -> tuple[str, str]:
    """The relink reads the user's old address in a CTE, at the upsert's snapshot, before the
    upsert waits for the link row's lock, so a link committed during that wait goes unseen."""
    text = (REPO / CRATE / LINK).read_text()
    start = text.index(LINK_UPSERT_START)
    end = text.index(LINK_UPSERT_END, start) + len(LINK_UPSERT_END)
    old = text[start:end]
    new = old.replace(
        "\"INSERT INTO wallet_links",
        "\"WITH prior AS (SELECT address FROM wallet_links WHERE app_id = $1 AND user_id = $2) \\\n"
        "             INSERT INTO wallet_links", 1).replace(
        "RETURNING old.address,", "RETURNING (SELECT address FROM prior),", 1)
    return old, new


# The link proof's chain read, then the begin of the link's transaction.
CHAIN_READ_THEN_WRITE = ("    let message = sign_in_message(&api, app, &body.page, &page, address)?;\n"
                         + PROOF_CHECK + "\n    let mut tx = api.pool.begin(app).await?;\n")


# The read-back of the order a request id names, right after the insert.
READ_BACK = ("    let stored = match insert_and_read_back(&mut insert, &new_order, order.chain_id).await {\n"
             "        Ok(stored) => stored,\n"
             "        Err(refusal) => return roll_back(insert, Err(refusal)).await,\n"
             "    };\n")


def read_back_then(line: str) -> str:
    """The read-back with `line` after it, which overwrites a field of the order read back."""
    return READ_BACK.replace("let stored", "let mut stored") + line


# The commit of the order's insert.
COMMIT = ("    insert\n"
          "        .commit()\n"
          "        .await\n"
          "        .map_err(|error| insert_refusal(&order.kind, error))?;\n")
# The answer to the database's refusal of the order's insert.
INSERT_REFUSED = "        .await\n        .map_err(|error| insert_refusal(order.kind, error))?;\n"
# A send's read of its receiving user's link.
LINK_READ = ("        OrderKind::Send { receiving_user_id } => store::wallet_link(reads, app, receiving_user_id)\n"
             "            .await?\n")


# The answer to an insert's refusal, in the read-back's match.
INSERT_ANSWER = "        Err(refusal) => return roll_back(insert, Err(refusal)).await,\n"


def signed_reply_after_refusal() -> tuple[str, str]:
    """A send the database refused for a changed link replies with its signed terms as if the
    order were stored: the insert's refusal is ignored, and the signature leaves."""
    new = READ_BACK.replace(INSERT_ANSWER, (
        "        Err(Refusal::WalletLinkChanged) => {\n"
        "            let terms = signed.terms();\n"
        "            let stored = StoredOrder {\n"
        "                id: terms.order_id,\n"
        "                kind: order.kind.label().to_owned(),\n"
        "                user_id: order.user_id.as_str().to_owned(),\n"
        "                receiving_user_id: order.kind.receiving_user_id().map(|u| u.as_str().to_owned()),\n"
        "                token_chain_id: order.chain_id,\n"
        "                token: terms.token.get(),\n"
        "                amount: terms.amount,\n"
        "                receiver: terms.receiver.get(),\n"
        "                deadline: terms.deadline,\n"
        "                status: \"waiting\".to_owned(),\n"
        "                request_id: request_id.as_str().to_owned(),\n"
        "                request_hash,\n"
        "                contract_chain_id: contract.deployment.chain_id,\n"
        "                contract: contract.deployment.contract,\n"
        "                signature: signed.signature().to_vec(),\n"
        "                payer: None,\n"
        "                created_at: 0,\n"
        "            };\n"
        "            return created(&api, app, stored, request_hash);\n"
        "        }\n" + INSERT_ANSWER), 1)
    return READ_BACK, new


def refused_request_id_kept() -> tuple[str, str]:
    """A send the database refused for a changed link keeps its request id: every later request
    of the app with that id is refused as a reused id."""
    new = ("    static REFUSED: std::sync::Mutex<Vec<(Uuid, String)>> = std::sync::Mutex::new(Vec::new());\n"
           "    let refused_key = (app.as_uuid(), request_id.as_str().to_owned());\n"
           "    if REFUSED.lock().unwrap().contains(&refused_key) {\n"
           "        return Err(Refusal::RequestIdReused);\n"
           "    }\n"
           + READ_BACK.replace(INSERT_ANSWER, (
               "        Err(refusal) => {\n"
               "            if matches!(refusal, Refusal::WalletLinkChanged) {\n"
               "                REFUSED.lock().unwrap().push(refused_key.clone());\n"
               "            }\n"
               "            return roll_back(insert, Err(refusal)).await;\n"
               "        }\n"), 1))
    return READ_BACK, new


# The tests that end every transaction before the reply, with the pools' release gate shut.
API_KEY_ROUTES = "transactions::every_api_key_route_ends_its_transactions_before_it_replies"
INSERT_AFTER_SIGNING = "transactions::an_insert_refused_after_signing_ends_its_transaction_before_the_reply"
PAGE_ROUTES = "transactions::every_page_route_ends_its_transactions_before_it_replies"
OPERATOR_FUNCTIONS = "transactions::an_operator_function_ends_its_transaction_before_it_returns"
CHECKOUT_PAGE_ROUTES = "transactions::every_checkout_page_route_ends_its_transactions_before_it_replies"
# A payout change's lock on its app, its closing of the app's open change pages, and its new page,
# in operator.rs, one after the other.
CHANGE_PAGE_LOCK = ('    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(\'payout_pages\'), hashtext($1::uuid::text))")\n'
                    "        .bind(Db(app))\n"
                    "        .execute(&mut **tx)\n"
                    "        .await?;\n")
CLOSE_CHANGE_PAGES = ("    sqlx::query(\n"
                      '        "UPDATE payout_pages SET used_at = now() \\\n'
                      '         WHERE app_id = $1 AND name IS NULL AND used_at IS NULL AND expires_at > now()",\n'
                      "    )\n"
                      "    .bind(Db(app))\n"
                      "    .execute(&mut **tx)\n"
                      "    .await?;\n")
INSERT_CHANGE_PAGE = ("    let inserted = sqlx::query(\n"
                      '        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at) \\\n'
                      "         SELECT $1, apps.id, created_at, created_at + $3 * interval '1 second' \\\n"
                      "         FROM apps, date_trunc('second', now()) AS created_at \\\n"
                      '         WHERE apps.id = $2",\n'
                      "    )\n"
                      "    .bind(Db(token.hash()))\n"
                      "    .bind(Db(app))\n"
                      "    .bind(seconds)\n"
                      "    .execute(&mut **tx)\n"
                      "    .await?;\n")
# The tests of a payout change's closing of older change pages.
OLDER_CHANGE_PAGES = "payout_pages::a_payout_change_closes_the_older_change_pages_of_its_app"
REGISTRATION_PAGE_KEPT = "payout_pages::a_payout_change_leaves_a_registration_page_of_its_app_id_open"
CHANGES_AT_ONE_MOMENT = "payout_pages::two_payout_changes_at_one_moment_leave_one_open_page"
FAILED_CHANGE = "payout_pages::a_payout_change_that_fails_leaves_the_older_page_open"
# The end of the read's transaction in the checkout page's order route and receiver route.
CHECKOUT_ORDER_END = "    let row = roll_back(tx, row).await?;\n"
CHECKOUT_RECEIVER_END = "    let read = roll_back(tx, read).await?;\n"
# A read of a page and its end, in each page route, and the line after it.
PAYOUT_READ = "    let page = open_page(&mut tx, &body.page).await;\n    let page = roll_back(tx, page).await?;\n"
PAYOUT_READ_DROPPED = "    let page = open_page(&mut tx, &body.page).await?;\n    tx.rollback().await?;\n"
LINK_READ_ENDED = "    let page = open_page(&mut tx, app, &body.page).await;\n    let page = roll_back(tx, page).await?;\n"
LINK_READ_DROPPED = "    let page = open_page(&mut tx, app, &body.page).await?;\n    tx.rollback().await?;\n"
MESSAGE_REPLY = "    Ok(Json(MessageReply {"
PROOF_CALL = "    prove(&api.providers, &message, &signature)"
PAYOUT_SIGN_IN = "    let message = sign_in_message(&api, &body.page, &page, address)?;\n"
LINK_SIGN_IN = "    let message = sign_in_message(&api, app, &body.page, &page, address)?;\n"
# A proof's count of its attempt, committed before the chain read, on each page.
PAYOUT_COUNT = ("    let page = count_attempt(&mut tx, &body.page).await;\n"
                "    let page = commit_or_roll_back(tx, page).await?;\n")
PAYOUT_COUNT_DROPPED = "    let page = count_attempt(&mut tx, &body.page).await?;\n    tx.commit().await?;\n"
LINK_COUNT = ("    let page = count_attempt(&mut tx, app, &body.page).await;\n"
              "    let page = commit_or_roll_back(tx, page).await?;\n")
LINK_COUNT_DROPPED = "    let page = count_attempt(&mut tx, app, &body.page).await?;\n    tx.commit().await?;\n"
# The proof's last transaction on each page, and its give-back of the attempt after a fault.
PAYOUT_USED = "    let used = commit_or_roll_back(tx, used).await;\n"
PAYOUT_GIVE_BACK = ("    if matches!(used, Err(Refusal::Internal)) {\n"
                    "        give_back_attempt(&api, &body.page).await;\n")
LINK_LINKED = "    let linked = commit_or_roll_back(tx, linked).await;\n"
LINK_GIVE_BACK = ("    if matches!(linked, Err(Refusal::Internal)) {\n"
                  "        give_back_attempt(&api, app, &body.page).await;\n")
# The count's condition in each page's `count_attempt`.
PAYOUT_COUNT_WHERE = ("         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \\\n"
                      "             AND proof_attempts < $2 \\\n")
LINK_COUNT_WHERE = ("         WHERE token_hash = $1 AND app_id = $2 AND used_at IS NULL AND expires_at > now() \\\n"
                    "             AND proof_attempts < $3 \\\n")
# The tests of the proof attempts.
PAYOUT_ATTEMPTS = "payout_pages::a_page_takes_ten_proofs_and_answers_the_eleventh_as_an_expired_page"
PAYOUT_LAST_ATTEMPT = "payout_pages::two_proofs_at_one_moment_never_both_take_the_last_attempt"
PAYOUT_GIVEN_BACK = "payout_pages::a_fault_of_the_engine_gives_the_proof_attempt_back"
LINK_ATTEMPTS = "link_pages::a_link_page_takes_ten_proofs_and_answers_the_eleventh_as_an_expired_page"
LINK_LAST_ATTEMPT = "link_pages::two_proofs_of_a_link_page_at_one_moment_never_both_take_the_last_attempt"
LINK_GIVEN_BACK = "link_pages::a_fault_of_the_engine_gives_the_link_pages_proof_attempt_back"
NO_LIVE_PAGE = "payout_pages::a_proof_without_a_live_page_reaches_no_provider_and_keeps_no_connection"
# The tests of the public routes' limit and of the kept receiver checks.
PUBLIC_LIMIT = "public_routes::a_public_request_past_the_last_place_is_refused_at_once_until_a_place_frees"
ONE_CHECK_PER_BLOCK = "checkout_page::routes::a_receiver_check_is_signed_once_per_order_and_block"
KEPT_CHECKS_BOUND = "checkout_page::tests::the_kept_receiver_checks_are_bounded_and_the_oldest_goes_first"

# The bounds written out in tests/api/bounds.rs.
BODY_BOUNDS = "bounds::a_payout_page_route_reads_exactly_1024_or_65536_bytes"
DAY_BOUND = "bounds::a_payout_page_lives_at_most_86400_seconds"
SHOWN_ANSWER = "bounds::a_disagreement_shows_the_length_and_the_first_256_bytes_of_each_answer"
NO_DISAGREEMENT = "bounds::providers_that_agree_write_no_disagreement_warning"
WARN_CALL = ("        if primary != secondary {\n"
             "            tracing::warn!(\n"
             "                primary = %primary.logged(),\n"
             "                secondary = %secondary.logged(),\n"
             "                \"the node providers gave two answers to one wallet proof call\"\n"
             "            );\n")
WARN_ONLY = WARN_CALL.split("        if primary != secondary {\n", 1)[1]
# The warning written before the comparison, for every call.
WARN_ALWAYS = ("        tracing::warn!(\n"
               "            primary = %primary.logged(),\n"
               "            secondary = %secondary.logged(),\n"
               "            \"the node providers gave two answers to one wallet proof call\"\n"
               "        );\n"
               "        if primary != secondary {\n")

# The newest block's age and its bound, in the reads of a new order.
STALE_BOUND = ("    if block.age > MAX_NEWEST_BLOCK_AGE {\n"
               "        return Err(Refusal::ChainReaderBehind);\n"
               "    }\n")
MAX_AGE = "const MAX_NEWEST_BLOCK_AGE: Duration = Duration::from_secs(30);"
AGE_SQL = "greatest(extract(epoch FROM clock_timestamp()) - block_time, 0)::float8"
FRESH_BLOCK = "chain_reader::a_purchase_and_a_send_are_signed_while_the_newest_block_is_20_seconds_old"
STALE_BLOCK = "chain_reader::a_purchase_and_a_send_are_refused_unsigned_while_the_newest_block_is_31_seconds_old"
STORED_ORDER = "chain_reader::a_stored_order_is_returned_while_the_newest_block_is_31_seconds_old"
AHEAD_BLOCK = "chain_reader::a_block_ahead_of_the_databases_clock_is_no_time_old"
SIGNING = "    let signed = api.signer.sign_order(terms).await.map_err(sign_refusal)?;\n"
STORED_READ = ("    if let Some(stored) = store::order_by_request_id(reads, app, request_id).await? {\n"
               "        return Ok(Read::Stored(stored));\n    }\n")


def stale_refusal_after_signing() -> tuple[str, str]:
    """The check of the newest block's age runs after the signer signed, not in the reads."""
    text = (REPO / CRATE / LIB).read_text()
    start = text.index(SIGNING)
    end = text.index(STALE_BOUND, start) + len(STALE_BOUND)
    old = text[start:end]
    return old, old.replace(STALE_BOUND, "", 1).replace(SIGNING, SIGNING + STALE_BOUND, 1)


# The second check of the newest block's age, in the insert's transaction after the read-back, and
# the tests of that check.
OWN_ROW = "    if stored.id == order.signed.terms().order_id {\n"
SECOND_CHECK = (OWN_ROW
                + "        let newest = store::newest_block(insert, chain_id)\n"
                  "            .await?\n"
                  "            .ok_or(Refusal::NoBlock)?;\n"
                  "        if newest.age > MAX_NEWEST_BLOCK_AGE {\n"
                  "            return Err(Refusal::ChainReaderBehind);\n"
                  "        }\n"
                  "    }\n")
INSERT_CALL = "    store::insert_order(insert, order)\n" + INSERT_REFUSED
AGED_WHILE_SIGNED = "chain_reader::an_order_whose_newest_block_ages_past_30_seconds_while_it_is_signed_is_not_stored"
FRESH_AT_INSERT = "chain_reader::an_order_whose_newest_block_is_20_seconds_old_at_its_insert_is_stored"
STORED_BY_ANOTHER = ("chain_reader::a_request_gets_the_order_another_request_with_its_id_stored_while_it_was_"
                     "signed")
STALLED_READ = "chain_reader::a_block_read_that_waits_until_the_block_is_33_seconds_old_signs_nothing"
STALLED_INSERT = "chain_reader::an_insert_that_waits_until_the_newest_block_is_33_seconds_old_stores_nothing"
# The tests of the bound to the microsecond, through a database clock the test sets: at the first
# read, and at the second check with the first read inside the bound.
BOUND_AT_SIGNING = ("chain_reader::a_purchase_is_signed_at_a_newest_block_29_999999_or_30_000000_seconds_old_"
                    "and_refused_unsigned_at_30_000001")
BOUND_AT_INSERT = ("chain_reader::an_order_is_stored_when_its_newest_block_is_29_999999_or_30_000000_seconds_"
                   "old_at_its_insert_and_not_at_30_000001")
# The bind that ends the newest block's statement.
NEWEST_BLOCK_BIND = "    .bind(Db(chain_id))\n"


def second_check_after_commit() -> tuple[str, str]:
    """The second check of the newest block's age runs in a transaction of its own after the
    order's commit: it refuses while the row stays."""
    text = (REPO / CRATE / LIB).read_text()
    start = text.index(COMMIT)
    end = text.index(SECOND_CHECK, start) + len(SECOND_CHECK)
    old = text[start:end]
    after = ("    if stored.id == signed.terms().order_id {\n"
             "        let mut after = api.pool.begin(app).await?;\n"
             "        let newest = store::newest_block(&mut after, order.chain_id)\n"
             "            .await?\n"
             "            .ok_or(Refusal::NoBlock)?;\n"
             "        after.rollback().await?;\n"
             "        if newest.age > MAX_NEWEST_BLOCK_AGE {\n"
             "            return Err(Refusal::ChainReaderBehind);\n"
             "        }\n"
             "    }\n")
    return old, old.replace(SECOND_CHECK, "", 1).replace(COMMIT, COMMIT + after, 1)


def second_check_before_insert() -> tuple[str, str]:
    """The second check of the newest block's age runs before the insert, while no order holds
    the request id: an insert that then waits on a lock commits whatever the block's age."""
    text = (REPO / CRATE / LIB).read_text()
    start = text.index(INSERT_CALL)
    end = text.index(SECOND_CHECK, start) + len(SECOND_CHECK)
    old = text[start:end]
    before = SECOND_CHECK.replace(
        OWN_ROW, "    if store::order_by_request_id(insert, order.app, order.request_id).await?.is_none() {\n", 1)
    return old, before + old.replace(SECOND_CHECK, "", 1)


def host_clock_age() -> tuple[str, str]:
    """The newest block's age counted from the host's clock, which the engine reads before it sends
    the statement, in place of the database's."""
    text = (REPO / CRATE / STORE).read_text()
    start = text.index(AGE_SQL)
    end = text.index(NEWEST_BLOCK_BIND, start) + len(NEWEST_BLOCK_BIND)
    old = text[start:end]
    host_now = ("    .bind(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)"
                ".expect(\"a time after 1970\").as_secs_f64())\n")
    return old, old.replace(AGE_SQL, "greatest($2::numeric - block_time, 0)::float8", 1) + host_now


# The checkout page's checks before a request that spends (`spendCheck` of checkout.mjs): the
# node's reads, the engine's receiver check, and the wallet's chain, each left out before one of
# the four requests that `request` can be.
PAGE_NODE_CHECK = "    const blocked = obstacle(order, reads);\n"
PAGE_NODE_STOP = "    if (blocked !== null) throw new Stopped(blocked, checkoutError(reads.revert));\n"
PAGE_ENGINE_CHECK = ("    if (receiver === null) throw new Stopped(\"engine_unreachable\");\n"
                     "    if (receiver.keyRotated) throw new Stopped(SIGNING_KEY_ROTATED);\n"
                     "    if (check === null) throw new Stopped(\"receiver_changed\");\n")
PAGE_CHAIN_CHECK = ("    if (chain.status === \"rejected\") throw chain.reason;\n"
                    "    if (chain.value !== order.chainId) throw new Stopped(\"wrong_chain\");\n")
# The page's own window on the receiver check.
PAGE_WINDOW_CHECK = "    if (!inWindow(reads.blockTime, check.checkedAt)) throw new Stopped(RECEIVER_CHECK_WINDOW);\n"
# The check's two reads after the engine answered, which go out at once (`spendCheck`).
PAGE_CHECK_READS = ("    const [node, chain] = await Promise.allSettled([\n"
                    "      readNode(checkCalls(order, payer, request)).then((answers) => {\n"
                    "        readAt = now();\n"
                    "        return parseChecks(answers);\n"
                    "      }),\n"
                    "      walletChain(wallet, timeLimit),\n"
                    "    ]);\n")
# The batch's refusals that go on to the permit (`BATCH_DECLINED` of checkout.mjs), by name.
PAGE_BATCH_REFUSALS = [("5700, an unsupported capability", "UNSUPPORTED_CAPABILITY"),
                       ("5710, an unsupported chain", "UNSUPPORTED_CHAIN"),
                       ("5740, a batch too large", "BUNDLE_TOO_LARGE"),
                       ("5750, a declined account upgrade", "ATOMIC_UPGRADE_REJECTED"),
                       ("5760", "ATOMICITY_NOT_SUPPORTED"),
                       ("-32602, invalid params", "INVALID_PARAMS")]
# Whether the transaction `name` calls `pay`, not `payWithPermit` (`checkout.mjs`).
def page_pays(name: str) -> str:
    return f"permitOfPayWithPermit({name}.data) === null"


# The watch of a stop after an error after a send (`refuse` of main.mjs).
PAGE_STOP_WATCH = ("  return watch(\"refused\", { shown: { reason, text: MESSAGES.sent_earlier + text, retry }, "
                   "next: payerOnChain });\n")
# The capabilities request's catch, and the permit signature's (`payOrder` of checkout.mjs).
PAGE_CAPABILITIES_CATCH = ("timeLimit);\n    } catch (error) {\n"
                           "      if (userRejected(error) || unauthorized(error)) throw error;\n")
PAGE_PERMIT_CATCH = ("JSON.stringify(typedData)] });\n    } catch (error) {\n"
                     "      if (userRejected(error) || unauthorized(error) || error instanceof Stopped) throw error;\n")
# The batch's error that is no refusal, and the batch way up to the batch (`payOrder`).
PAGE_BATCH_ERROR = "        if (!batchDeclined(error)) throw sendFailed(error, \"permit\");\n"
PAGE_BATCH_WAY = ("  if (start.way === \"batch\") {\n"
                  "    const chainHex = quantity(order.chainId);\n"
                  "    let capabilities = null;\n"
                  "    try {\n"
                  "      capabilities = await within(ask({ method: \"wallet_getCapabilities\", params: [payer, [chainHex]] }), "
                  "timeLimit);\n"
                  + PAGE_CAPABILITIES_CATCH[len("timeLimit);\n"):] +
                  "    }\n"
                  "    if (atomicReady(capabilities, chainHex)) {\n")
PAGE_REQUESTS = [
    ("the batch", "request?.method === \"wallet_sendCalls\""),
    ("the approval", "request?.params[0].to === order.token"),
    ("payWithPermit", f"(request?.params[0].to === order.checkout && !({page_pays('request.params[0]')}))"),
    ("pay", f"(request?.params[0].to === order.checkout && {page_pays('request.params[0]')})"),
]


def left_out_before(before: str, check: str) -> str:
    """`check` run only when the request is not the one `before` names."""
    return f"    if (!({before})) {{\n" + check + "    }\n"


def receiver_left_out_before(before: str) -> tuple[str, str]:
    """The engine not asked right before the request `before` names: that request is built with
    the engine's earlier answer, from the check before it."""
    old = "    const receiver = await receiverAnswer().catch(() => null);\n"
    new = ("    const earlier = spendCheck.answer;\n"
           "    const skipped = build !== null && Boolean(earlier?.check) && "
           f"((request) => {before})(build(earlier.check));\n"
           "    const receiver = skipped ? earlier : await receiverAnswer().catch(() => null);\n"
           "    spendCheck.answer = receiver;\n")
    return old, new


def checks_left_out() -> list[tuple[str, str, str, str]]:
    """One wrong version per check and request: the check left out right before the request."""
    mutants = []
    for request, before in PAGE_REQUESTS:
        mutants += [
            (f"the node's reads not checked right before {request}", PAGE_CHECKOUT, PAGE_NODE_CHECK,
             f"    const blocked = {before} ? null : obstacle(order, reads);\n"),
            (f"the receiver not checked right before {request}", PAGE_CHECKOUT,
             *receiver_left_out_before(before), (PAGE_SCRIPTS,)),
            (f"the wallet's chain not checked right before {request}", PAGE_CHECKOUT, PAGE_CHAIN_CHECK,
             left_out_before(before, PAGE_CHAIN_CHECK)),
        ]
    return mutants


# The receiver route from the end of its read to its answer (`receiver_current` of
# src/checkout_page/mod.rs).
RECEIVER_NOT_CURRENT = ("    if !current {\n"
                        "        return Ok(Json(ReceiverAnswer {\n"
                        "            receiver_current: false,\n"
                        "            receiver_check: None,\n"
                        "        }));\n"
                        "    }\n")
RECEIVER_SIGNED = "            Refusal::SignerFailed\n        })?;\n"
RECEIVER_ANSWER_CURRENT = "        receiver_current: true,\n        receiver_check: Some(ReceiverCheck {\n"
RECEIVER_ROUTE_TEST = "checkout_page::routes::"
# The link page's route and files over HTTP (tests/api/link_pages.rs).
LINK_PAGE_TEST = "link_pages::the_link_page_loads_its_script_and_style_from_the_engine"
RECEIVER_DATED = (RECEIVER_ROUTE_TEST
                  + "a_receiver_check_is_dated_ten_seconds_before_the_newest_stored_block_of_the_orders_chain")
RECEIVER_REPLACED = RECEIVER_ROUTE_TEST + "a_replaced_receiver_gets_no_check_and_never_reaches_the_signer"
RECEIVER_NO_BLOCK = RECEIVER_ROUTE_TEST + "a_receiver_check_with_no_stored_block_of_the_orders_chain_is_refused"
RECEIVER_SIGNED_OUTSIDE = RECEIVER_ROUTE_TEST + "a_receiver_check_is_signed_after_its_read_ends_and_holds_for_that_read"
RECEIVER_LINK_CHANGE = RECEIVER_ROUTE_TEST + "the_receiver_check_follows_a_link_change_after_the_order_was_signed"
RECEIVER_NEWEST_BLOCK = ("(SELECT b.block_time FROM block_fingerprints b WHERE b.chain_id = t.chain_id \\\n"
                         "                 ORDER BY b.number DESC LIMIT 1)")


def receiver_route_region() -> str:
    text = (REPO / CRATE / CHECKOUT_ROUTES).read_text()
    start = text.index(CHECKOUT_RECEIVER_END)
    end = text.index(RECEIVER_ANSWER_CURRENT, start) + len(RECEIVER_ANSWER_CURRENT)
    return text[start:end]


def check_signed_while_not_current() -> tuple[str, str]:
    """The route signs a check whatever the receiver comparison says, and answers the comparison
    beside it."""
    old = receiver_route_region()
    new = (old.replace(RECEIVER_NOT_CURRENT, "", 1)
           .replace(RECEIVER_ANSWER_CURRENT, RECEIVER_ANSWER_CURRENT.replace("true", "current"), 1))
    return old, new


def signer_inside_the_read() -> tuple[str, str]:
    """The read's transaction ends after the signer signed."""
    old = receiver_route_region()
    new = (old.replace(CHECKOUT_RECEIVER_END, "    let read = read?;\n", 1)
           .replace(RECEIVER_SIGNED, RECEIVER_SIGNED + "    tx.rollback().await?;\n", 1))
    return old, new


# The page's guard (`checkedWallet` of checkout.mjs), its read of the most recent check, and
# the check a request to the checkout contract carries, read from its call data: `checkedAt` is
# the word after the terms and the order signature's offset, and the check's signature follows
# the length word at the offset of the word after `checkedAt`.
PAGE_GUARD_CALL = "        allowed = allowedRequest(method, params, order, { payer: payerOf(), batchId, check: checkOf() });\n"
PAGE_CARRIED_CHECK = (
    "        const carried = (data) => {\n"
    "          const word = (index) => data.slice(10 + index * 64, 10 + (index + 1) * 64);\n"
    "          const at = Number(BigInt(`0x${word(7)}`)) / 32;\n"
    "          return { checkedAt: BigInt(`0x${word(6)}`), signature: `0x${data.slice(10 + (at + 1) * 64, 10 + (at + 1) * 64 + 130)}` };\n"
    "        };\n")
# The engine's receiver answer in main.mjs, which becomes the guard's most recent check.
PAGE_LATEST_CHECK = ("  latestCheck = null;\n"
                     "  const answer = parseReceiver(await engine(receiverPath, HTTP_CONFLICT));\n"
                     "  latestCheck = answer.check;\n")
# The tests of the page's own wrong versions (tests/api/checkout_page/pages.rs and the page's
# Node tests).
PAGE_SCRIPTS = "checkout_page::scripts::the_page_scripts_pass_their_node_tests"
PAGES = "checkout_page::pages::"
CHECK_41_SECONDS = PAGES + "a_receiver_check_41_seconds_old_stops_the_pay_click_and_the_retry_pays"
CHECK_40_SECONDS = PAGES + "a_receiver_check_40_seconds_old_asks_the_wallet_and_pays"
CHECK_AT_THE_BLOCK = PAGES + "a_receiver_check_dated_at_the_newest_block_asks_the_wallet_and_pays"
CHECK_AFTER_THE_BLOCK = PAGES + "a_receiver_check_dated_one_second_after_the_newest_block_stops_the_pay_click"
LATE_BATCH = PAGES + "a_batch_confirmed_after_its_checks_lifetime_fails_on_chain_and_the_retry_pays"
LATE_PERMIT = PAGES + "a_pay_with_permit_confirmed_after_its_checks_lifetime_fails_on_chain_and_the_retry_pays"
LATE_PAY = PAGES + "a_pay_confirmed_after_its_checks_lifetime_fails_on_chain_and_the_retry_pays"
TWO_WALLETS = PAGES + "the_user_picks_one_of_two_wallets"
# Base Account through the pinned file and a test window at its address
# (tests/api/checkout_page/pages/base_account.rs).
BASE_ACCOUNT = PAGES + "base_account::"
BASE_ACCOUNT_BATCH = BASE_ACCOUNT + "base_account_pays_by_one_batch_reported_as_atomic_status_supported"
BASE_ACCOUNT_SUPPORTED = BASE_ACCOUNT + "base_account_pays_by_one_batch_reported_as_atomic_supported_true"
BASE_ACCOUNT_LONG_PERMIT = (BASE_ACCOUNT
                            + "base_account_with_no_batch_and_a_long_permit_signature_pays_by_the_exact_approval")
BASE_ACCOUNT_4100_CONNECT = BASE_ACCOUNT + "a_4100_at_base_accounts_connect_offers_the_wallets_again"
BASE_ACCOUNT_4100_BATCH = BASE_ACCOUNT + "a_4100_at_base_accounts_batch_offers_the_wallets_again"
BASE_ACCOUNT_4100_PERMIT = BASE_ACCOUNT + "a_4100_at_base_accounts_permit_signature_offers_the_wallets_and_the_next_pick_pays"
BASE_ACCOUNT_LINK = BASE_ACCOUNT + "the_link_page_links_the_wallet_base_account_signs_with"
BASE_ACCOUNT_GUARD = BASE_ACCOUNT + "base_account_gets_no_request_the_pages_guard_refuses"
BASE_ACCOUNT_CLOSED = BASE_ACCOUNT + "base_accounts_window_closed_while_the_batch_waits_is_watched_until_paid"
# WalletConnect through a stand-in file (tests/api/checkout_page/pages/walletconnect.rs).
WALLETCONNECT = PAGES + "walletconnect::"
WALLETCONNECT_PAYS = WALLETCONNECT + "a_phone_wallet_pays_by_one_batch_through_walletconnect"
WALLETCONNECT_LOST = WALLETCONNECT + "a_walletconnect_session_lost_while_the_batch_waits_is_watched_until_paid"
WALLETCONNECT_CANCEL = (WALLETCONNECT
                        + "a_cancel_at_the_walletconnect_code_ends_the_pairing_and_offers_the_wallets_again")
WALLETCONNECT_LINK = WALLETCONNECT + "the_link_page_links_the_wallet_a_phone_signs_with_through_walletconnect"
WALLETCONNECT_GUARD = WALLETCONNECT + "a_phone_wallet_gets_no_request_the_pages_guard_refuses"
WALLETCONNECT_FINALIZED = WALLETCONNECT + "the_walletconnect_session_ends_when_the_order_is_first_seen_finalized"
WALLETCONNECT_ROUTES = (RECEIVER_ROUTE_TEST
                        + "walletconnect_on_names_the_project_serves_the_file_and_opens_the_policy_to_the_relay")
CHECKOUT_ERROR_RUN = PAGES + "a_pay_with_permit_the_node_shows_reverting_with_a_checkout_error_asks_for_no_approval"
WINDOW_ERROR_RUN = PAGES + "a_pay_with_permit_whose_check_the_node_shows_outside_the_window_asks_for_no_approval"
SMART_ACCOUNT = PAGES + "a_permit_signed_by_a_smart_accounts_owner_key_falls_back_to_exact_approval"
FAILED_APPROVAL_AFTER_PERMIT = (PAGES + "a_failed_approval_at_the_retry_after_an_error_at_pay_with_permit_is_watched_"
                                "until_paid")
RELOAD_AFTER_BATCH = PAGES + "a_reload_after_an_error_at_the_batch_starts_without_the_stops_watch"
# An order of a replaced checkout contract (tests/api/checkout_page/pages.rs and routes.rs).
SAME_KEY_BATCH = PAGES + "an_order_of_a_contract_replaced_with_the_same_key_is_paid_on_its_own_contract_by_the_batch"
SAME_KEY_PERMIT = (PAGES + "an_order_of_a_contract_replaced_with_the_same_key_is_paid_on_its_own_contract_with_"
                   "pay_with_permit")
OTHER_KEY_PAGE = (PAGES + "an_order_of_a_contract_replaced_with_another_key_shows_the_final_text_and_asks_the_"
                  "wallet_nothing")
SAME_KEY_ROUTE = (RECEIVER_ROUTE_TEST + "an_order_of_a_contract_replaced_with_the_same_key_gets_a_check_for_its_"
                  "own_contract")
OTHER_KEY_ROUTE = (RECEIVER_ROUTE_TEST + "an_order_of_a_contract_replaced_with_another_key_is_refused_and_never_"
                   "reaches_the_signer")
# A batch whose time left runs out between its check's node read and its ask.
NO_TIME_AT_THE_BATCH = PAGES + "a_batch_with_no_time_left_at_its_ask_after_a_slow_chain_read_is_never_asked"
# The time left of a send whose deadline comes before the receiver check's end.
DEADLINE_TIME_LEFT = PAGES + "the_time_left_of_an_order_whose_deadline_comes_first_ends_before_the_deadline"
# The fee shown before the batch.
FEE_SHOWN = PAGES + "an_order_is_paid_by_one_atomic_batch"
ENGINE_REFUSES = PAGES + "an_engine_that_refuses_the_receiver_check_leaves_the_receiver_unconfirmed"
ENGINE_SILENT = PAGES + "an_engine_that_never_answers_the_receiver_check_ends_the_wait_at_the_time_limit"
# The text that says nothing was paid, after `nothingPaid` read the chain (main.mjs).
PAGE_NOTHING_PAID_STOP = "  return refuse(reason, retry);\n}"


# A stop before any error after a send (`refuse` of main.mjs): its own text and retry, no watch.
PAGE_PLAIN_STOP = ("  if (!maybeSentEarlier) {\n"
                   "    show(\"refused\", { reason, text, retry });\n"
                   "    return undefined;\n"
                   "  }\n")
# What `maybeSent` of main.mjs remembers for the stops after it, and the approval's wait.
PAGE_MAYBE_SENT_SEEN = "  maybeSentEarlier = true;\n"
PAGE_APPROVAL_WAIT = "  return waitForApproval({ order, payer, hash, readNode, sleep, now: Date.now });\n"
# A watch's loop from its pause to the step it runs after reading the engine (`watch` of main.mjs).
PAGE_WATCH_LOOP = ("    await sleep(ENGINE_POLL_MILLISECONDS);\n"
                   "    if (ended()) return undefined;\n"
                   "    let latest = null;\n"
                   "    try {\n"
                   "      latest = parseOrder(await engine(orderPath));\n"
                   "    } catch {\n"
                   "      // No answer this time: the next read follows.\n"
                   "    }\n"
                   "    if (ended()) return undefined;\n"
                   "    if (latest !== null && PAID_STATUSES.includes(latest.status)) {\n"
                   "      endWatch();\n"
                   "      show(\"unsafe\");\n"
                   "      return undefined;\n"
                   "    }\n"
                   "    if (latest?.status === \"expired\") {\n"
                   "      endWatch();\n"
                   "      show(\"expired\");\n"
                   "      return undefined;\n"
                   "    }\n"
                   "    const step = await next();\n")
# The tests of the stops after an error after a send (tests/api/checkout_page/pages.rs).
WALLET_ERROR_AFTER_BATCH = "checkout_page::pages::a_wallet_error_at_the_retry_after_an_error_at_the_batch_is_watched_until_paid"
REJECTION_AFTER_BATCH = "checkout_page::pages::a_rejection_at_the_retry_after_an_error_at_the_batch_is_watched_until_paid"
FAILED_PAYMENT_AFTER_PAY = "checkout_page::pages::a_failed_payment_at_the_retry_after_an_error_at_pay_is_watched_until_paid"
TWO_STOPS = "checkout_page::pages::two_stops_in_a_row_after_an_error_at_the_batch_leave_one_watch"
EARLIER_WATCH = "checkout_page::pages::the_watch_of_an_earlier_stop_does_not_change_a_later_state"
PLAIN_STOPS = ("checkout_page::pages::a_wallet_error_a_node_down_and_a_rejection_with_no_error_after_a_send_"
               "before_them_read_nothing_more")
# The reads while the wallet's answer to a request that carries a receiver check is open (`pay` of
# main.mjs), and their tests (tests/api/checkout_page/pages.rs).
PAGE_READ_WHILE_WAITING = "      waiting();\n"
PAGE_LATE_ANSWER = "  if (overtaken()) return;\n  const failed = failureWatch("
NEVER_ANSWERED = PAGES + "a_batch_the_wallet_sent_and_never_answered_shows_the_payment_then_paid"
ANSWERED_AFTER_PAID = PAGES + "a_batch_the_wallet_answers_after_the_page_shows_paid_changes_nothing"
EXPIRED_WHILE_OPEN = PAGES + "a_batch_never_sent_on_an_order_that_expires_shows_it_expired"
LATE_REJECTION = PAGES + "a_rejection_after_the_engine_says_paid_changes_nothing"
# A phone wallet that changes its account in the session (`sessionProvider` of walletconnect.mjs).
PAGE_ACCOUNT_CHECK = "      if (given !== null && !held.some((account) => account.toLowerCase() === given.toLowerCase())) {\n"
WALLETCONNECT_ACCOUNT_CHANGED = (WALLETCONNECT
                                 + "a_phone_wallet_that_changes_its_account_gets_no_request_and_the_wallets_are_offered_again")
ENGINE_WHILE_NODE_HOLDS = ("checkout_page::pages::a_stop_after_an_error_at_the_batch_shows_the_engines_paid_while_"
                           "the_node_holds_its_answers")


def stop_shown_without_watch(condition: str) -> str:
    """The stop after an error after a send keeps its text and retry, and watches only when
    `condition` does not hold."""
    return (f"  if ({condition}) {{\n"
            "    show(\"refused\", { reason, text: MESSAGES.sent_earlier + text, retry });\n"
            "    return undefined;\n"
            "  }\n" + PAGE_STOP_WATCH)


def plain_stop_watched(condition: str) -> str:
    """A stop before any error after a send keeps its own text and retry, and watches when
    `condition` holds."""
    return (f"  if (!maybeSentEarlier && {condition}) {{\n"
            "    return watch(\"refused\", { shown: { reason, text, retry }, next: payerOnChain });\n"
            "  }\n" + PAGE_PLAIN_STOP)


def stop_watch_left_out_after_pay() -> tuple[str, str]:
    """A stop after an error at `pay` keeps its text and retry and shows no watch: the page marks
    an approval that landed, and an error after a send that follows that mark, the error at `pay`
    of the exact approval way."""
    text = (REPO / CRATE / PAGE_MAIN).read_text()
    start = text.index(PAGE_STOP_WATCH)
    end = text.index(PAGE_MAYBE_SENT_SEEN, start) + len(PAGE_MAYBE_SENT_SEEN)
    old = text[start:end]
    landed = PAGE_APPROVAL_WAIT.replace(");\n", ").then(() => {\n    start.landed = true;\n  });\n", 1)
    new = (old.replace(PAGE_STOP_WATCH, stop_shown_without_watch("start.afterPay"), 1)
           .replace(PAGE_APPROVAL_WAIT, landed, 1)
           .replace(PAGE_MAYBE_SENT_SEEN, PAGE_MAYBE_SENT_SEEN + "  start.afterPay = start.landed === true;\n", 1))
    return old, new


# The test of the rule that two node providers differ in scheme, host, or port.
ONE_ORIGIN_TEST = "wallet_proof::endpoints_of_one_origin_are_not_two_providers"


@dataclass
class Mutant:
    name: str
    file: str
    old: str
    new: str
    # The tests of which at least one must fail, when the wrong version names them.
    caught_by: tuple[str, ...] = ()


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
# - The newest block's age counted in whole seconds, rounded up (`ceil` of the database's clock).
#   A block's time is whole seconds, and the age is only compared with the bound of 30 s, so the
#   rounded-up age passes the bound exactly when the exact age does: ceil(clock) - time > 30 holds
#   when clock - time > 30 holds, for every whole `time`.
MUTANTS = [Mutant(*m) for m in [
    # A signature leaves before its order is committed.
    ("replies with the signature when the commit fails", LIB,
     COMMIT, "    let _ = insert.commit().await;\n"),
    ("replies with the signature without committing", LIB,
     COMMIT, "    drop(insert);\n"),
    ("ignores a failed insert and goes on to read the order back", LIB,
     INSERT_REFUSED, "        .await\n        .ok();\n"),
    ("commits the order with the server's synchronous_commit", STORE,
     "    sqlx::query(\"SET LOCAL synchronous_commit = on\")\n        .execute(&mut *conn)\n        .await?;\n", ""),
    ("commits the order with synchronous_commit off", STORE,
     "\"SET LOCAL synchronous_commit = on\"", "\"SET LOCAL synchronous_commit = off\""),
    ("turns synchronous_commit off again just before the commit", LIB,
     COMMIT,
     "    sqlx::query(\"SET LOCAL synchronous_commit = off\").execute(&mut *insert).await?;\n"
     + COMMIT),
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
     "        token_id: token.id,\n        contract_id: contract.id,",
     "        token_id: contract.id,\n        contract_id: token.id,"),
    ("stores token row 1 whatever token was signed", LIB,
     "        token_id: token.id,", "        token_id: 1,"),
    ("stores checkout contract row 1 whatever contract was signed for", LIB,
     "        contract_id: contract.id,", "        contract_id: 1,"),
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
     COMMIT + "    created(&api, app, stored, request_hash)",
     COMMIT + "    let same = stored.request_hash;\n    created(&api, app, stored, same)"),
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
     "store::order_by_request_id(reads, app, request_id).await? {",
     "store::order_by_request_id(reads, app, request_id).await?.filter(|_| false) {"),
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
     "OrderKind::Purchase => Refusal::PayoutWalletChanged,",
     "OrderKind::Purchase => Refusal::ReceiverRefused,"),
    ("answers a payout wallet change during creation as an internal error", LIB,
     "OrderKind::Purchase => Refusal::PayoutWalletChanged,",
     "OrderKind::Purchase => internal(\"the order was not stored\", &error),"),
    ("answers a payout wallet change during creation with the send's code", LIB,
     "OrderKind::Purchase => Refusal::PayoutWalletChanged,",
     "OrderKind::Purchase => Refusal::WalletLinkChanged,"),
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
     "        receiver: if order.user_id.as_str().len() > 100 {\n"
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
     "    let order = OrderRequest::read(body).await?;\n",
     "    let order = OrderRequest::read(body).await?;\n"
     "    let (app, key_check) = authenticate(&api.pool, &head.headers).await?;\n"
     "    key_check.rollback().await?;\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"),
    ("keeps the key-check transaction open while the body is read", LIB,
     "    key_check.rollback().await?;\n", "    let _open = &key_check;\n"),
    ("keeps the key-check transaction open while the body is read and reads in it", LIB,
     "    key_check.rollback().await?;\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let order = OrderRequest::read(body).await?;\n"
     "    let request_hash = order.request_hash();\n\n"
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let order = OrderRequest::read(body).await?;\n"
     "    let request_hash = order.request_hash();\n\n"
     "    let mut reads = key_check;\n"),
    ("reads a body of any length", REQUEST,
     "to_bytes(body, limit)", "to_bytes(body, usize::MAX)"),
    ("reads one byte less than the body limit", REQUEST,
     "to_bytes(body, limit)", "to_bytes(body, limit - 1)"),
    ("reads one byte more than the body limit", REQUEST,
     "to_bytes(body, limit)", "to_bytes(body, limit + 1)"),
    ("answers a body that failed to arrive as a body over the limit", REQUEST,
     "Refusal::InvalidBody(\"the body could not be read\".to_owned())",
     "Refusal::BodyTooLarge(limit)"),
    ("answers a body over the limit as invalid_body", REQUEST,
     "            Refusal::BodyTooLarge(limit)\n",
     "            Refusal::InvalidBody(\"the body is too long\".to_owned())\n"),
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
     "    let order = OrderRequest::read(body).await?;\n"
     "    let request_hash = order.request_hash();\n\n"
     "    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;\n",
     "    if head.headers.get(axum::http::header::AUTHORIZATION).is_none() {\n"
     "        return Err(Refusal::Unauthorized);\n"
     "    }\n"
     "    let request_id = RequestId::from_headers(&head.headers)?;\n"
     "    let order = OrderRequest::read(body).await?;\n"
     "    let request_hash = order.request_hash();\n\n"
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
     "let Some(Db(stored)) = stored else {\n        return Ok(());"),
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
    ("two endpoints of one origin accepted as two providers", PROVIDERS,
     "if origin(&primary) == origin(&secondary) {", "if false {", (ONE_ORIGIN_TEST,)),
    ("two endpoints compared as whole URLs", PROVIDERS,
     "if origin(&primary) == origin(&secondary) {", "if primary == secondary {", (ONE_ORIGIN_TEST,)),
    ("the port left out of an endpoint's origin", PROVIDERS,
     "(url.scheme(), url.host(), url.port_or_known_default())", "(url.scheme(), url.host(), None)",
     (ONE_ORIGIN_TEST,)),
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
     "        return Err(Refusal::PageUnavailable);\n    };\n    if contract_address(tx, address).await? {",
     "        return Err(Refusal::PageUnavailable);\n    };\n"
     "    sqlx::query(\"COMMIT\").execute(&mut **tx).await?;\n"
     "    sqlx::query(\"BEGIN\").execute(&mut **tx).await?;\n    if contract_address(tx, address).await? {"),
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
     PAYOUT_USED,
     "    let used = match used {\n"
     "        Err(Refusal::PayoutWalletRefused) => {\n"
     "            tx.commit().await?;\n"
     "            Err(Refusal::PayoutWalletRefused)\n"
     "        }\n"
     "        used => commit_or_roll_back(tx, used).await,\n"
     "    };\n"),
    ("a refusal of two disagreeing providers is wallet_not_proven", PAGE, REFUSAL_OF_PROVIDERS,
     "        ProofError::ProvidersDisagree => Refusal::WalletNotProven,\n"
     "        ProofError::ProviderUnavailable(_) => Refusal::ProvidersUnavailable,\n"),
    ("a refusal of a silent provider is wallet_not_proven", PAGE, REFUSAL_OF_PROVIDERS,
     "        ProofError::ProvidersDisagree => Refusal::ProvidersUnavailable,\n"
     "        ProofError::ProviderUnavailable(_) => Refusal::WalletNotProven,\n"),
    # The payout wallet and the app's row.
    ("a token accepted as a payout wallet", PAGE,
     "    if contract_address(tx, address).await? {\n        return Err(Refusal::PayoutWalletRefused);",
     "    if false && contract_address(tx, address).await? {\n        return Err(Refusal::PayoutWalletRefused);"),
    ("a checkout contract accepted as a payout wallet", PAGE,
     "\"SELECT EXISTS (SELECT 1 FROM checkout_contracts WHERE address = $1) \\",
     "\"SELECT EXISTS (SELECT 1 FROM checkout_contracts WHERE address = $1 AND false) \\"),
    ("the payout wallet's proven time kept", PAGE,
     "\"UPDATE apps SET payout_wallet = $2, payout_wallet_proven_at = now() WHERE id = $1\",",
     "\"UPDATE apps SET payout_wallet = $2 WHERE id = $1\","),
    ("the app row inserted before the proof", OPERATOR, REGISTRATION_INSERT, EARLY_APP),
    ("the order route writes the payout wallet", LIB,
     "        OrderKind::Purchase => store::payout_wallet(reads, app).await?,\n",
     "        OrderKind::Purchase => {\n"
     "            let payout_wallet = store::payout_wallet(reads, app).await?;\n"
     "            sqlx::query(\"UPDATE apps SET payout_wallet = payout_wallet WHERE id = $1\")\n"
     "                .bind(honist_db::Db(app))\n                .execute(&mut *reads)\n                .await?;\n"
     "            payout_wallet\n"
     "        }\n"),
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
    ("a page may live for zero seconds", OPERATOR, LIFETIME_BOUNDS,
     LIFETIME_BOUNDS.replace("MIN_PAGE_LIFETIME..=", "Duration::ZERO..=")),
    ("a page may live longer than a day", OPERATOR, LIFETIME_BOUNDS, LIFETIME_BOUNDS.replace("..=MAX_PAGE_LIFETIME", "..")),
    ("a page lifetime of one second refused", OPERATOR, LIFETIME_BOUNDS,
     LIFETIME_BOUNDS.replace("(MIN_PAGE_LIFETIME..=", "(MIN_PAGE_LIFETIME + Duration::from_nanos(1)..=")),
    ("a page lifetime of exactly a day refused", OPERATOR, LIFETIME_BOUNDS,
     LIFETIME_BOUNDS.replace("..=MAX_PAGE_LIFETIME", "..MAX_PAGE_LIFETIME")),
    ("a page lifetime a fraction of a second over a day accepted", OPERATOR, LIFETIME_BOUNDS,
     LIFETIME_BOUNDS.replace(".contains(&lifetime)", ".contains(&Duration::from_secs(lifetime.as_secs()))")),
    # A payout change closes the app's older open change pages, in its own transaction.
    ("a payout change leaves the app's older change pages open", OPERATOR, CLOSE_CHANGE_PAGES, "",
     (OLDER_CHANGE_PAGES,)),
    ("a payout change closes the change pages of every app", OPERATOR,
     "WHERE app_id = $1 AND name IS NULL AND used_at IS NULL",
     "WHERE (app_id = $1 OR true) AND name IS NULL AND used_at IS NULL", (OLDER_CHANGE_PAGES,)),
    ("a payout change closes registration pages too", OPERATOR,
     "WHERE app_id = $1 AND name IS NULL AND used_at IS NULL", "WHERE app_id = $1 AND used_at IS NULL",
     (REGISTRATION_PAGE_KEPT,)),
    ("a payout change closes its own new page with the others", OPERATOR,
     CLOSE_CHANGE_PAGES + INSERT_CHANGE_PAGE, INSERT_CHANGE_PAGE + CLOSE_CHANGE_PAGES,
     (OLDER_CHANGE_PAGES, CHANGES_AT_ONE_MOMENT)),
    ("two payout changes of one app at one moment do not wait for each other", OPERATOR,
     CHANGE_PAGE_LOCK, "", (CHANGES_AT_ONE_MOMENT,)),
    ("a payout change commits its closing apart from its new page", OPERATOR, CLOSE_CHANGE_PAGES,
     CLOSE_CHANGE_PAGES + '    sqlx::raw_sql("COMMIT; BEGIN").execute(&mut **tx).await?;\n',
     (FAILED_CHANGE,)),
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
    ("the page token logged when no page has it", PAGE, COUNT_ATTEMPT_END,
     "    if page.is_none() {\n        tracing::warn!(page = %token, \"no payout page has this token\");\n    }\n"
     + COUNT_ATTEMPT_END, (PAGE_SECRET_LOGS,)),
    # The bodies of the payout page routes.
    ("the message route reads up to the proof route's bound", PAGE, MESSAGE_BODY, PROOF_BODY),
    ("the proof route reads one byte more than its bound", PAGE, PROOF_BODY, "        MAX_PROOF_BODY_BYTES + 1,\n"),
    ("a payout page route reads a body of any length", PAGE, "to_bytes(body, limit)", "to_bytes(body, usize::MAX)"),
    ("the message route takes fields it does not know", PAGE,
     "#[serde(deny_unknown_fields)]\nstruct MessageBody {", "struct MessageBody {"),
    ("the proof route takes fields it does not know", PAGE,
     "#[serde(deny_unknown_fields)]\nstruct ProofBody {", "struct ProofBody {"),
    # Body limits of every route: a head that announces more than the limit is refused unread.
    ("a body whose head announces more than the limit is read up to the limit", REQUEST,
     "    if body.size_hint().lower() > limit as u64 {\n"
     "        return Err(Refusal::BodyTooLarge(limit));\n    }\n", ""),
    ("a body whose head announces exactly the limit is refused", REQUEST,
     "body.size_hint().lower() > limit as u64", "body.size_hint().lower() >= limit as u64"),
    # Link pages: a page works once, before its expiry by the database's clock, in one transaction.
    ("a link page's used mark commits before the link is written", LINK,
     "    let Some(user_id) = user_id else {\n        return Err(Refusal::LinkPageUnavailable);\n    };\n",
     "    let Some(user_id) = user_id else {\n        return Err(Refusal::LinkPageUnavailable);\n    };\n"
     "    sqlx::query(\"COMMIT\").execute(&mut **tx).await?;\n"
     "    sqlx::query(\"BEGIN\").execute(&mut **tx).await?;\n"
     "    sqlx::query(\"SELECT set_config('app.app_id', $1, true)\")\n"
     "        .bind(app.as_uuid().to_string())\n        .execute(&mut **tx)\n        .await?;\n"),
    ("a used link page accepted by the proof's write", LINK,
     USE_LINK_PAGE, USE_LINK_PAGE.replace("used_at IS NULL AND ", "")),
    ("a used link page gives its message", LINK,
     OPEN_LINK_PAGE, OPEN_LINK_PAGE.replace("used_at IS NULL AND ", "")),
    ("an expired link page accepted by the proof's write", LINK,
     USE_LINK_PAGE, USE_LINK_PAGE.replace(" AND expires_at > now()", "")),
    ("an expired link page gives its message", LINK,
     OPEN_LINK_PAGE, OPEN_LINK_PAGE.replace(" AND expires_at > now()", "")),
    ("a link page's expiry checked by the server's clock against the expiry read before the chain read",
     LINK, *server_clock_expiry()),
    ("a link proof that checks a message the client sent", LINK, *client_message(LINK)),
    ("a link proof that checks no signature", LINK, PROOF_CHECK, "    let _ = (&message, &signature);\n"),
    ("a link page's nonce made under the payout pages' domain text", LINK,
     "const NONCE_DOMAIN: &[u8] = b\"honist link page nonce\\n\";",
     "const NONCE_DOMAIN: &[u8] = b\"honist payout page nonce\\n\";"),
    ("a link page's nonce is its token's digits", LINK,
     "    Nonce::new(hex::encode(&digest[..NONCE_BYTES]))",
     "    let _ = digest;\n    Nonce::new(token.trim_start_matches(TOKEN_PREFIX).to_owned())"),
    # The link and its message: one message per used page, with the old and the new address.
    ("a link written without its message", LINK,
     "    sqlx::query(\n"
     "        \"INSERT INTO messages (event_id, app_id, kind, body) \\\n"
     "         VALUES ($1, $2, 'wallet_linked', $3)\",\n"
     "    )\n"
     "    .bind(Uuid::now_v7())\n"
     "    .bind(Db(app))\n"
     "    .bind(&message_body)\n"
     "    .execute(&mut **tx)\n"
     "    .await?;\n",
     "    let _ = &message_body;\n"),
    ("the message written without the link", LINK, *message_without_link()),
    ("a relink that keeps the old address and still sends its message", LINK,
     "DO UPDATE SET address = EXCLUDED.address, proven_at = clock_timestamp()",
     "DO UPDATE SET proven_at = clock_timestamp()"),
    ("the message leaves the old address out", LINK,
     "            old_address: old_address.map(|old| old.0.to_checksum(None)),",
     "            old_address: old_address.and(None::<String>),"),
    ("the message's old address is the new one", LINK, "RETURNING old.address,", "RETURNING new.address,"),
    ("a link's proven time is its transaction's start, not the time it took the link row", LINK,
     "VALUES ($1, $2, $3, clock_timestamp()) \\\n"
     "             ON CONFLICT (app_id, user_id) \\\n"
     "                 DO UPDATE SET address = EXCLUDED.address, proven_at = clock_timestamp()",
     "VALUES ($1, $2, $3, now()) \\\n"
     "             ON CONFLICT (app_id, user_id) \\\n"
     "                 DO UPDATE SET address = EXCLUDED.address, proven_at = now()"),
    ("the message's type misnamed", LINK,
     "const WALLET_LINKED: &str = \"wallet_linked\";", "const WALLET_LINKED: &str = \"wallet-linked\";"),
    ("the message's new address in lower case", LINK,
     "            new_address: address.to_checksum(None),", "            new_address: format!(\"{address:#x}\"),"),
    ("the link commits with the server's synchronous_commit", LINK,
     "    sqlx::query(\"SET LOCAL synchronous_commit = on\")\n        .execute(&mut **tx)\n        .await?;\n", ""),
    ("a checkout contract or a token address linked", LINK,
     "    if contract_address(tx, address).await? {\n"
     "        return Err(Refusal::LinkedWalletRefused);\n    }\n", ""),
    ("a refused contract address still uses the page", LINK,
     "        return Err(Refusal::LinkedWalletRefused);\n",
     "        sqlx::query(\"COMMIT\").execute(&mut **tx).await?;\n"
     "        return Err(Refusal::LinkedWalletRefused);\n"),
    # The link routes run as honist_http for the app the request names.
    ("the link's transaction runs for another app than the page's", LINK,
     LINK_WRITE, LINK_WRITE.replace("begin(app)", "begin(AppId::from_uuid(Uuid::nil()))")),
    ("the link's transaction runs as the worker role", LINK,
     LINK_WRITE, LINK_WRITE.replace("api.pool.begin(app)", "api.worker.begin()")),
    ("the message route reads the page as the worker role", LINK,
     LINK_MESSAGE_READ, LINK_MESSAGE_READ.replace("api.pool.begin(app)", "api.worker.begin()")),
    # The link routes' bodies.
    ("the message route reads the proof route's limit", LINK,
     "        MAX_MESSAGE_BODY_BYTES,\n", "        MAX_PROOF_BODY_BYTES,\n"),
    ("the message route reads one byte over its limit", LINK,
     "        MAX_MESSAGE_BODY_BYTES,\n", "        MAX_MESSAGE_BODY_BYTES + 1,\n"),
    ("the proof route reads one byte over its limit", LINK,
     "        MAX_PROOF_BODY_BYTES,\n", "        MAX_PROOF_BODY_BYTES + 1,\n"),
    ("a refused link body is quoted in the refusal", LINK,
     "    serde_json::from_slice(&bytes)\n"
     "        .map_err(|_| Refusal::InvalidBody(format!(\"the body must be the JSON object {shape}\")))",
     "    serde_json::from_slice(&bytes).map_err(|_| {\n"
     "        Refusal::InvalidBody(format!(\"not {shape}: {}\", String::from_utf8_lossy(&bytes)))\n"
     "    })"),
    # Opening a link page.
    ("a link page's user id loses its control characters (V01)", LINK,
     "    let user_id = UserId::parse(user_id)?;",
     "    let user_id = UserId::parse(user_id.chars().filter(|c| !c.is_control()).collect())?;"),
    ("a link page's creation time cut to the minute (V06)", LINK,
     "FROM date_trunc('second', now()) AS created_at", "FROM date_trunc('minute', now()) AS created_at"),
    ("the link page sends no nosniff header (V17)", LINK, '(X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),',
     "(X_CONTENT_TYPE_OPTIONS, String::new()),"),
    ("a link's proven time read before the link row's lock (V21)", LINK,
     "DO UPDATE SET address = EXCLUDED.address, proven_at = clock_timestamp()",
     "DO UPDATE SET address = EXCLUDED.address, proven_at = EXCLUDED.proven_at"),
    ("a relink's old address read at its statement's snapshot, before the link row's lock (V22)", LINK,
     *old_address_from_snapshot()),
    ("a link proof's chain read inside the link's transaction (V26)", LINK,
     CHAIN_READ_THEN_WRITE,
     CHAIN_READ_THEN_WRITE.replace(PROOF_CHECK + "\n    let mut tx = api.pool.begin(app).await?;\n",
                                   "    let mut tx = api.pool.begin(app).await?;\n" + PROOF_CHECK)),
    ("a link page lives the default lifetime, not the deployment's", LINK,
     "let lifetime = api.link_page_lifetime.seconds();",
     "let lifetime = payout_page::PageLifetime::new(DEFAULT_LINK_PAGE_LIFETIME)\n"
     "        .map_or(api.link_page_lifetime.seconds(), |default| default.seconds());"),
    ("a link page's times are not whole seconds", LINK,
     "FROM date_trunc('second', now()) AS created_at", "FROM date_trunc('microseconds', now()) AS created_at"),
    ("a link page's reply names its creation time as its expiry", LINK,
     "RETURNING extract(epoch FROM expires_at)::bigint", "RETURNING extract(epoch FROM created_at)::bigint"),
    ("a link page's token in the address's query, not its fragment", LINK,
     "\"{}?app_id={}#{}\",", "\"{}?app_id={}&page={}\","),
    ("a link page's token is 128 bits", LINK,
     "        let mut secret = [0u8; TOKEN_BYTES];", "        let mut secret = [0u8; TOKEN_BYTES / 2];"),
    ("a link page stores part of its token in the clear, not its hash", LINK,
     "fn token_hash(token: &str) -> B256 {\n    sha256(token.as_bytes())\n}",
     "fn token_hash(token: &str) -> B256 {\n"
     "    B256::right_padding_from(&token.as_bytes()[..TOKEN_BYTES.min(token.len())])\n}"),
    ("a link page's token logged when it opens", LINK,
     "    tracing::info!(app = %app.as_uuid(), \"a link page was opened\");",
     "    tracing::info!(app = %app.as_uuid(), token = %token.0, \"a link page was opened\");"),
    ("a link proof's page and signature logged", LINK,
     "        wallet = %address,\n", "        wallet = %address,\n        page = %body.page,\n"),
    # The message a wallet signs on a link page.
    ("a link page's statement leaves the app out", LINK,
     "\"Link this wallet to your user account in the app {app}. Every send to that account in \\\n"
     "         that app pays this wallet.\"",
     "\"Link this wallet to your user account. Every send to that account pays this wallet.\""),
    ("a link page's URI leaves the app out", LINK,
     "uri: format!(\"{}?app_id={app}\", api.public_origin.join(PAGE_PATH)),",
     "uri: api.public_origin.join(PAGE_PATH),"),
    ("a link page's message names another chain", LINK,
     "        chain_id: api.signer.deployment().chain_id.get(),\n        nonce: nonce(token)",
     "        chain_id: 1,\n        nonce: nonce(token)"),
    ("a link page's message issued at its expiry", LINK,
     "        issued_at: time(page.created_at)?,", "        issued_at: time(page.expires_at)?,"),
    # Sends: signed for the receiving user's link, read with no transaction open while the signer
    # signs, and refused with a code of their own when the database finds the link changed.
    ("a send signed for the paying user's linked wallet", LIB,
     "store::wallet_link(reads, app, receiving_user_id)",
     "store::wallet_link(reads, app, &order.user_id)"),
    ("a send signed for the app's payout wallet", LIB,
     LINK_READ + "            .ok_or(Refusal::NoWalletLink)?,\n",
     "        OrderKind::Send { receiving_user_id } => {\n"
     "            let _ = receiving_user_id;\n            store::payout_wallet(reads, app).await?\n        }\n"),
    ("a send to a user without a link signed for the payout wallet", LIB,
     "            .ok_or(Refusal::NoWalletLink)?,\n",
     "            .unwrap_or(store::payout_wallet(reads, app).await?),\n"),
    ("a send pays the address its receiving user id spells, read from the request, not the link", LIB,
     LINK_READ,
     "        OrderKind::Send { receiving_user_id } => match crate::request::parse_address(receiving_user_id.as_str())\n"
     "            .and_then(|address| honist_checkout::WalletAddress::new(address).ok())\n"
     "        {\n"
     "            Some(address) => Some(address),\n"
     "            None => store::wallet_link(reads, app, receiving_user_id).await?,\n"
     "        }\n"),
    ("the reads' transaction held open while the signer signs", LIB,
     "    let read = read_terms(&mut reads, app, &request_id, &order).await;\n"
     "    let Terms {\n        token,\n        contract,\n        receiver,\n        block,\n"
     "    } = match roll_back(reads, read).await? {\n",
     "    let read = read_terms(&mut reads, app, &request_id, &order).await;\n    let _reads = reads;\n"
     "    let Terms {\n        token,\n        contract,\n        receiver,\n        block,\n"
     "    } = match read? {\n"),
    ("a send's stale-link refusal answered as an internal error", LIB,
     "OrderKind::Send { .. } => Refusal::WalletLinkChanged,",
     "OrderKind::Send { .. } => internal(\"the order was not stored\", &error),"),
    ("a send's stale-link refusal answered with the purchase's code", LIB,
     "OrderKind::Send { .. } => Refusal::WalletLinkChanged,",
     "OrderKind::Send { .. } => Refusal::PayoutWalletChanged,"),
    ("a send's stale-link refusal answered with 422", REFUSAL,
     "StatusCode::SERVICE_UNAVAILABLE,\n                \"wallet_link_changed\",",
     "StatusCode::UNPROCESSABLE_ENTITY,\n                \"wallet_link_changed\","),
    ("a send refused for a changed link replies with its signed order (the insert's refusal ignored)",
     LIB, *signed_reply_after_refusal()),
    ("a send refused for a changed link keeps its request id", LIB, *refused_request_id_kept()),
    ("a send to oneself accepted", REQUEST,
     "                if receiving_user_id == user_id {\n"
     "                    return Err(Refusal::SendToSelf);\n                }\n", ""),
    ("the receiving user left out of the request hash", REQUEST,
     "                hash.update((receiving.len() as u64).to_be_bytes());\n"
     "                hash.update(receiving);\n", ""),
    ("a send's request hash is a purchase's", REQUEST,
     "                hash.update(SEND_HASH_DOMAIN);\n"
     "                hash.update((receiving.len() as u64).to_be_bytes());\n"
     "                hash.update(receiving);\n",
     "                let _ = (receiving, SEND_HASH_DOMAIN);\n"
     "                hash.update(PURCHASE_HASH_DOMAIN);\n"),
    ("a send stored as a purchase", REQUEST,
     "            Self::Send { .. } => \"send\",", "            Self::Send { .. } => \"purchase\","),
    ("a send stored without its receiving user", STORE,
     ".bind(order.kind.receiving_user_id().map(UserId::as_str))", ".bind(None::<&str>)"),
    ("an order reply leaves the receiving user out", LIB,
     "            receiving_user_id: order.receiving_user_id,", "            receiving_user_id: None,"),
    ("a receiving user id taken without the user id rule", REQUEST,
     "                let receiving_user_id = UserId::parse(receiving_user_id)?;",
     "                let receiving_user_id = UserId(receiving_user_id);"),
    ("a purchase that names a receiving user taken as a purchase", REQUEST,
     "            (None | Some(KindBody::Purchase), Some(_)) => {\n"
     "                return Err(Refusal::InvalidBody(\n"
     "                    \"a purchase names no receiving_user_id; a send sets kind to \\\"send\\\"\"\n"
     "                        .to_owned(),\n"
     "                ));\n"
     "            }\n",
     "            (None | Some(KindBody::Purchase), Some(_)) => OrderKind::Purchase,\n"),
    ("a send's link read by the receiving user id in lower case (V34)", STORE,
     "SELECT address FROM wallet_links WHERE app_id = $1 AND user_id = $2\"",
     "SELECT address FROM wallet_links WHERE app_id = $1 AND lower(user_id) = lower($2)\""),
    ("a send's receiving user id stored in lower case (V43)", STORE,
     ".bind(order.kind.receiving_user_id().map(UserId::as_str))",
     ".bind(order.kind.receiving_user_id().map(|u| u.as_str().to_lowercase()))"),
    ("a send to oneself found by user ids equal but for case (V38)", REQUEST,
     "                if receiving_user_id == user_id {",
     "                if receiving_user_id.as_str().eq_ignore_ascii_case(user_id.as_str()) {"),
    ("a send to oneself found by the first byte of the user ids (V39)", REQUEST,
     "                if receiving_user_id == user_id {",
     "                if receiving_user_id.as_str().as_bytes()[0] == user_id.as_str().as_bytes()[0] {"),
    ("a send that names no receiving user taken as a purchase", REQUEST,
     "            (Some(KindBody::Send), None) => {\n"
     "                return Err(Refusal::InvalidBody(\n"
     "                    \"a send names its receiving_user_id\".to_owned(),\n"
     "                ));\n"
     "            }\n",
     "            (Some(KindBody::Send), None) => OrderKind::Purchase,\n"),
    # Every route ends its transactions before it replies, on every path.
    ("a payout page message refused before its read's transaction ends", PAGE,
     PAYOUT_READ + PAYOUT_SIGN_IN + MESSAGE_REPLY, PAYOUT_READ_DROPPED + PAYOUT_SIGN_IN + MESSAGE_REPLY,
     (PAGE_ROUTES,)),
    ("a payout page proof refused before its count's transaction ends", PAGE,
     PAYOUT_COUNT + PAYOUT_SIGN_IN + PROOF_CALL, PAYOUT_COUNT_DROPPED + PAYOUT_SIGN_IN + PROOF_CALL,
     (PAGE_ROUTES,)),
    ("a payout page proof refused before its write's transaction ends", PAGE,
     PAYOUT_USED,
     "    let used = match used {\n"
     "        Ok(used) => tx.commit().await.map(|()| used).map_err(Refusal::from),\n"
     "        Err(refusal) => Err(refusal),\n"
     "    };\n", (PAGE_ROUTES,)),
    ("a link page message refused before its read's transaction ends", LINK,
     LINK_READ_ENDED + LINK_SIGN_IN + MESSAGE_REPLY, LINK_READ_DROPPED + LINK_SIGN_IN + MESSAGE_REPLY,
     (PAGE_ROUTES,)),
    ("a link page proof refused before its count's transaction ends", LINK,
     LINK_COUNT + LINK_SIGN_IN + PROOF_CALL, LINK_COUNT_DROPPED + LINK_SIGN_IN + PROOF_CALL,
     (PAGE_ROUTES,)),
    ("a link page proof refused before its write's transaction ends", LINK,
     LINK_LINKED,
     "    let linked = match linked {\n"
     "        Ok(()) => tx.commit().await.map_err(Refusal::from),\n"
     "        Err(refusal) => Err(refusal),\n"
     "    };\n", (PAGE_ROUTES,)),
    ("a link page open refused before its transaction ends", LINK,
     "    let (token, expires_at) = commit_or_roll_back(tx, opened).await?;\n",
     "    let (token, expires_at) = opened?;\n    tx.commit().await?;\n", (API_KEY_ROUTES,)),
    ("a refused key returns before its transaction ends", KEY,
     "        Err(refusal) => roll_back(tx, Err(refusal)).await,", "        Err(refusal) => Err(refusal),",
     (API_KEY_ROUTES,)),
    ("an order refused in its reads returns before the reads' transaction ends", LIB,
     "    let read = read_terms(&mut reads, app, &request_id, &order).await;\n",
     "    let read = read_terms(&mut reads, app, &request_id, &order).await;\n"
     "    if let Err(refusal) = read {\n        return Err(refusal);\n    }\n", (API_KEY_ROUTES,)),
    ("an insert refused after signing returns before its transaction ends", LIB,
     "        Err(refusal) => return roll_back(insert, Err(refusal)).await,",
     "        Err(refusal) => return Err(refusal),", (INSERT_AFTER_SIGNING,)),
    ("an order lookup replies before its transaction ends", LIB,
     "    let order = roll_back(tx, found).await?.ok_or(Refusal::OrderNotFound)?;",
     "    let order = found?.ok_or(Refusal::OrderNotFound)?;", (API_KEY_ROUTES,)),
    ("a user's order list replies before its transaction ends", LIB,
     "    let mut orders = roll_back(tx, read).await?;", "    let mut orders = read?;", (API_KEY_ROUTES,)),
    ("every refusal returns before its rollback", TRANSACTION,
     "    let ended = tx.rollback().await;\n    let value = result?;\n    ended?;\n",
     "    let value = result?;\n    tx.rollback().await?;\n", (API_KEY_ROUTES, PAGE_ROUTES)),
    ("a refusal in a write returns before its rollback", TRANSACTION,
     "        Err(error) => roll_back(tx, Err(error)).await,", "        Err(error) => Err(error),",
     (PAGE_ROUTES, OPERATOR_FUNCTIONS)),
    ("a payout change for no app returns before its transaction ends", OPERATOR,
     "    commit_or_roll_back(tx, inserted).await?;\n    Ok(PageAddress::new(origin, &token))",
     "    inserted?;\n    tx.commit().await?;\n    Ok(PageAddress::new(origin, &token))", (OPERATOR_FUNCTIONS,)),
    ("the checkout page's order route returns an order before its transaction ends", CHECKOUT_ROUTES,
     CHECKOUT_ORDER_END,
     "    let row = match row {\n        Ok(Some(row)) => Some(row),\n        row => roll_back(tx, row).await?,\n    };\n",
     (CHECKOUT_PAGE_ROUTES,)),
    ("the checkout page's order route returns a refused read before its transaction ends", CHECKOUT_ROUTES,
     CHECKOUT_ORDER_END, "    let row = row?;\n    tx.rollback().await?;\n", (CHECKOUT_PAGE_ROUTES,)),
    ("the checkout page's receiver route returns an answer before its transaction ends", CHECKOUT_ROUTES,
     CHECKOUT_RECEIVER_END,
     "    let read = match read {\n        Ok(Some(read)) => Some(read),\n"
     "        read => roll_back(tx, read).await?,\n    };\n",
     (CHECKOUT_PAGE_ROUTES,)),
    ("the checkout page's receiver route returns a refused read before its transaction ends", CHECKOUT_ROUTES,
     CHECKOUT_RECEIVER_END, "    let read = read?;\n    tx.rollback().await?;\n", (CHECKOUT_PAGE_ROUTES,)),
    # The payout page's bounds, written out in the tests.
    ("the message route's bound is 2048 bytes", PAGE,
     "pub const MAX_MESSAGE_BODY_BYTES: usize = 1024;", "pub const MAX_MESSAGE_BODY_BYTES: usize = 2048;",
     (BODY_BOUNDS,)),
    ("the message route's bound is 1023 bytes", PAGE,
     "pub const MAX_MESSAGE_BODY_BYTES: usize = 1024;", "pub const MAX_MESSAGE_BODY_BYTES: usize = 1023;",
     (BODY_BOUNDS,)),
    ("the proof route's bound is 128 KiB", PAGE,
     "pub const MAX_PROOF_BODY_BYTES: usize = 64 * 1024;", "pub const MAX_PROOF_BODY_BYTES: usize = 128 * 1024;",
     (BODY_BOUNDS,)),
    ("the proof route's bound is 64 KiB less a byte", PAGE,
     "pub const MAX_PROOF_BODY_BYTES: usize = 64 * 1024;",
     "pub const MAX_PROOF_BODY_BYTES: usize = 64 * 1024 - 1;", (BODY_BOUNDS,)),
    ("the proof route's bound is 32 KiB", PAGE,
     "pub const MAX_PROOF_BODY_BYTES: usize = 64 * 1024;", "pub const MAX_PROOF_BODY_BYTES: usize = 32 * 1024;",
     (BODY_BOUNDS,)),
    ("both payout page routes name the proof route's bound in their 413", PAGE,
     "Refusal::BodyTooLarge(limit)", "Refusal::BodyTooLarge(MAX_PROOF_BODY_BYTES)", (BODY_BOUNDS,)),
    ("a payout page body over its bound is invalid_body", PAGE,
     "if error.into_inner().is::<LengthLimitError>() {", "if !error.into_inner().is::<LengthLimitError>() {",
     (BODY_BOUNDS,)),
    ("the longest page lifetime is 25 hours", OPERATOR,
     "pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);",
     "pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(25 * 60 * 60);", (DAY_BOUND,)),
    ("the longest page lifetime is 48 hours", OPERATOR,
     "pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);",
     "pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(48 * 60 * 60);", (DAY_BOUND,)),
    ("the longest page lifetime is a day less a second", OPERATOR,
     "pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);",
     "pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60 - 1);", (DAY_BOUND,)),
    ("a registration page lives a second longer than asked", OPERATOR,
     ".bind(seconds)\n    .bind(name)", ".bind(seconds + 1)\n    .bind(name)", (DAY_BOUND,)),
    ("the lifetime refusal names a longest lifetime of one second", OPERATOR,
     "#[error(\"the page lifetime must be from 1 to {} whole seconds\", MAX_PAGE_LIFETIME.as_secs())]",
     "#[error(\"the page lifetime must be from 1 to {} whole seconds\", 1)]", (DAY_BOUND,)),
    ("a disagreement shows 300 bytes of each answer", PROVIDERS,
     "const LOGGED_ANSWER_BYTES: usize = 256;", "const LOGGED_ANSWER_BYTES: usize = 300;", (SHOWN_ANSWER,)),
    ("a disagreement shows 400 bytes of each answer", PROVIDERS,
     "const LOGGED_ANSWER_BYTES: usize = 256;", "const LOGGED_ANSWER_BYTES: usize = 400;", (SHOWN_ANSWER,)),
    ("a disagreement shows no byte of an answer", PROVIDERS,
     "const LOGGED_ANSWER_BYTES: usize = 256;", "const LOGGED_ANSWER_BYTES: usize = 0;", (SHOWN_ANSWER,)),
    ("a disagreement shows 16 bytes of each answer", PROVIDERS,
     "const LOGGED_ANSWER_BYTES: usize = 256;", "const LOGGED_ANSWER_BYTES: usize = 16;", (SHOWN_ANSWER,)),
    ("a disagreement shows an answer's last bytes, not its first", PROVIDERS,
     "let shown = &bytes[..bytes.len().min(LOGGED_ANSWER_BYTES)];",
     "let shown = &bytes[bytes.len().saturating_sub(LOGGED_ANSWER_BYTES)..];", (SHOWN_ANSWER,)),
    ("a disagreement leaves out each answer's length", PROVIDERS,
     'format!("{} bytes, {}", bytes.len(), hex::encode_prefixed(shown))',
     'format!("{}", hex::encode_prefixed(shown))', (SHOWN_ANSWER,)),
    ("a disagreement shows the primary's answer twice", PROVIDERS,
     "secondary = %secondary.logged(),", "secondary = %primary.logged(),", (SHOWN_ANSWER,)),
    ("a disagreement is logged at error level", PROVIDERS,
     WARN_CALL, WARN_CALL.replace("tracing::warn!", "tracing::error!"), (SHOWN_ANSWER,)),
    ("a disagreement is logged at debug level", PROVIDERS,
     WARN_CALL, WARN_CALL.replace("tracing::warn!", "tracing::debug!"), (SHOWN_ANSWER,)),
    ("every call is logged as a disagreement, equal answers too", PROVIDERS,
     "        if primary != secondary {\n            tracing::warn!(",
     WARN_ALWAYS + "            tracing::warn!(", (NO_DISAGREEMENT,)),
    ("an answer shorter than the shown bytes is cut with a panic", PROVIDERS,
     "let shown = &bytes[..bytes.len().min(LOGGED_ANSWER_BYTES)];", "let shown = &bytes[..LOGGED_ANSWER_BYTES];",
     (SHOWN_ANSWER,)),
    ("a disagreement is logged twice", PROVIDERS, WARN_CALL, WARN_CALL + WARN_ONLY, (SHOWN_ANSWER,)),
    ("a disagreement's answer hex has no 0x prefix", PROVIDERS,
     "hex::encode_prefixed(shown)", "hex::encode(shown)", (SHOWN_ANSWER,)),
    # No order is signed while the newest stored block of the token's chain is older than 30 s.
    ("an order signed whatever the newest block's age", LIB, STALE_BOUND, "", (STALE_BLOCK,)),
    ("an order refused once the newest block is 15 s old", LIB,
     MAX_AGE, MAX_AGE.replace("from_secs(30)", "from_secs(15)"), (FRESH_BLOCK,)),
    ("an order signed until the newest block is 60 s old", LIB,
     MAX_AGE, MAX_AGE.replace("from_secs(30)", "from_secs(60)"), (STALE_BLOCK,)),
    ("the newest block's age taken from the newest block of any chain", STORE,
     AGE_SQL, "greatest(extract(epoch FROM clock_timestamp()) - (SELECT max(block_time) FROM block_fingerprints), 0)::float8",
     (STALE_BLOCK,)),
    ("the newest block's age checked after the signer signed", LIB, *stale_refusal_after_signing(),
     (STALE_BLOCK,)),
    ("a send signed whatever the newest block's age", LIB,
     "    if block.age > MAX_NEWEST_BLOCK_AGE {",
     "    if matches!(order.kind, OrderKind::Purchase) && block.age > MAX_NEWEST_BLOCK_AGE {", (STALE_BLOCK,)),
    ("a stored order refused while the newest block is old", LIB, STORED_READ,
     "    if let Some(stored) = store::order_by_request_id(reads, app, request_id).await? {\n"
     "        let block = store::newest_block(reads, order.chain_id).await?.ok_or(Refusal::NoBlock)?;\n"
     "        if block.age > MAX_NEWEST_BLOCK_AGE {\n            return Err(Refusal::ChainReaderBehind);\n        }\n"
     "        return Ok(Read::Stored(stored));\n    }\n", (STORED_ORDER,)),
    ("a block ahead of the database's clock counted as a negative age", STORE,
     AGE_SQL, "(extract(epoch FROM clock_timestamp()) - block_time)::float8", (AHEAD_BLOCK,)),
    # No order row is committed unless the newest stored block was at most 30 s old by the
    # database's clock at the statement that read it, after the row's insert.
    ("the newest block's age counted from its transaction's start", STORE,
     AGE_SQL, AGE_SQL.replace("clock_timestamp()", "now()"), (STALLED_READ, STALLED_INSERT)),
    ("no second check of the newest block's age after the insert", LIB, SECOND_CHECK, "",
     (AGED_WHILE_SIGNED, STALLED_INSERT)),
    ("the second check tells its own row by the request hash and refuses another request's order", LIB,
     OWN_ROW, "    if stored.request_hash == order.request_hash {\n", (STORED_BY_ANOTHER,)),
    ("the second check runs after the commit", LIB, *second_check_after_commit(), (AGED_WHILE_SIGNED,)),
    ("the second check runs before the insert and its lock waits", LIB, *second_check_before_insert(),
     (STALLED_INSERT,)),
    ("the second check reads another chain's newest block", LIB,
     "insert_and_read_back(&mut insert, &new_order, order.chain_id)",
     "insert_and_read_back(&mut insert, &new_order, ChainId::new(84532))",
     (AGED_WHILE_SIGNED, FRESH_AT_INSERT)),
    ("the second check refuses a block older than 15 s", LIB,
     "        if newest.age > MAX_NEWEST_BLOCK_AGE {", "        if newest.age > MAX_NEWEST_BLOCK_AGE / 2 {",
     (FRESH_AT_INSERT,)),
    # The bound is 30 s to the microsecond, by the database's clock, at both reads.
    ("an order refused once the newest block is 25 s old", LIB,
     MAX_AGE, MAX_AGE.replace("from_secs(30)", "from_secs(25)"), (BOUND_AT_SIGNING, BOUND_AT_INSERT)),
    ("an order signed until the newest block is 31 s old", LIB,
     MAX_AGE, MAX_AGE.replace("from_secs(30)", "from_secs(31)"), (BOUND_AT_SIGNING, BOUND_AT_INSERT)),
    ("the first read refuses a newest block exactly 30 s old", LIB,
     "    if block.age > MAX_NEWEST_BLOCK_AGE {", "    if block.age >= MAX_NEWEST_BLOCK_AGE {", (BOUND_AT_SIGNING,)),
    ("the second check refuses a newest block exactly 30 s old", LIB,
     "        if newest.age > MAX_NEWEST_BLOCK_AGE {", "        if newest.age >= MAX_NEWEST_BLOCK_AGE {",
     (BOUND_AT_INSERT,)),
    ("the newest block's age counted in whole seconds, rounded down", STORE,
     AGE_SQL, AGE_SQL.replace("extract(epoch FROM clock_timestamp())", "floor(extract(epoch FROM clock_timestamp()))"),
     (BOUND_AT_SIGNING, BOUND_AT_INSERT)),
    ("the newest block's age taken from the host's clock", STORE, *host_clock_age(),
     (BOUND_AT_SIGNING, BOUND_AT_INSERT)),
    # Sends and link pages, from the second check of wallet links (X03 to X35).
    ("a send whose link became a token refused as wallet_link_changed (X03)", LIB,
     "        Some(\"orders_receiver_is_wallet\") => Refusal::ReceiverRefused,",
     "        Some(\"orders_receiver_is_wallet\") => match kind {\n"
     "            OrderKind::Purchase => Refusal::ReceiverRefused,\n"
     "            OrderKind::Send { .. } => Refusal::WalletLinkChanged,\n        },",
     ("sends::a_send_to_a_link_that_became_a_token_is_refused_as_no_wallet",)),
    ("a send to oneself found after trimming spaces (X08)", REQUEST,
     "                if receiving_user_id == user_id {",
     "                if receiving_user_id.as_str().trim() == user_id.as_str().trim() {",
     ("sends::a_send_between_user_ids_that_differ_by_a_space_is_not_a_send_to_oneself",)),
    ("a send's request hash covers the receiving user id in lower case (X10)", REQUEST,
     "                let receiving = receiving_user_id.as_str().as_bytes();",
     "                let lower = receiving_user_id.as_str().to_lowercase();\n"
     "                let receiving = lower.as_bytes();",
     ("sends::a_sends_request_hash_covers_the_receiving_user_id_whole",)),
    ("a send's request hash covers the first 64 bytes of the receiving user id (X11)", REQUEST,
     "                hash.update(receiving);", "                hash.update(&receiving[..receiving.len().min(64)]);",
     ("sends::a_sends_request_hash_covers_the_receiving_user_id_whole",)),
    ("a send's receiving user id trimmed (X12)", REQUEST,
     "                let receiving_user_id = UserId::parse(receiving_user_id)?;",
     "                let receiving_user_id = UserId::parse(receiving_user_id.trim().to_owned())?;",
     ("sends::a_sends_request_hash_covers_the_receiving_user_id_whole",)),
    ("a send under a stored request id read and signed again (X14)", LIB, STORED_READ,
     "    if let Some(stored) = store::order_by_request_id(reads, app, request_id).await? {\n"
     "        if matches!(order.kind, OrderKind::Purchase) {\n"
     "            return Ok(Read::Stored(stored));\n        }\n    }\n",
     ("sends::a_stored_send_comes_back_with_nothing_read_or_signed_again",)),
    ("the user id limit counts characters, not bytes (X17)", REQUEST,
     "!id.is_empty() && id.len() <= MAX_ID_LEN", "!id.is_empty() && id.chars().count() <= MAX_ID_LEN",
     ("sends::a_receiving_user_id_is_at_most_255_bytes",)),
    ("the wallet_linked message carries the user id in lower case (X21)", LINK,
     "            user_id: &user_id,\n            old_address:",
     "            user_id: &user_id.to_lowercase(),\n            old_address:",
     ("link_pages::the_wallet_linked_message_keeps_the_case_of_the_user_id",)),
    ("a link proof takes a signature without its 0x prefix (X24)", LINK,
     "        .strip_prefix(\"0x\")\n        .and_then(|digits| hex::decode(digits).ok())",
     "        .strip_prefix(\"0x\")\n        .or(Some(body.signature.as_str()))\n"
     "        .and_then(|digits| hex::decode(digits).ok())",
     ("link_pages::a_link_proof_takes_only_the_0x_form_of_a_signature",)),
    ("a page lifetime keeps its milliseconds as one more second (X35)", OPERATOR,
     "let seconds = i64::try_from(lifetime.as_secs()).ok()?;",
     "let seconds = i64::try_from(lifetime.as_secs() + u64::from(lifetime.subsec_nanos() > 0)).ok()?;",
     ("link_pages::a_page_lifetime_counts_whole_seconds_only",)),
    # The checkout page's routes: one app's rows, the receiver as it is now, nothing cached.
    ("the order route for the page reads through the worker pool", CHECKOUT_ROUTES,
     "    let mut tx = api.pool.begin(app).await?;\n    let row: Result<Option<PageOrderRow>",
     "    let mut tx = api.worker.begin().await?;\n    let row: Result<Option<PageOrderRow>"),
    ("the receiver check reads through the worker pool", CHECKOUT_ROUTES,
     "    let mut tx = api.pool.begin(app).await?;\n    let read: Result<Option<ReceiverRow>",
     "    let mut tx = api.worker.begin().await?;\n    let read: Result<Option<ReceiverRow>"),
    ("a send's receiver checked against the app's payout wallet", CHECKOUT_ROUTES,
     "WHEN 'send' THEN (SELECT l.address FROM wallet_links l \\\n"
     "                     WHERE l.app_id = o.app_id AND l.user_id = o.receiving_user_id)",
     "WHEN 'send' THEN (SELECT a.payout_wallet FROM apps a WHERE a.id = o.app_id)"),
    ("a send's receiver checked against the sender's link", CHECKOUT_ROUTES,
     "l.user_id = o.receiving_user_id", "l.user_id = o.user_id"),
    ("a receiving user with no linked wallet counted as current", CHECKOUT_ROUTES,
     "             END, false), \\", "             END, true), \\"),
    ("the receiver check always answers current", CHECKOUT_ROUTES,
     "    if !current {\n", "    if false {\n"),
    # The receiver check: signed only for a current receiver, over the stored order, dated from
    # the newest stored block of the order's chain, and signed after the read's transaction ends.
    ("a receiver check signed while the receiver is not current", CHECKOUT_ROUTES,
     *check_signed_while_not_current(), (RECEIVER_REPLACED,)),
    ("a receiver check dated by the database's clock", CHECKOUT_ROUTES,
     RECEIVER_NEWEST_BLOCK, "floor(extract(epoch FROM now()))::numeric", (RECEIVER_DATED,)),
    ("a receiver check dated by the host's clock", CHECKOUT_ROUTES,
     "    let block_time = block_time.ok_or(Refusal::NoBlock)?.0;\n",
     "    let block_time = block_time.ok_or(Refusal::NoBlock)?.0;\n"
     "    let block_time = U256::from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)"
     ".map_or(block_time.saturating_to::<u64>(), |now| now.as_secs()));\n",
     (RECEIVER_DATED,)),
    ("a receiver check dated at the newest block's time, not before it", CHECKOUT_ROUTES,
     "const RECEIVER_CHECK_BACKDATE: Duration = Duration::from_secs(10);",
     "const RECEIVER_CHECK_BACKDATE: Duration = Duration::from_secs(0);", (RECEIVER_DATED,)),
    ("a receiver check dated 20 seconds before the newest block", CHECKOUT_ROUTES,
     "const RECEIVER_CHECK_BACKDATE: Duration = Duration::from_secs(10);",
     "const RECEIVER_CHECK_BACKDATE: Duration = Duration::from_secs(20);", (RECEIVER_DATED,)),
    ("a receiver check dated from another chain's newest block", CHECKOUT_ROUTES,
     "WHERE b.chain_id = t.chain_id", "WHERE b.chain_id <> t.chain_id", (RECEIVER_DATED, RECEIVER_NO_BLOCK)),
    ("a receiver check signed over the app's payout wallet, not the stored receiver", CHECKOUT_ROUTES,
     "             o.receiver, t.address,",
     "             (SELECT a.payout_wallet FROM apps a WHERE a.id = o.app_id), t.address,",
     (RECEIVER_DATED, RECEIVER_LINK_CHANGE)),
    ("the receiver check signed inside the read's transaction", CHECKOUT_ROUTES,
     *signer_inside_the_read(), (RECEIVER_SIGNED_OUTSIDE,)),
    # The receiver check is signed for the order's own checkout contract with the engine's key,
    # and refused when that contract names another signer.
    ("a receiver check signed for the engine's own contract, whatever the order's", CHECKOUT_ROUTES,
     "        .for_deployment(order_contract)\n",
     "        .for_deployment(CheckoutDeployment {\n"
     "            contract: api.signer.deployment().contract,\n"
     "            ..order_contract\n"
     "        })\n",
     (SAME_KEY_ROUTE, SAME_KEY_BATCH, SAME_KEY_PERMIT)),
    ("a receiver check signed although the order's contract names another signer", CHECKOUT_ROUTES,
     "        .for_deployment(order_contract)\n",
     "        .for_deployment(CheckoutDeployment {\n"
     "            signer: api.signer.deployment().signer,\n"
     "            ..order_contract\n"
     "        })\n",
     (OTHER_KEY_ROUTE, OTHER_KEY_PAGE)),
    ("a signer for another deployment made whatever that deployment's signer", "../honist-checkout/src/signer.rs",
     "        Self::new(deployment, Arc::clone(&self.key))\n",
     "        Ok(Self {\n            deployment,\n            key: Arc::clone(&self.key),\n        })\n",
     (OTHER_KEY_ROUTE, OTHER_KEY_PAGE)),
    ("a receiver check with no stored block dated at time zero, not refused", CHECKOUT_ROUTES,
     "    let block_time = block_time.ok_or(Refusal::NoBlock)?.0;\n",
     "    let block_time = block_time.map_or(U256::from(RECEIVER_CHECK_BACKDATE.as_secs()), |time| time.0);\n",
     (RECEIVER_NO_BLOCK,)),
    ("the page's order can be cached", CHECKOUT_ROUTES,
     "    ([(CACHE_CONTROL, NO_STORE)], read_order(&api, ids).await)", "    read_order(&api, ids).await"),
    ("the receiver check can be cached", CHECKOUT_ROUTES,
     "    (\n        [(CACHE_CONTROL, NO_STORE)],\n        receiver_current(&api, ids).await,\n    )",
     "    receiver_current(&api, ids).await"),
    ("the checkout page can be framed by its own origin", CHECKOUT_ROUTES,
     "        (X_FRAME_OPTIONS, \"DENY\".to_owned()),", "        (X_FRAME_OPTIONS, \"SAMEORIGIN\".to_owned()),"),
    ("the checkout page sends its address as the referrer", CHECKOUT_ROUTES,
     "(REFERRER_POLICY, \"no-referrer\".to_owned())", "(REFERRER_POLICY, \"unsafe-url\".to_owned())"),
    ("the checkout page runs inline scripts", CHECKOUT_ROUTES,
     "script-src 'self'; style-src", "script-src 'self' 'unsafe-inline'; style-src"),
    ("the checkout page connects to any host", CHECKOUT_ROUTES,
     "&format!(\"'self' {}\", self.0.origin()", "&format!(\"* {}\", self.0.origin()"),
    ("the checkout page takes strings as HTML", CHECKOUT_ROUTES,
     "frame-ancestors 'none'; require-trusted-types-for 'script'; \\", "frame-ancestors 'none'; \\"),
    ("the policy carries the page node's path, where a ';' adds a directive", CHECKOUT_ROUTES,
     "self.0.origin().ascii_serialization()", "self.0.as_str().trim_end_matches('/')"),
    ("a page node over http to a public host accepted", CHECKOUT_ROUTES,
     "        if !https_or_loopback(&url) {", "        if false {"),
    ("a page node with a user name, password, or fragment accepted", CHECKOUT_ROUTES,
     "if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {",
     "if false {"),
    ("the page pays one base unit more than the order signs", CHECKOUT_ROUTES,
     "amount: amount.0.get().to_string(),",
     "amount: (amount.0.get() + alloy_primitives::U256::from(1u8)).to_string(),"),
    ("the page's deadline one second later than the order signs", CHECKOUT_ROUTES,
     "deadline: deadline.0.unix_seconds().to_string(),",
     "deadline: (deadline.0.unix_seconds() + 1).to_string(),"),
    ("the page's order id as UUID text, not its 16 bytes", CHECKOUT_ROUTES,
     "order_id: hex::encode_prefixed(id.to_bytes16()),", "order_id: id.as_uuid().to_string(),"),
    ("the page's receiver read from the app's payout wallet", CHECKOUT_ROUTES,
     "SELECT o.kind::text, o.status::text, o.receiver, o.amount",
     "SELECT o.kind::text, o.status::text, a.payout_wallet, o.amount"),
    ("the page's pay cutoff always zero", CHECKOUT_ROUTES,
     "pay_cutoff_seconds: api.pay_cutoff_seconds.to_string(),", "pay_cutoff_seconds: 0.to_string(),"),
    ("a malformed app id refused unlike an unknown order", CHECKOUT_ROUTES,
     "let app = Uuid::try_parse(&app).map_err(|_| Refusal::OrderNotFound)?;",
     "let app = Uuid::try_parse(&app).map_err(|_| Refusal::NotFound)?;"),
    # The checkout page asks the wallet only for the exact approval and payment the order names.
    ("the batch approves one base unit more than the amount", PAGE_CHECKOUT,
     "      { to: order.token, data: approveData(order.checkout, order.amount) },",
     "      { to: order.token, data: approveData(order.checkout, order.amount + 1n) },"),
    ("the exact approval names the token as spender", PAGE_CHECKOUT,
     "    const approval = sendTransaction(payer, order.token, approveData(order.checkout, order.amount));",
     "    const approval = sendTransaction(payer, order.token, approveData(order.token, order.amount));"),
    ("the request check lets an approval of any amount through", PAGE_CHECKOUT,
     "    return tx.data === approveData(order.checkout, order.amount);",
     "    return tx.data.slice(0, 74) === approveData(order.checkout, order.amount).slice(0, 74);"),
    ("the request check lets a transaction carry ETH", PAGE_CHECKOUT,
     "!sameJson(Object.keys(tx).sort(), TRANSACTION_FIELDS) || tx.from !== payer", "tx.from !== payer"),
    ("the checked wallet forwards a refused request", PAGE_CHECKOUT,
     "      if (!allowed) {", "      if (false) {"),
    # A batch the wallet refused goes on to the permit, and any other error at the batch may
    # follow a batch the wallet sent.
    *[(f"a batch refused with {code} ends the payment", PAGE_CHECKOUT, f"  {name},\n", "")
      for code, name in PAGE_BATCH_REFUSALS],
    ("another error at the batch goes on to the permit", PAGE_CHECKOUT,
     PAGE_BATCH_ERROR, "        if (userRejected(error)) throw error;\n"),
    ("a rejected capabilities request goes on to another method", PAGE_CHECKOUT,
     PAGE_CAPABILITIES_CATCH, PAGE_CAPABILITIES_CATCH.replace("userRejected(error) || ", "")),
    ("the batch used when the atomic capability is unsupported", PAGE_CHECKOUT,
     "const ATOMIC_STATUSES = [\"supported\", \"ready\"];",
     "const ATOMIC_STATUSES = [\"supported\", \"ready\", \"unsupported\"];"),
    ("the permit used when its domain differs from the token's", PAGE_CHECKOUT,
     " && domainSeparator(domain) === reads.separator) {", ") {"),
    ("a 64-byte permit signature taken, its last byte as the recovery id", PAGE_CHECKOUT,
     "  if (bytes.length !== SIGNATURE_BYTES) {\n    return null;\n  }\n  let v = BigInt(bytes[SIGNATURE_BYTES - 1]);",
     "  if (bytes.length !== SIGNATURE_BYTES && bytes.length !== SIGNATURE_BYTES - 1) {\n    return null;\n  }\n"
     "  let v = BigInt(bytes[bytes.length - 1]);",
     (PAGE_SCRIPTS,)),
    ("a permit signature longer than 65 bytes cut to 65", PAGE_CHECKOUT,
     "  if (bytes.length !== SIGNATURE_BYTES) {", "  if (bytes.length < SIGNATURE_BYTES) {",
     (PAGE_SCRIPTS, BASE_ACCOUNT_LONG_PERMIT)),
    ("the payment sent before the approval is in a block", PAGE_CHECKOUT,
     "    await waitForApproval(await send(approval, \"approval\"));", "    await send(approval, \"approval\");"),
    ("an allowance equal to the amount approved again", PAGE_CHECKOUT,
     "  if (reads.allowance < order.amount) {", "  if (reads.allowance <= order.amount) {"),
    ("a retired checkout contract not checked", PAGE_CHECKOUT,
     "  if (reads.retired) return \"retired\";\n", ""),
    ("the pay cutoff left out of the deadline check", PAGE_CHECKOUT,
     "reads.blockTime + order.payCutoff >= order.deadline", "reads.blockTime >= order.deadline"),
    ("a newest block at the deadline taken as time to pay", PAGE_CHECKOUT,
     "reads.blockTime + order.payCutoff >= order.deadline", "reads.blockTime + order.payCutoff > order.deadline"),
    ("a blacklisted receiver not checked", PAGE_CHECKOUT,
     "  if (reads.receiverBlacklisted) return \"receiver_blacklisted\";\n", ""),
    ("a balance one base unit short taken as enough", PAGE_CHECKOUT,
     "  if (reads.balance < order.amount) return \"balance\";",
     "  if (reads.balance + 1n < order.amount) return \"balance\";"),
    ("the receiver's blacklist read for the payer", PAGE_CHECKOUT,
     "    ethCall(order.token, calls.isBlacklisted(order.receiver)),",
     "    ethCall(order.token, calls.isBlacklisted(payer)),"),
    ("the balance read for the checkout contract, not the payer", PAGE_CHECKOUT,
     "    ethCall(order.token, calls.balanceOf(payer)),", "    ethCall(order.token, calls.balanceOf(order.checkout)),"),
    # The checks right before each request that spends, and the node's run of the payment.
    *checks_left_out(),
    ("the permit signed over the pay click's reads, not the newest", PAGE_CHECKOUT,
     "    ({ reads, window } = passed);\n", "    reads ??= passed.reads;\n    window = passed.window;\n"),
    ("a payer that is the order's receiver not stopped", PAGE_CHECKOUT,
     "    if (payer === order.receiver) throw new Stopped(\"payer_is_receiver\");\n", ""),
    ("payWithPermit not run on the node before the wallet sends it", PAGE_CHECKOUT,
     "  if (transaction?.to === order.checkout) {",
     f"  if (transaction?.to === order.checkout && {page_pays('transaction')}) {{", (PAGE_SCRIPTS,)),
    ("pay not run on the node before the wallet sends it", PAGE_CHECKOUT,
     "  if (transaction?.to === order.checkout) {",
     f"  if (transaction?.to === order.checkout && !({page_pays('transaction')})) {{", (PAGE_SCRIPTS,)),
    ("a payWithPermit that reverts on the node ends the payment", PAGE_CHECKOUT,
     "    if (error instanceof Stopped && error.reason === PAYMENT_REVERTS && [null, PERMIT_FAILED].includes(error.contractError)) return null;\n",
     "", (PAGE_SCRIPTS,)),
    ("the node's revert of the payment's run taken as a result", PAGE_RPC,
     "      results[id] = new Reverted(", "      results[id] = (answer.error.data) ?? new Reverted("),
    # The node's run of a payment that reverts with the checkout contract's own error stops the
    # payment: an approval cannot change that answer, but for PermitFailed.
    ("the checkout contract's errors in payWithPermit's run go on to the exact approval", PAGE_CHECKOUT,
     " && [null, PERMIT_FAILED].includes(error.contractError)) return null;", ") return null;",
     (CHECKOUT_ERROR_RUN, PAGE_SCRIPTS)),
    ("PermitFailed in payWithPermit's run stops the payment", PAGE_CHECKOUT,
     "[null, PERMIT_FAILED].includes(error.contractError)", "[null].includes(error.contractError)",
     (SMART_ACCOUNT, PAGE_SCRIPTS)),
    ("InvalidSignature left out of the page's list of the checkout contract's errors", PAGE_ABI,
     "  \"InvalidSignature(bytes16)\",\n", "", (CHECKOUT_ERROR_RUN, PAGE_SCRIPTS)),
    # The page's list against contracts/src/ICheckout.sol, both ways: ZeroSigner comes only from
    # the constructor, so no payment's run shows it missing.
    ("ZeroSigner left out of the page's list of the checkout contract's errors", PAGE_ABI,
     "  \"ZeroSigner()\",\n", "", (PAGE_SCRIPTS,)),
    ("an error ICheckout.sol does not declare in the page's list of the checkout contract's errors", PAGE_ABI,
     "  \"InvalidReceiverCheckSignature(bytes16)\",\n];",
     "  \"InvalidReceiverCheckSignature(bytes16)\",\n  \"OrderUnknown(bytes16)\",\n];", (PAGE_SCRIPTS,)),
    ("ReceiverCheckOutsideWindow in the node's run shown as a payment that reverts", PAGE_CHECKOUT,
     "checkoutError(reads.revert) === OUTSIDE_WINDOW ? RECEIVER_CHECK_WINDOW : PAYMENT_REVERTS",
     "PAYMENT_REVERTS", (WINDOW_ERROR_RUN, PAGE_SCRIPTS)),
    # Each payment carries the check of the engine's answer fetched right before it, while the
    # newest block is 0 to 40 seconds after its checkedAt, and the guard lets through only that
    # check.
    ("a request built with the check of the engine's first answer", PAGE_CHECKOUT,
     "    const check = receiver?.check ?? null;\n",
     "    const check = (receiver?.check ?? null) === null ? null : (spendCheck.first ??= receiver.check);\n",
     (LATE_BATCH, LATE_PERMIT, LATE_PAY, PAGE_SCRIPTS)),
    ("the page's window on the receiver check left out", PAGE_CHECKOUT, PAGE_WINDOW_CHECK, "",
     (CHECK_41_SECONDS, CHECK_AFTER_THE_BLOCK, PAGE_SCRIPTS)),
    ("the page's window on the receiver check 41 seconds", PAGE_CHECKOUT,
     "export const RECEIVER_CHECK_MAX_AGE_SECONDS = 40n;", "export const RECEIVER_CHECK_MAX_AGE_SECONDS = 41n;",
     (CHECK_41_SECONDS, PAGE_SCRIPTS)),
    # 30 seconds is the engine's own bound on its newest block for a new order, without the
    # check's 10 seconds of backdate: a check of an order the engine just created can be 40 old.
    ("the page's window on the receiver check 30 seconds", PAGE_CHECKOUT,
     "export const RECEIVER_CHECK_MAX_AGE_SECONDS = 40n;", "export const RECEIVER_CHECK_MAX_AGE_SECONDS = 30n;",
     (CHECK_40_SECONDS, PAGE_SCRIPTS)),
    ("the page's window refuses a check exactly 40 seconds old", PAGE_CHECKOUT,
     "age <= RECEIVER_CHECK_MAX_AGE_SECONDS", "age < RECEIVER_CHECK_MAX_AGE_SECONDS",
     (CHECK_40_SECONDS, PAGE_SCRIPTS)),
    ("the page's window lets a check dated after the newest block through", PAGE_CHECKOUT,
     "  return age >= 0n && age <= RECEIVER_CHECK_MAX_AGE_SECONDS;",
     "  return age <= RECEIVER_CHECK_MAX_AGE_SECONDS;", (CHECK_AFTER_THE_BLOCK, PAGE_SCRIPTS)),
    ("the page's window skipped at the pay click", PAGE_CHECKOUT,
     "    if (!inWindow(reads.blockTime, check.checkedAt))",
     "    if (build !== null && !inWindow(reads.blockTime, check.checkedAt))",
     (CHECK_41_SECONDS, CHECK_AFTER_THE_BLOCK, PAGE_SCRIPTS)),
    ("a receiver check outside the page's window offers no retry", PAGE_MAIN,
     "  RECEIVER_CHECK_WINDOW,\n];", "];", (CHECK_41_SECONDS, CHECK_AFTER_THE_BLOCK)),
    # An order whose checkout contract names another signing key than the engine's: a final text,
    # no retry, and no wallet request.
    ("a retry offered for an order of a contract replaced with another key", PAGE_MAIN,
     "  RECEIVER_CHECK_WINDOW,\n];", "  RECEIVER_CHECK_WINDOW,\n  SIGNING_KEY_ROTATED,\n];", (OTHER_KEY_PAGE,)),
    ("the engine's refusal for a contract replaced with another key read as an engine with no answer",
     PAGE_MAIN, "engine(receiverPath, HTTP_CONFLICT)", "engine(receiverPath)", (OTHER_KEY_PAGE,)),
    ("the page asks the wallet after the refusal for a contract replaced with another key, at the pay click",
     PAGE_CHECKOUT,
     "    if (receiver.keyRotated) throw new Stopped(SIGNING_KEY_ROTATED);\n",
     "    if (receiver.keyRotated && build === null) return { reads, request: null, window: null };\n"
     "    if (receiver.keyRotated) throw new Stopped(SIGNING_KEY_ROTATED);\n",
     (OTHER_KEY_PAGE, PAGE_SCRIPTS)),
    ("the wallet's guard lets a payment carry any check", PAGE_CHECKOUT,
     PAGE_GUARD_CALL,
     PAGE_CARRIED_CHECK
     + "        const tx = method === \"eth_sendTransaction\" && params?.[0]?.to === order.checkout ? params[0] : "
       "method === \"wallet_sendCalls\" ? params?.[0]?.calls?.[1] : null;\n"
     + PAGE_GUARD_CALL.replace("check: checkOf()", "check: tx ? carried(tx.data) : checkOf()"),
     (PAGE_SCRIPTS,)),
    ("the wallet's guard lets a payment carry the check of the engine's earlier answer too", PAGE_CHECKOUT,
     PAGE_GUARD_CALL,
     "        const latest = checkOf();\n"
     "        if (latest !== null && latest !== checkedWallet.current) {\n"
     "          checkedWallet.earlier = checkedWallet.current ?? null;\n"
     "          checkedWallet.current = latest;\n"
     "        }\n"
     + PAGE_GUARD_CALL.replace(" });\n", " }) ||\n"
       "          allowedRequest(method, params, order, { payer: payerOf(), batchId, check: checkedWallet.earlier ?? null });\n"),
     (PAGE_SCRIPTS,)),
    ("the time left counted from the node's answer, not from the check's end", PAGE_CHECKOUT,
     "Math.floor(Number(end - blockTime) - sinceRead", "Math.floor(Number(RECEIVER_CHECK_LIFETIME_SECONDS) - sinceRead",
     (LATE_BATCH, LATE_PERMIT, LATE_PAY, PAGE_SCRIPTS)),
    ("no text to reject the request once no time is left", PAGE_CHECKOUT,
     "  if (seconds > 0) {", "  if (seconds >= 0) {", (PAGE_SCRIPTS,)),
    # The time to confirm ends 6 seconds before the earlier of the check's end and the order's
    # deadline less its pay cutoff, counted by the larger of the two clocks' times since the read.
    ("the order's deadline left out of the time to confirm", PAGE_CHECKOUT,
     "  return checkEnd < deadlineEnd ? checkEnd : deadlineEnd;", "  return checkEnd;",
     (DEADLINE_TIME_LEFT, PAGE_SCRIPTS)),
    ("the later of the check's end and the order's deadline taken as the end of the time to confirm",
     PAGE_CHECKOUT,
     "  return checkEnd < deadlineEnd ? checkEnd : deadlineEnd;",
     "  return checkEnd > deadlineEnd ? checkEnd : deadlineEnd;", (DEADLINE_TIME_LEFT, PAGE_SCRIPTS)),
    ("the pay cutoff left out of the time to confirm", PAGE_CHECKOUT,
     "  const deadlineEnd = order.deadline - order.payCutoff;", "  const deadlineEnd = order.deadline;",
     (PAGE_SCRIPTS,)),
    ("the margin before the end left out of the time left", PAGE_CHECKOUT,
     " - sinceRead - CONFIRM_MARGIN_SECONDS));", " - sinceRead));",
     (DEADLINE_TIME_LEFT, LATE_BATCH, LATE_PERMIT, LATE_PAY, PAGE_SCRIPTS)),
    ("the time left counted by the monotonic clock alone", PAGE_CHECKOUT,
     "Math.max(now.monotonic - readAt.monotonic, now.wall - readAt.wall)", "(now.monotonic - readAt.monotonic)",
     (PAGE_SCRIPTS,)),
    ("the time left counted by the wall clock alone", PAGE_CHECKOUT,
     "Math.max(now.monotonic - readAt.monotonic, now.wall - readAt.wall)", "(now.wall - readAt.wall)",
     (PAGE_SCRIPTS,)),
    ("one second left shown as 1 seconds", PAGE_CHECKOUT,
     "${seconds === 1 ? \"second\" : \"seconds\"}", "seconds", (PAGE_SCRIPTS,)),
    # The fee estimate counts the gas the receiver check adds to a permit pay.
    ("the fee estimate without the receiver check's gas", PAGE_MAIN,
     "const FEE_GAS_UNITS = 170_278n + 7_894n;", "const FEE_GAS_UNITS = 170_278n;", (FEE_SHOWN,)),
    # Every wait ends, and the page watches what it sent.
    ("the node's requests have no time limit", PAGE_RPC,
     "      signal: answerTimeLimit(),\n", ""),
    ("the engine's requests have no time limit", PAGE_MAIN,
     "credentials: \"omit\", signal: answerTimeLimit() });", "credentials: \"omit\" });"),
    ("the approval wait ends only on its own hash's receipt", PAGE_CHECKOUT,
     "({ failed: failedIn(receipt), allowance: decodeUint(allowance) })",
     "({ failed: failedIn(receipt), allowance: receipt?.status === RECEIPT_SUCCESS ? order.amount : 0n })"),
    ("the approval wait has no time limit", PAGE_CHECKOUT,
     "    if (now() >= giveUpAt) throw new ApprovalMissing(\"the approval has not reached the chain\");\n", ""),
    ("a failed approval receipt not seen", PAGE_CHECKOUT,
     "      if (seen.failed !== null) throw", "      if (false) throw"),
    ("a payment transaction that failed on chain not shown", PAGE_CHECKOUT,
     "      return block === null ? null : { block };", "      return null;"),
    ("a batch that failed on chain not shown", PAGE_CHECKOUT,
     "        if (!Number.isInteger(answer?.status) || answer.status < CALLS_FAILED_FROM) return null;",
     "        return null;"),
    # EIP-5792 lets a wallet give an atomic batch's receipts as one receipt object.
    ("a failed batch's one receipt object taken as no receipts", PAGE_CHECKOUT,
     "Array.isArray(receipts) ? receipts : [receipts]", "Array.isArray(receipts) ? receipts : []"),
    ("a failed batch's one receipt object taken as no news", PAGE_CHECKOUT,
     "Array.isArray(receipts) ? receipts : [receipts]", "receipts"),
    ("a batch's status asked by any id", PAGE_CHECKOUT,
     "      return batchId !== null && sameJson(params, [batchId]);", "      return payer !== null;"),
    # No text sends a user to a new order while this one may be paid.
    ("the receiver check's answer ignored", PAGE_CHECKOUT,
     "  if (!json.receiver_current) {\n    return { current: false, check: null };\n  }\n", ""),
    ("an engine with no answer taken as a current receiver with the earlier check", PAGE_MAIN,
     PAGE_LATEST_CHECK,
     "  const answer = await engine(receiverPath, HTTP_CONFLICT).then(parseReceiver, () => ({ current: true, check: latestCheck }));\n"
     "  latestCheck = answer.check;\n", (ENGINE_REFUSES, ENGINE_SILENT)),
    ("an engine with no answer shown as a changed receiver", PAGE_CHECKOUT,
     "    if (receiver === null) throw new Stopped(\"engine_unreachable\");",
     "    if (receiver === null) throw new Stopped(\"receiver_changed\");"),
    ("the receiver check outranks a payment on the chain", PAGE_CHECKOUT,
     PAGE_NODE_CHECK + PAGE_NODE_STOP + PAGE_ENGINE_CHECK,
     PAGE_ENGINE_CHECK + PAGE_NODE_CHECK + PAGE_NODE_STOP),
    ("a payment on the chain refused, not watched until the engine says paid", PAGE_MAIN,
     "  if (error instanceof Stopped && error.reason === ON_CHAIN) return watch(ON_CHAIN);\n", ""),
    ("a payment on the chain shown paid before the engine says so", PAGE_MAIN,
     "error.reason === ON_CHAIN) return watch(ON_CHAIN);", "error.reason === ON_CHAIN) return show(\"unsafe\");"),
    ("any failure at load shown as an order not found", PAGE_MAIN,
     "      refuse(\"load_failed\", load);", "      show(\"unavailable\");"),
    ("an order not found at load shown as not loaded", PAGE_MAIN,
     "    if (error instanceof EngineError && error.status === HTTP_NOT_FOUND) {", "    if (false) {"),
    ("an unconfirmed receiver offers no retry", PAGE_MAIN,
     "  \"engine_unreachable\",\n", ""),
    ("a failed read at the pay click offers no retry", PAGE_MAIN,
     "  \"node_unreachable\",\n", ""),
    # A wallet that cannot sign the permit still pays by exact approval; only the user's rejection
    # ends the payment there.
    ("any permit signature error ends the payment", PAGE_CHECKOUT,
     PAGE_PERMIT_CATCH,
     PAGE_PERMIT_CATCH.replace("if (userRejected(error) || unauthorized(error) || error instanceof Stopped) ", "")),
    ("a rejection at the permit signature goes on to exact approval", PAGE_CHECKOUT,
     PAGE_PERMIT_CATCH, PAGE_PERMIT_CATCH.replace("userRejected(error) || ", "")),
    # An error 4100 at a request that does not send ends the try, and is never a way the wallet
    # lacks (`payOrder`).
    ("a 4100 at the capabilities request taken as a wallet with no batch", PAGE_CHECKOUT,
     PAGE_CAPABILITIES_CATCH, PAGE_CAPABILITIES_CATCH.replace(" || unauthorized(error)", ""),
     (PAGE_SCRIPTS,)),
    ("a 4100 at the permit signature taken as a wallet with no permit", PAGE_CHECKOUT,
     PAGE_PERMIT_CATCH, PAGE_PERMIT_CATCH.replace(" || unauthorized(error)", ""),
     (PAGE_SCRIPTS, BASE_ACCOUNT_4100_PERMIT)),
    # A wallet on another network can be tried again, and its chain id is read as a number.
    ("a wallet on another chain at the pay click offers no retry", PAGE_MAIN,
     "  \"wrong_chain\",\n", ""),
    ("a wallet on another chain at connect offers no retry", PAGE_MAIN,
     "refuse(\"wrong_chain\", () => connect(chosen));", "refuse(\"wrong_chain\");"),
    ("a wallet's chain id with leading zeros refused", PAGE_ABI,
     "const CHAIN_ID_TEXT = /^0x[0-9a-fA-F]+$/;", "const CHAIN_ID_TEXT = /^0x(?:0|[1-9a-fA-F][0-9a-fA-F]*)$/;"),
    ("the wallet's chain id read by its last five digits, so another chain's id with a leading zero passes",
     PAGE_CHECKOUT, "  return parseChainId(answer);", "  return BigInt(`0x${answer.slice(-5)}`);"),
    # The page says that nothing was paid only when a read of the chain at or after the failure
    # shows no payment of the order.
    ("payment_failed shown without a read of the chain", PAGE_MAIN,
     "() => nothingPaid(\"payment_failed\", failure.block, pay)", "() => refuse(\"payment_failed\", pay)"),
    ("approval_failed shown without a read of the chain", PAGE_MAIN,
     "return nothingPaid(\"approval_failed\", error.block);", "return refuse(\"approval_failed\");"),
    ("approval_missing shown without a read of the chain", PAGE_MAIN,
     "return nothingPaid(\"approval_missing\", null, pay);", "return refuse(\"approval_missing\", pay);"),
    ("the read after a failure ignores the order's payer", PAGE_CHECKOUT,
     "  return paidBy !== ZERO_ADDRESS;\n}", "  return false;\n}"),
    ("a read after a failure that got no answer shown as nothing paid", PAGE_CHECKOUT,
     "  } catch {\n    throw new Stopped(\"node_unreachable\");\n  }", "  } catch {\n    return false;\n  }"),
    ("a read after a failure from a node behind the failure's block trusted", PAGE_CHECKOUT,
     "  if (block !== null && newest < block) throw new Stopped(\"node_unreachable\");\n", ""),
    ("the failed payment's block left out of the read after it", PAGE_CHECKOUT,
     "      return block === null ? null : { block };", "      return block === null ? null : { block: null };"),
    ("the failed payment's block not passed to the read after it", PAGE_MAIN,
     "nothingPaid(\"payment_failed\", failure.block, pay)", "nothingPaid(\"payment_failed\", null, pay)"),
    ("the failed batch's block left out of the read after it", PAGE_CHECKOUT,
     "        return { block };", "        return { block: null };"),
    ("the failed approval's block left out of the read after it", PAGE_CHECKOUT,
     "throw new ApprovalFailed(seen.failed);", "throw new ApprovalFailed(null);"),
    ("the failed approval's block not passed to the read after it", PAGE_MAIN,
     "nothingPaid(\"approval_failed\", error.block)", "nothingPaid(\"approval_failed\", null)"),
    # An error after a request that sends may follow a payment the wallet sent: the page says so,
    # offers a retry, and watches the engine and the order's payer, one watch at a time.
    ("an error after a send shown as a plain wallet error with no watch", PAGE_MAIN,
     "  if (error instanceof MaybeSent) return maybeSent(error.cause);\n", ""),
    ("the watch of a payment that may have been sent never reads the chain's payer", PAGE_MAIN,
     "  const paid = await paidOnChain({ order, readNode, block: null }).catch(() => false);",
     "  const paid = false;"),
    ("the watch never reads the engine", PAGE_MAIN,
     "      latest = parseOrder(await engine(orderPath));", "      latest = null;"),
    ("a wallet error offers no retry", PAGE_MAIN,
     "  return [\"wallet_error\", retry, MESSAGES.wallet_error", "  return [\"wallet_error\", null, MESSAGES.wallet_error"),
    ("a watch goes on beside the one the retry starts", PAGE_MAIN,
     "  const ended = () => own !== watching;", "  const ended = () => false;"),
    # After such an error, every later stop in the page load keeps its text and retry, says first
    # that the payment sent earlier may still arrive, and watches the engine and the order's payer.
    # Every stop goes through `refuse`, from two places a pay click ends at: `stopped`, for a
    # check's reason, a rejection, the page's own refusal of a request, and a wallet error, and
    # `nothingPaid`, for the texts that say nothing was paid.
    ("an error after a send not remembered for the stops after it", PAGE_MAIN,
     "  maybeSentEarlier = true;\n", ""),
    ("a stop after an error after a send shows no watch", PAGE_MAIN,
     PAGE_STOP_WATCH, "  show(\"refused\", { reason, text: MESSAGES.sent_earlier + text, retry });\n  return undefined;\n"),
    ("the watch of a stop after an error after a send never reads the chain's payer", PAGE_MAIN,
     "retry }, next: payerOnChain });", "retry } });"),
    ("the watch of a stop after an error after a send never reads the engine", PAGE_MAIN,
     "      latest = parseOrder(await engine(orderPath));",
     "      latest = state === \"refused\" ? null : parseOrder(await engine(orderPath));"),
    ("a stop after an error after a send does not say the payment may still arrive", PAGE_MAIN,
     "text: MESSAGES.sent_earlier + text,", "text,"),
    ("a stop with no error after a send before it watches and says the payment may still arrive", PAGE_MAIN,
     "let maybeSentEarlier = false;", "let maybeSentEarlier = true;"),
    ("the stops of stopped left out of the watch after an error after a send", PAGE_MAIN,
     "  return refuse(...refusalOf(error, retry));\n",
     "  const [reason, again = null, text] = refusalOf(error, retry);\n"
     "  show(\"refused\", { reason, text, retry: again });\n  return undefined;\n"),
    ("a failed approval after an error after a send shows its stop without the watch", PAGE_MAIN,
     PAGE_NOTHING_PAID_STOP,
     "  if (reason === \"approval_failed\") {\n"
     "    show(\"refused\", { reason, text: (maybeSentEarlier ? MESSAGES.sent_earlier : \"\") + MESSAGES[reason], retry });\n"
     "    return undefined;\n"
     "  }\n" + PAGE_NOTHING_PAID_STOP,
     (FAILED_APPROVAL_AFTER_PERMIT,)),
    ("a reload keeps the memory of an error after a send", PAGE_MAIN,
     "let maybeSentEarlier = false;",
     "let maybeSentEarlier = sessionStorage.getItem(\"honist-maybe-sent\") === \"1\";\n"
     "setInterval(() => {\n"
     "  if (maybeSentEarlier) sessionStorage.setItem(\"honist-maybe-sent\", \"1\");\n"
     "}, 100);",
     (RELOAD_AFTER_BATCH,)),
    ("the texts that say nothing was paid left out of the watch after an error after a send", PAGE_MAIN,
     "  return refuse(reason, retry);\n}", "  show(\"refused\", { reason, retry });\n  return undefined;\n}"),
    ("the watch of a stop after an error after a send left out for a wallet error only", PAGE_MAIN,
     PAGE_STOP_WATCH, stop_shown_without_watch("reason === \"wallet_error\""),
     (WALLET_ERROR_AFTER_BATCH, ENGINE_WHILE_NODE_HOLDS)),
    ("the watch of a stop after an error after a send left out for a rejection only", PAGE_MAIN,
     PAGE_STOP_WATCH, stop_shown_without_watch("reason === \"rejected\""), (REJECTION_AFTER_BATCH,)),
    ("the watch of a stop after an error after a send left out for a failed payment only", PAGE_MAIN,
     PAGE_STOP_WATCH, stop_shown_without_watch("reason === \"payment_failed\""), (FAILED_PAYMENT_AFTER_PAY,)),
    # A MaybeSent at the batch, and only there, moves the next try to the permit.
    ("the watch of a stop after an error at the batch left out", PAGE_MAIN,
     PAGE_STOP_WATCH, stop_shown_without_watch("start.way === \"permit\""),
     (WALLET_ERROR_AFTER_BATCH, REJECTION_AFTER_BATCH, TWO_STOPS, ENGINE_WHILE_NODE_HOLDS)),
    ("the watch of a stop after an error at pay left out", PAGE_MAIN, *stop_watch_left_out_after_pay(),
     (FAILED_PAYMENT_AFTER_PAY,)),
    ("the watch of a stop after an error after a send reads the engine only while the node answers", PAGE_MAIN,
     "retry }, next: payerOnChain });",
     "retry }, next: () => paidOnChain({ order, readNode, block: null })"
     ".then((paid) => (paid ? () => watch(ON_CHAIN) : null), () => new Promise(() => {})) });",
     (ENGINE_WHILE_NODE_HOLDS,)),
    ("a watch a later state ended goes on reading the engine", PAGE_MAIN,
     PAGE_WATCH_LOOP, PAGE_WATCH_LOOP.replace("    if (ended()) return undefined;\n", "")
     .replace("    const step = await next();\n", "    if (ended()) continue;\n    const step = await next();\n"),
     (EARLIER_WATCH, TWO_STOPS)),
    # While the wallet's answer to a request that carries a receiver check is open, the page reads
    # the engine and the order's payer, and once they show a payment or an expiry, the pay drops
    # the wallet's late answer.
    ("no reads while the wallet's answer to a payment is open", PAGE_MAIN,
     PAGE_READ_WHILE_WAITING, "",
     (NEVER_ANSWERED, ANSWERED_AFTER_PAID, EXPIRED_WHILE_OPEN, LATE_REJECTION)),
    ("the reads while the wallet's answer is open skip the order's payer", PAGE_MAIN,
     "    watch(null, { next: payerOnChain });", "    watch(null);", (NEVER_ANSWERED, ANSWERED_AFTER_PAID)),
    ("a late answer of the wallet goes on after a watch took over", PAGE_MAIN,
     PAGE_LATE_ANSWER, "  const failed = failureWatch(", (ANSWERED_AFTER_PAID,)),
    ("a late rejection of the wallet goes on after a watch took over", PAGE_MAIN,
     "    if (overtaken()) return;\n    endWatch();\n    await stopped(error);",
     "    endWatch();\n    await stopped(error);", (LATE_REJECTION,)),
    ("the engine's paid leaves the pay that waits on the wallet running", PAGE_MAIN,
     "      endWatch();\n      show(\"unsafe\");", "      show(\"unsafe\");", (LATE_REJECTION,)),
    # A phone wallet that changed its account gets no request (`sessionProvider` of walletconnect.mjs).
    ("a phone wallet's changed account not checked", PAGE_WALLETCONNECT,
     PAGE_ACCOUNT_CHECK, "      if (false) {\n", (WALLETCONNECT_ACCOUNT_CHANGED, PAGE_SCRIPTS)),
    ("a phone wallet's account compared with its letter case", PAGE_WALLETCONNECT,
     PAGE_ACCOUNT_CHECK, "      if (given !== null && !held.includes(given)) {\n", (PAGE_SCRIPTS,)),
    ("a phone wallet's account taken anew at each eth_requestAccounts", PAGE_WALLETCONNECT,
     "          given ??= held[0] ?? null;", "          given = held[0] ?? null;", (PAGE_SCRIPTS,)),
    ("a stop with a retry before any error after a send watches", PAGE_MAIN,
     PAGE_PLAIN_STOP, plain_stop_watched("retry !== null"), (PLAIN_STOPS,)),
    ("a rejection before any error after a send watches", PAGE_MAIN,
     PAGE_PLAIN_STOP, plain_stop_watched("reason === \"rejected\""), (PLAIN_STOPS,)),
    ("a wallet error before any error after a send watches", PAGE_MAIN,
     PAGE_PLAIN_STOP, plain_stop_watched("reason === \"wallet_error\""), (PLAIN_STOPS,)),
    # A later try in the page load starts past a way whose request that sends ended in MaybeSent: at
    # the permit after the batch, at the exact approval after payWithPermit. A declined batch moves
    # nothing, and the exact approval, the last way, is always tried.
    ("the retry after a maybe-sent batch asks for the batch again", PAGE_CHECKOUT,
     PAGE_BATCH_ERROR, "        if (!batchDeclined(error)) throw afterSend(error);\n"),
    ("the retry after a maybe-sent batch asks wallet_getCapabilities again", PAGE_CHECKOUT,
     PAGE_BATCH_WAY, PAGE_BATCH_WAY.replace("  if (start.way === \"batch\") {\n", "  {\n")
     .replace("    if (atomicReady(", "    if (start.way === \"batch\" && atomicReady(")),
    ("the retry after a maybe-sent payWithPermit asks for the permit again", PAGE_CHECKOUT,
     "return { method: \"permit\", answer: await send(payment.request, \"approval\") };",
     "return { method: \"permit\", answer: await send(payment.request, \"permit\") };"),
    ("a maybe-sent batch also skips the permit", PAGE_CHECKOUT,
     PAGE_BATCH_ERROR, PAGE_BATCH_ERROR.replace("\"permit\"", "\"approval\"")),
    ("a maybe-sent payWithPermit also skips the exact approval", PAGE_CHECKOUT,
     "  if (reads.allowance < order.amount) {", "  if (start.way !== \"approval\" && reads.allowance < order.amount) {"),
    ("a declined batch remembered like a maybe-sent one", PAGE_CHECKOUT,
     PAGE_BATCH_ERROR, PAGE_BATCH_ERROR + "        start.way = \"permit\";\n"),
    # The reads of a check after the engine's answer go out at once, and a wallet request the user
    # does not confirm ends at the time limit.
    ("the wallet's chain asked after the node answers", PAGE_CHECKOUT, PAGE_CHECK_READS,
     PAGE_CHECK_READS.replace("      walletChain(wallet, timeLimit),\n", "").replace("[node, chain]", "[node]")
     + "    const [chain] = await Promise.allSettled([walletChain(wallet, timeLimit)]);\n", (PAGE_SCRIPTS,)),
    ("eth_chainId has no time limit", PAGE_CHECKOUT,
     "  const answer = await within(wallet.request(\"eth_chainId\", []), timeLimit);",
     "  const answer = await wallet.request(\"eth_chainId\", []);"),
    ("wallet_getCapabilities has no time limit", PAGE_CHECKOUT,
     "capabilities = await within(ask({ method: \"wallet_getCapabilities\", params: [payer, [chainHex]] }), timeLimit);",
     "capabilities = await ask({ method: \"wallet_getCapabilities\", params: [payer, [chainHex]] });"),
    ("a capabilities request with no answer in time ends the payment", PAGE_CHECKOUT,
     "  if (atomicReady(capabilities, chainHex)) {",
     "  if (capabilities === NO_ANSWER) throw new Error(\"no capabilities\");\n"
     "  if (atomicReady(capabilities, chainHex)) {"),
    # The checkout page's screen: text only, and paid only on the engine's word.
    ("a wallet on another chain kept without a switch", PAGE_MAIN,
     "    if (chain !== order.chainId) {\n      try {", "    if (false) {\n      try {"),
    ("an order shown paid once the wallet answers", PAGE_MAIN,
     "  const failed = failureWatch({ sent, wallet, readNode, timeLimit });\n",
     "  show(\"unsafe\");\n  return;\n"),
    ("an order paid in the engine offered for payment on load", PAGE_MAIN,
     "  if (order.status !== \"waiting\") {\n    show(order.status);\n    return;\n  }\n", ""),
    ("the app name written as HTML", PAGE_MAIN,
     "view.appName.textContent = order.appName;", "view.appName.innerHTML = order.appName;"),
    ("the amount shown in base units", PAGE_MAIN,
     "view.amount.textContent = decimalText(order.amount, order.decimals);",
     "view.amount.textContent = order.amount.toString();"),
    ("a send's receiver not shown", PAGE_MAIN,
     "    showRow(\"receiver\", checksummed(order.receiver));\n", ""),
    ("the network fee not shown", PAGE_MAIN,
     "    view.fee.textContent = `about", "    void `about"),
    # The page's own arithmetic, hashing, and wallet discovery.
    ("the amount's fraction computed through a JavaScript number", PAGE_AMOUNT,
     "  const fraction = baseUnits % scale;", "  const fraction = BigInt(Number(baseUnits) % Number(scale));"),
    ("keccak with the SHA3-256 padding", PAGE_KECCAK,
     "const PAD_FIRST = 0x01;", "const PAD_FIRST = 0x06;"),
    ("the permit domain's chain id sent as text", PAGE_EIP712,
     "domain: { name, version, chainId: Number(chainId), verifyingContract: address(token) },",
     "domain: { name, version, chainId: chainId.toString(), verifyingContract: address(token) },"),
    ("window.ethereum offered when a wallet announces itself", PAGE_WALLETS,
     "    if (announced.size > 0) {", "    if (false) {"),
    ("each announced wallet replaces the one before", PAGE_WALLETS,
     "announced.set(detail.info.uuid, ", "announced.set(\"wallet\", "),
    # Base Account's `atomic.supported`, read for the order's chain or 0x0 alone (`atomicReady`).
    ("Base Account's atomic.supported not read", PAGE_CHECKOUT,
     "  return atomic?.supported === true;", "  return false;", (PAGE_SCRIPTS, BASE_ACCOUNT_SUPPORTED)),
    ("Base Account's atomic.supported read for any chain", PAGE_CHECKOUT,
     "  return atomic?.supported === true;",
     "  return Object.values(capabilities).some((value) => value?.atomic?.supported === true);",
     (PAGE_SCRIPTS, BASE_ACCOUNT_LONG_PERMIT)),
    # `atomic.status` counts only as exactly "supported" or "ready", and any other status text
    # means no batch whatever `supported` says (`atomicReady`).
    ("atomic.status matched without regard to letter case", PAGE_CHECKOUT,
     "return ATOMIC_STATUSES.includes(atomic.status);", "return ATOMIC_STATUSES.includes(atomic.status.toLowerCase());",
     (PAGE_SCRIPTS,)),
    ("atomic.supported: true counted beside another status", PAGE_CHECKOUT,
     "  if (typeof atomic?.status === \"string\") return ATOMIC_STATUSES.includes(atomic.status);\n"
     "  return atomic?.supported === true;",
     "  return ATOMIC_STATUSES.includes(atomic?.status) || atomic?.supported === true;", (PAGE_SCRIPTS,)),
    ("Base Account's atomic.supported taken as any true-like value", PAGE_CHECKOUT,
     "atomic?.supported === true;", "Boolean(atomic?.supported);", (PAGE_SCRIPTS,)),
    # No wallet request that signs or sends when no time to confirm is left at the moment the page
    # asks (`ask` of `payOrder`), and no pay click goes on with none left once its reads have ended
    # (`spendCheck`); both read the time left with `timeUp`.
    ("the pay click with no time left after its reads asks the wallet on", PAGE_CHECKOUT,
     "    if (late !== null) throw new Stopped(late);\n", "", (PAGE_SCRIPTS,)),
    ("one second left to confirm taken as none", PAGE_CHECKOUT,
     "  if (secondsLeft(window, now) > 0) return null;",
     "  if (secondsLeft(window, now) > 1) return null;", (PAGE_SCRIPTS,)),
    ("the time left at a request that signs or sends read at the node's read", PAGE_CHECKOUT,
     "      const late = timeUp(order, window, now());\n", "      const late = timeUp(order, window, window.readAt);\n",
     (PAGE_SCRIPTS, NO_TIME_AT_THE_BATCH)),
    ("the pay click's time left read at the node's read", PAGE_CHECKOUT,
     "build === null ? timeUp(order, window, now()) : null;", "build === null ? timeUp(order, window, window.readAt) : null;",
     (PAGE_SCRIPTS,)),
    ("the permit signature asked with no test of the time left", PAGE_CHECKOUT,
     "      signature = await ask({ method: \"eth_signTypedData_v4\", params: [payer, JSON.stringify(typedData)] });\n",
     "      signature = await wallet.request(\"eth_signTypedData_v4\", [payer, JSON.stringify(typedData)]);\n",
     (PAGE_SCRIPTS,)),
    ("the approval asked with no test of the time left", PAGE_CHECKOUT,
     "    await waitForApproval(await send(approval, \"approval\"));",
     "    await waitForApproval(\n"
     "      await wallet.request(approval.method, approval.params).catch((error) => {\n"
     "        throw sendFailed(error, \"approval\");\n"
     "      }),\n"
     "    );",
     (PAGE_SCRIPTS,)),
    ("pay after the approval asked with no test of the time left", PAGE_CHECKOUT,
     "  return { method: \"approval\", answer: await send(payment.request, \"approval\") };",
     "  return {\n"
     "    method: \"approval\",\n"
     "    answer: await wallet.request(payment.request.method, payment.request.params).catch((error) => {\n"
     "      throw sendFailed(error, \"approval\");\n"
     "    }),\n"
     "  };",
     (PAGE_SCRIPTS,)),
    ("no time left before the deadline stopped with the receiver check's retry", PAGE_CHECKOUT,
     "  return window.end === order.deadline - order.payCutoff ? \"deadline\" : RECEIVER_CHECK_WINDOW;",
     "  return RECEIVER_CHECK_WINDOW;", (PAGE_SCRIPTS,)),
    ("no time left before the receiver check's end stopped with the deadline's final text", PAGE_CHECKOUT,
     "  return window.end === order.deadline - order.payCutoff ? \"deadline\" : RECEIVER_CHECK_WINDOW;",
     "  return \"deadline\";", (PAGE_SCRIPTS,)),
    ("the deadline's end of the time to confirm taken without the pay cutoff", PAGE_CHECKOUT,
     "  return window.end === order.deadline - order.payCutoff ? \"deadline\" : RECEIVER_CHECK_WINDOW;",
     "  return window.end === order.deadline ? \"deadline\" : RECEIVER_CHECK_WINDOW;", (PAGE_SCRIPTS,)),
    # The wallet-app links carry the checkout page's origin and path alone (`walletAppLinks`).
    ("a wallet-app link carries the page's query and fragment", PAGE_CHECKOUT,
     "link(location.origin, location.pathname)",
     "link(location.origin, location.pathname + location.search + location.hash)", (PAGE_SCRIPTS,)),
    ("Trust Wallet's link carries the page's address not URL-encoded", PAGE_CHECKOUT,
     "&url=${encodeURIComponent(origin + path)}", "&url=${origin + path}", (PAGE_SCRIPTS,)),
    ("Phantom's link without its ref", PAGE_CHECKOUT,
     "?ref=${encodeURIComponent(origin)}", "", (PAGE_SCRIPTS,)),
    # The pinned file, served only with its pinned bytes, and the two pages' policies.
    ("the pinned file's SHA-256 check gone", CHECKOUT_ROUTES,
     "    (sha256(bytes.as_bytes()) == expected).then_some(bytes)",
     "    let _ = (sha256, expected);\n    Some(bytes)",
     (RECEIVER_ROUTE_TEST + "only_the_pinned_bytes_of_the_base_account_file_are_served",)),
    ("'unsafe-inline' in the pages' script-src", CHECKOUT_ROUTES,
     "\"default-src 'none'; script-src 'self'; style-src 'self' {BASE_ACCOUNT_STYLES}; \\",
     "\"default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' {BASE_ACCOUNT_STYLES}; \\",
     (RECEIVER_ROUTE_TEST + "the_page_and_its_files_carry_the_security_headers", LINK_PAGE_TEST)),
    ("Base Account's dialog styles left out of the pages' policy", CHECKOUT_ROUTES,
     "style-src 'self' {BASE_ACCOUNT_STYLES}; ", "style-src 'self'; ",
     (RECEIVER_ROUTE_TEST + "the_page_and_its_files_carry_the_security_headers", LINK_PAGE_TEST)),
    ("a same-origin opener policy on the checkout page", CHECKOUT_ROUTES,
     "fn page_headers(api: &Api, content_type: &'static str) -> [(axum::http::HeaderName, String); 6] {\n    [\n",
     "fn page_headers(api: &Api, content_type: &'static str) -> [(axum::http::HeaderName, String); 7] {\n    [\n"
     "        (\n            axum::http::HeaderName::from_static(\"cross-origin-opener-policy\"),\n"
     "            \"same-origin\".to_owned(),\n        ),\n",
     (RECEIVER_ROUTE_TEST + "the_page_and_its_files_carry_the_security_headers", BASE_ACCOUNT_BATCH)),
    ("a same-origin opener policy on the link page", LINK,
     "    walletconnect: Option<&WalletConnect>,\n) -> [(axum::http::HeaderName, String); 6] {\n    [\n",
     "    walletconnect: Option<&WalletConnect>,\n) -> [(axum::http::HeaderName, String); 7] {\n    [\n"
     "        (\n            axum::http::HeaderName::from_static(\"cross-origin-opener-policy\"),\n"
     "            \"same-origin\".to_owned(),\n        ),\n",
     (LINK_PAGE_TEST, BASE_ACCOUNT_LINK)),
    ("the link page under the payout page's inline policy", LINK,
     "            checkout_page::page_policy(\"'self'\", walletconnect),\n",
     "            payout_page::PAGE_POLICY.to_owned(),\n", (LINK_PAGE_TEST,)),
    ("the link page names no chain for Base Account", LINK,
     "PAGE_HTML.replacen(CHAIN_ID_MARKER, &chain_id, 1)", "PAGE_HTML.to_owned()", (LINK_PAGE_TEST,)),
    # Base Account on the two pages in a real browser: its file loaded only at the click, its SDK
    # set up for the order's chain alone with telemetry off, its provider behind the page's guard,
    # its connection ended once paid, its 4100, and the wallet-app links only when no wallet is
    # found.
    ("Base Account's file loaded when the checkout page shows its wallets, before the click", PAGE_MAIN,
     "function showWallets() {\n  const found = wallets();",
     "function showWallets() {\n  baseAccount({ appName: order.appName, chainId: order.chainId });\n"
     "  const found = wallets();", (BASE_ACCOUNT_BATCH,)),
    ("Base Account's file imported with the pages' own modules", PAGE_WALLETS,
     "export const BASE_ACCOUNT_NAME = \"Base Account\";\n",
     "import \"./vendor/base-account.min.js\";\nexport const BASE_ACCOUNT_NAME = \"Base Account\";\n",
     (BASE_ACCOUNT_BATCH, BASE_ACCOUNT_LINK)),
    ("Base Account's file loaded when the link page offers its wallets, before the click", PAGE_LINK,
     "    button(BASE_ACCOUNT_NAME, () => baseAccount({ appName: APP_NAME, chainId })),",
     "    button(BASE_ACCOUNT_NAME, ((early) => () => early)(baseAccount({ appName: APP_NAME, chainId }))),",
     (BASE_ACCOUNT_LINK,)),
    # The public routes' share of the engine: each public route takes a place before it reads the
    # database or a node provider, at most 16 places, and a refusal for a full engine names when
    # to send again.
    ("the checkout page's order route takes no place", CHECKOUT_ROUTES,
     "    let _place = api.public.admit()?;\n    let (app, id) = named_order(ids)?;\n    let mut tx = api.pool.begin(app).await?;\n    let row:",
     "    let (app, id) = named_order(ids)?;\n    let mut tx = api.pool.begin(app).await?;\n    let row:",
     (PUBLIC_LIMIT,)),
    ("the checkout page's receiver route takes no place", CHECKOUT_ROUTES,
     "    let _place = api.public.admit()?;\n    let (app, id) = named_order(ids)?;\n    let mut tx = api.pool.begin(app).await?;\n    let read:",
     "    let (app, id) = named_order(ids)?;\n    let mut tx = api.pool.begin(app).await?;\n    let read:",
     (PUBLIC_LIMIT,)),
    ("the payout page's message route takes no place", PAGE,
     "    let _place = api.public.admit()?;\n    let mut tx = api.worker.begin().await?;\n    let page = open_page(",
     "    let mut tx = api.worker.begin().await?;\n    let page = open_page(", (PUBLIC_LIMIT,)),
    ("the payout page's proof route takes no place", PAGE,
     "    let _place = api.public.admit()?;\n    let mut tx = api.worker.begin().await?;\n    let page = count_attempt(",
     "    let mut tx = api.worker.begin().await?;\n    let page = count_attempt(", (PUBLIC_LIMIT,)),
    ("the link page's message route takes no place", LINK,
     "    let _place = api.public.admit()?;\n    let mut tx = api.pool.begin(app).await?;\n    let page = open_page(",
     "    let mut tx = api.pool.begin(app).await?;\n    let page = open_page(", (PUBLIC_LIMIT,)),
    ("the link page's proof route takes no place", LINK,
     "    let _place = api.public.admit()?;\n    let mut tx = api.pool.begin(app).await?;\n    let page = count_attempt(",
     "    let mut tx = api.pool.begin(app).await?;\n    let page = count_attempt(", (PUBLIC_LIMIT,)),
    ("seventeen public requests at once", PUBLIC,
     "pub const MAX_PUBLIC_REQUESTS: usize = 16;", "pub const MAX_PUBLIC_REQUESTS: usize = 17;",
     (PUBLIC_LIMIT,)),
    ("fifteen public requests at once", PUBLIC,
     "pub const MAX_PUBLIC_REQUESTS: usize = 16;", "pub const MAX_PUBLIC_REQUESTS: usize = 15;",
     (PUBLIC_LIMIT,)),
    ("the busy refusal names no time to send again", REFUSAL,
     "        if busy {\n", "        if busy && false {\n", (PUBLIC_LIMIT,)),
    # One receiver check per order and block: the route answers a kept check only for the same
    # time, and keeps what it signs.
    ("a kept receiver check answers for a later block", CHECKOUT_ROUTES,
     "            .and_then(|(signed_for, signature)| (*signed_for == checked_for).then_some(*signature))",
     "            .and_then(|(signed_for, signature)| {\n"
     "                (signed_for.receiver == checked_for.receiver\n"
     "                    && signed_for.contract == checked_for.contract)\n"
     "                    .then_some(*signature)\n"
     "            })",
     (ONE_CHECK_PER_BLOCK,)),
    ("the receiver route keeps no check", CHECKOUT_ROUTES,
     "            api.receiver_checks.keep(id, checked_for, signature);\n", "", (ONE_CHECK_PER_BLOCK,)),
    ("a kept receiver check answers for a replaced receiver", CHECKOUT_ROUTES,
     "    if !current {\n        return Ok(Json(ReceiverAnswer {",
     "    if !current\n"
     "        && api.receiver_checks.0.lock().map_or(true, |kept| !kept.checks.contains_key(&id))\n"
     "    {\n        return Ok(Json(ReceiverAnswer {",
     (ONE_CHECK_PER_BLOCK,)),
    # Ten proofs per page, counted in the page's row before the chain read, and given back only
    # after a fault of the engine.
    ("eleven proofs per page", PAGE,
     "pub const MAX_PROOF_ATTEMPTS: i16 = 10;", "pub const MAX_PROOF_ATTEMPTS: i16 = 11;",
     (PAYOUT_ATTEMPTS, LINK_ATTEMPTS)),
    ("a payout page proof past the last attempt", PAGE,
     PAYOUT_COUNT_WHERE, PAYOUT_COUNT_WHERE.replace("\n             AND proof_attempts < $2 \\", ""),
     (PAYOUT_ATTEMPTS, PAYOUT_LAST_ATTEMPT)),
    ("a payout page message past the last attempt", PAGE,
     OPEN_PAGE, OPEN_PAGE.replace(" \\\n             AND proof_attempts < $2", ""), (PAYOUT_ATTEMPTS,)),
    ("a used payout page's proof counted and read on the chain", PAGE,
     PAYOUT_COUNT_WHERE, PAYOUT_COUNT_WHERE.replace(" AND used_at IS NULL", ""), (NO_LIVE_PAGE,)),
    ("an expired payout page's proof counted and read on the chain", PAGE,
     PAYOUT_COUNT_WHERE, PAYOUT_COUNT_WHERE.replace(" AND expires_at > now()", ""), (NO_LIVE_PAGE,)),
    ("a payout page's count rolled back", PAGE,
     PAYOUT_COUNT, PAYOUT_COUNT.replace("commit_or_roll_back(tx, page)", "roll_back(tx, page)"),
     (PAYOUT_ATTEMPTS,)),
    ("a payout page's attempt kept after a fault of the engine", PAGE,
     PAYOUT_GIVE_BACK, PAYOUT_GIVE_BACK.replace("Err(Refusal::Internal))", "Err(Refusal::Internal)) && false"),
     (PAYOUT_GIVEN_BACK,)),
    ("a link page proof past the last attempt", LINK,
     LINK_COUNT_WHERE, LINK_COUNT_WHERE.replace("\n             AND proof_attempts < $3 \\", ""),
     (LINK_ATTEMPTS, LINK_LAST_ATTEMPT)),
    ("a link page message past the last attempt", LINK,
     OPEN_LINK_PAGE, OPEN_LINK_PAGE.replace(" \\\n             AND proof_attempts < $3", ""), (LINK_ATTEMPTS,)),
    ("a link page's count rolled back", LINK,
     LINK_COUNT, LINK_COUNT.replace("commit_or_roll_back(tx, page)", "roll_back(tx, page)"),
     (LINK_ATTEMPTS,)),
    ("the one refusal of a page a proof cannot use leaves out the page that took its proofs", REFUSAL,
     "        \"this page does not exist, was used, expired, or took its {MAX_PROOF_ATTEMPTS} proofs; \\\n"
     "         ask {ask} for a new one\"",
     "        \"this page does not exist, was used, or expired; ask {ask} for a new one\"",
     (PAYOUT_ATTEMPTS, LINK_ATTEMPTS)),
    ("a link page's attempt kept after a fault of the engine", LINK,
     LINK_GIVE_BACK, LINK_GIVE_BACK.replace("Err(Refusal::Internal))", "Err(Refusal::Internal)) && false"),
     (LINK_GIVEN_BACK,)),
    ("Base Account's SDK with its telemetry on", PAGE_WALLETS,
     "preference: { telemetry: false }", "preference: { telemetry: true }",
     (BASE_ACCOUNT_BATCH, BASE_ACCOUNT_LINK)),
    ("Base Account's SDK set up for mainnet too", PAGE_WALLETS,
     "appChainIds: [Number(chainId)]", "appChainIds: [Number(chainId), 1]", (BASE_ACCOUNT_BATCH,)),
    ("a failed Base Account load kept, so no later click loads again", PAGE_WALLETS,
     "  provider.catch(() => {\n    if (baseAccountProvider === provider) baseAccountProvider = null;\n  });\n", "",
     (PAGE_SCRIPTS,)),
    ("Base Account's provider used without the page's guard", PAGE_MAIN,
     "    refuse(\"base_account_unavailable\", showWallets);\n    return;\n  }\n  await connect(provider);\n}",
     "    refuse(\"base_account_unavailable\", showWallets);\n    return;\n  }\n  await connect(provider);\n"
     "  wallet = { request: (method, params) => provider.request({ method, params }) };\n}",
     (BASE_ACCOUNT_GUARD,)),
    ("Base Account's connection not ended once paid", PAGE_MAIN,
     "    endBaseAccount();\n", "", (BASE_ACCOUNT_BATCH,)),
    ("Base Account offered only when no wallet is found", PAGE_MAIN,
     "    button(BASE_ACCOUNT_NAME, connectBaseAccount),\n",
     "    ...(found.length === 0 ? [button(BASE_ACCOUNT_NAME, connectBaseAccount)] : []),\n",
     (TWO_WALLETS,)),
    ("wallet-app links shown although a wallet was found", PAGE_MAIN,
     "const links = found.length === 0 ? walletAppLinks(window.location) : [];",
     "const links = walletAppLinks(window.location);", (TWO_WALLETS,)),
    ("the link page's fragment still in its address when Base Account's file loads", PAGE_LINK,
     "    sessionStorage.setItem(TOKEN_ITEM, inAddress);\n    location.replace(location.pathname + location.search);\n"
     "    return null;\n",
     "    return inAddress;\n",
     (BASE_ACCOUNT_LINK,)),
    ("a 4100 at the connect request shown as the wallet's error", PAGE_MAIN,
     "  if (error?.code === UNAUTHORIZED) return [\"disconnected\", showWallets];\n", "",
     (BASE_ACCOUNT_4100_CONNECT,)),
    ("a 4100 at a sending request retried with the wallet that ended the connection", PAGE_MAIN,
     "const retry = cause?.code === UNAUTHORIZED ? showWallets : pay;", "const retry = pay;",
     (BASE_ACCOUNT_4100_BATCH,)),
    # WalletConnect, while the operator has it on: the two pages' policy, the operator's file and
    # the project ID served, the file loaded at the click alone and set up with telemetry off, the
    # order's chain and the page's methods alone, the session's own answers, a lost session that
    # never reads as a rejection, and the session ended once paid, once linked, and at a cancel.
    ("WalletConnect's relay left out of the pages' policy", CHECKOUT_ROUTES,
     "            format!(\" {WALLETCONNECT_RELAY}\"),\n", "            String::new(),\n",
     (WALLETCONNECT_ROUTES,)),
    ("WalletConnect's verify frames allowed with WalletConnect off", CHECKOUT_ROUTES,
     "        None => (String::new(), String::new()),",
     "        None => (String::new(), format!(\" frame-src {WALLETCONNECT_VERIFY};\")),",
     (WALLETCONNECT_ROUTES, RECEIVER_ROUTE_TEST + "the_page_and_its_files_carry_the_security_headers")),
    ("WalletConnect's file address answers with WalletConnect off", CHECKOUT_ROUTES,
     "        WALLETCONNECT_PATH => walletconnect.map(|on| (JAVASCRIPT, on.file.clone())),",
     "        WALLETCONNECT_PATH => Some((JAVASCRIPT, walletconnect.map_or_else(Bytes::new, |on| on.file.clone()))),",
     (WALLETCONNECT_ROUTES,)),
    ("the project ID left out of the pages", CHECKOUT_ROUTES,
     "        walletconnect.map_or(\"\", |on| on.project_id.as_str()),", "        \"\",",
     (WALLETCONNECT_ROUTES, WALLETCONNECT_PAYS, WALLETCONNECT_LINK)),
    ("WalletConnect's file loaded with the pages' own modules", PAGE_WALLETCONNECT,
     "const PROJECT_ID = /^[0-9a-fA-F]{32}$/;\n",
     "const PROJECT_ID = /^[0-9a-fA-F]{32}$/;\nimport(FILE).catch(() => {});\n",
     (WALLETCONNECT_PAYS, WALLETCONNECT_LINK)),
    ("WalletConnect's telemetry on", PAGE_WALLETCONNECT,
     "      telemetryEnabled: false,", "      telemetryEnabled: true,", (WALLETCONNECT_PAYS, PAGE_SCRIPTS)),
    ("WalletConnect's metadata names the page's whole address", PAGE_WALLETCONNECT,
     "url: location.origin,", "url: location.href,", (WALLETCONNECT_PAYS, PAGE_SCRIPTS)),
    ("WalletConnect's file keeps its keys in the browser's own storage", PAGE_WALLETCONNECT,
     "      telemetryEnabled: false,\n      storage,\n", "      telemetryEnabled: false,\n",
     (WALLETCONNECT_PAYS, PAGE_SCRIPTS)),
    ("WalletConnect asked for mainnet too", PAGE_WALLETCONNECT,
     "chains: [chain], methods, events: []", "chains: [chain, \"eip155:1\"], methods, events: []",
     (WALLETCONNECT_PAYS, PAGE_SCRIPTS)),
    ("the phone wallet asked for personal_sign on the checkout page", PAGE_WALLETCONNECT,
     "  \"eth_sendTransaction\",\n];", "  \"eth_sendTransaction\",\n  \"personal_sign\",\n];",
     (WALLETCONNECT_PAYS,)),
    ("a request the page does not name sent to the phone wallet", PAGE_WALLETCONNECT,
     "      if (!methods.includes(method) || !(namespace.methods ?? []).includes(method)) {",
     "      if (!(namespace.methods ?? []).includes(method)) {", (PAGE_SCRIPTS,)),
    ("the account and the chain asked of the phone wallet over the relay", PAGE_WALLETCONNECT,
     "        case \"eth_requestAccounts\":\n", "        case \"eth_requestAccounts_answered\":\n",
     (WALLETCONNECT_PAYS, PAGE_SCRIPTS)),
    ("a lost WalletConnect session read as the user's rejection", PAGE_WALLETCONNECT,
     "{ code: UNAUTHORIZED });", "{ code: USER_REJECTED });", (WALLETCONNECT_LOST, PAGE_SCRIPTS)),
    ("a request that waits when the WalletConnect session ends waits on", PAGE_WALLETCONNECT,
     "    for (const reject of waiting) reject(lost());\n", "", (WALLETCONNECT_LOST, PAGE_SCRIPTS)),
    ("WalletConnect's own rejection code read as an unclear answer", PAGE_WALLETCONNECT,
     "    const rejected = error?.code === WALLETCONNECT_USER_REJECTED || error?.code === USER_REJECTED;",
     "    const rejected = error?.code === USER_REJECTED;", (PAGE_SCRIPTS,)),
    ("a phone wallet's refusal of wallet_getCapabilities read as the user's rejection", PAGE_WALLETCONNECT,
     "    const code = CONFIRMED_ON_THE_PHONE.includes(method) ? USER_REJECTED : WALLETCONNECT_USER_REJECTED;",
     "    const code = USER_REJECTED;", (PAGE_SCRIPTS,)),
    ("a phone wallet's 4001 to wallet_getCapabilities kept as the user's rejection", PAGE_WALLETCONNECT,
     "    const rejected = error?.code === WALLETCONNECT_USER_REJECTED || error?.code === USER_REJECTED;",
     "    const rejected = error?.code === WALLETCONNECT_USER_REJECTED;", (PAGE_SCRIPTS,)),
    ("a phone wallet's request sent for the first chain the session holds", PAGE_WALLETCONNECT,
     "      return asked(method, client.request({ topic, chainId: chain, request: { method, params } }));",
     "      return asked(method, client.request({ topic, chainId: chains[0], request: { method, params } }));",
     (PAGE_SCRIPTS,)),
    ("a phone wallet's request sent while the session holds no account on the order's chain", PAGE_WALLETCONNECT,
     "      if (!chains.includes(chain) && method !== \"wallet_switchEthereumChain\") {",
     "      if (false) {", (PAGE_SCRIPTS,)),
    ("a phone wallet's switch to a chain the session lacks refused instead of sent", PAGE_WALLETCONNECT,
     " && method !== \"wallet_switchEthereumChain\") {", ") {", (PAGE_SCRIPTS,)),
    ("a phone wallet's switch to any chain answered by the page", PAGE_WALLETCONNECT,
     "          if (chains.some((held) => BigInt(reference(held)) === BigInt(params?.[0]?.chainId))) return null;\n"
     "          break;",
     "          return null;", (PAGE_SCRIPTS,)),
    ("a phone wallet's eth_chainId always the order's chain", PAGE_WALLETCONNECT,
     "return `0x${BigInt(reference(current ?? chain)).toString(16)}`;",
     "return `0x${BigInt(reference(chain)).toString(16)}`;", (PAGE_SCRIPTS,)),
    ("a phone wallet's session left on at its expiry", PAGE_WALLETCONNECT,
     "  client.on(\"session_expire\", endedHere);\n", "", (PAGE_SCRIPTS,)),
    ("another topic's session end ends the phone wallet's session", PAGE_WALLETCONNECT,
     "    if (endedTopic === topic) end();", "    end();", (PAGE_SCRIPTS,)),
    ("every WalletConnect code from 5000 up read as the user's rejection", PAGE_WALLETCONNECT,
     "    const rejected = error?.code === WALLETCONNECT_USER_REJECTED || error?.code === USER_REJECTED;",
     "    const rejected = (error?.code >= WALLETCONNECT_USER_REJECTED && error?.code < 6000) "
     "|| error?.code === USER_REJECTED;", (PAGE_SCRIPTS,)),
    ("the checkout page uses the phone wallet without its guard", PAGE_MAIN,
     "  await connect(provider);\n}\n\n/** Shows the `wc:` address",
     "  await connect(provider);\n  wallet = { request: (method, params) => provider.request({ method, params }) };\n}"
     "\n\n/** Shows the `wc:` address", (WALLETCONNECT_GUARD,)),
    ("the checkout page's watch takes only an `unsafe` order as paid", PAGE_MAIN,
     "    if (latest !== null && PAID_STATUSES.includes(latest.status)) {",
     "    if (latest !== null && latest.status === \"unsafe\") {", (WALLETCONNECT_FINALIZED,)),
    ("Base Account's rejection in its window at a send read as a closed window", PAGE_WALLETS,
     " && error?.message === WINDOW_CLOSED", "", (PAGE_SCRIPTS,)),
    ("Base Account's closed window at a request that sends nothing read as no rejection", PAGE_WALLETS,
     "SENDS.includes(args?.method) && ", "", (PAGE_SCRIPTS,)),
    ("WalletConnect's pairing kept at a cancel", PAGE_WALLETCONNECT,
     "  ending = () => provider.cleanupPendingPairings({ deletePairings: true });\n",
     "  ending = async () => {};\n", (WALLETCONNECT_CANCEL, PAGE_SCRIPTS)),
    ("what WalletConnect's file stored kept once the session ends", PAGE_WALLETCONNECT,
     "  storage.items.clear();\n", "", (WALLETCONNECT_PAYS, PAGE_SCRIPTS)),
    ("an earlier WalletConnect session kept at a new connect", PAGE_WALLETCONNECT,
     "  await endWalletConnect();\n  const provider = await loaded(projectId, appName);",
     "  const provider = await loaded(projectId, appName);", (PAGE_SCRIPTS,)),
    ("WalletConnect's session not ended once paid", PAGE_MAIN,
     "    endWalletConnect();\n", "", (WALLETCONNECT_PAYS,)),
    ("WalletConnect's session not ended once linked", PAGE_LINK,
     "    endWalletConnect();\n", "", (WALLETCONNECT_LINK,)),
    ("a cancel at the WalletConnect code shown as an error", PAGE_MAIN,
     "    if (error instanceof Cancelled) {\n      showWallets();",
     "    if (error instanceof Cancelled) {\n      refuse(\"walletconnect_unavailable\", showWallets);",
     (WALLETCONNECT_CANCEL,)),
    ("WalletConnect offered with no project ID", PAGE_MAIN,
     "    ...(walletConnectProject === null ? [] : [button(WALLETCONNECT_NAME, connectPhoneWallet)]),",
     "    button(WALLETCONNECT_NAME, connectPhoneWallet),", (TWO_WALLETS,)),
    ("the link page's token in its navigation entry when WalletConnect's file loads", PAGE_LINK,
     "    sessionStorage.setItem(TOKEN_ITEM, inAddress);\n    location.replace(location.pathname + location.search);\n"
     "    return null;\n",
     "    history.replaceState(history.state, \"\", location.pathname + location.search);\n    return inAddress;\n",
     (WALLETCONNECT_LINK,)),
    ("Base Account's closed window read as the user's rejection", PAGE_WALLETS,
     "        if (SENDS.includes(args?.method) && error?.code === USER_REJECTED && error?.message === WINDOW_CLOSED) {",
     "        if (false) {", (BASE_ACCOUNT_CLOSED,)),
    ("a node error answer taken as a result", PAGE_RPC,
     "    if (answer.error !== undefined || !Object.hasOwn(answer, \"result\")) {",
     "    if (!Object.hasOwn(answer, \"result\") && answer.error === undefined) {"),
    ("node answers taken in the order they arrive", PAGE_RPC,
     "    results[id] = answer.result;", "    results[answered.size - 1] = answer.result;"),
]]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def run(command: list[str], cwd: Path, env: dict[str, str], timeout: int | None = None):
    """Runs `command` in a process group of its own. When a time-out or an interrupt stops it,
    this ends the whole group, because a killed test binary runs no `Drop`, so a process its
    tests started (an anvil) would outlive it."""
    with subprocess.Popen(command, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True) as process:
        try:
            stdout, stderr = process.communicate(timeout=timeout)
        except BaseException:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise
    return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)


def copy_workspace():
    shutil.rmtree(COPY, ignore_errors=True)
    COPY.mkdir(parents=True)
    for name in COPIED_FILES:
        shutil.copy(REPO / name, COPY / name)
    for directory in COPIED_DIRECTORIES:
        shutil.copytree(REPO / directory, COPY / directory, copy_function=shutil.copy,
                        ignore=shutil.ignore_patterns("target"))
    shutil.copy(REPO / CONTRACT_SETTINGS, COPY / CONTRACT_SETTINGS)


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
                elif mutant.caught_by and not set(mutant.caught_by) & set(failed):
                    status = "NOT CAUGHT"
                    survivors.append(mutant.name)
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
