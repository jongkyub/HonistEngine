#!/usr/bin/env python3
"""Shows that the honist-dispatch tests fail for a wrong version of the dispatcher's source, one
wrong version at a time.

A wrong version is one or two text edits to a file under crates/honist-dispatch/src, or to the
index of due messages in crates/honist-db/migrations/0001_schema.sql, that break a rule message
delivery keeps: a signature over other bytes than the stored body, a key or secret that leaks, a
ciphertext that opens for another app, a message marked delivered that the app server did not
accept, a retry that comes at the wrong time or never, a claim two dispatchers can both take, an
app server that holds back another app's messages, a message sent through a proxy, a database
error that stops delivery, a claim that cannot read the due messages through their index, and so
on. MUTANTS below lists them. `just check-dispatch-mutants` runs this script.

Usage: python3 -I crates/honist-dispatch/tests/mutate.py [WORD...]
With words, it runs only the wrong versions whose name holds one of them.

Work folder. The script copies the workspace's manifests, crates/, and contracts/src (honist-db
depends on honist-checkout, which reads the contract interface from there at compile time) into
target/dispatch-mutants/workspace and builds there with a target folder of its own. shutil.copy
gives every copied file a fresh modification time, so cargo builds from the copy and not from a
stale fingerprint. The script never edits the repository's own files.

One wrong version. The script checks that each file it edits has the sha256 of the repository's
file, writes the edited text (each old text must occur exactly once), builds the crate's unit
test binary, its database test binary, and its freed-memory test binary, which must succeed, runs
them against the Postgres at HONIST_TEST_DATABASE_URL (the server of `just db-up`), writes the
original bytes back, and checks the sha256 again. A wrong version is caught when at least one test
fails, and, when it names tests in `caught_by`, when one of those fails.

Before the first wrong version, the unchanged copy must build and pass. The exit status is 0 only
when every wrong version builds and is caught and every file is restored. Logs and results.tsv go
to target/dispatch-mutants.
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
CRATE = Path("crates") / "honist-dispatch"
WORK = REPO / "target" / "dispatch-mutants"
COPY = WORK / "workspace"
CARGO_TARGET = WORK / "cargo-target"
LOG_DIR = WORK / "logs"
DATABASE_URL_VAR = "HONIST_TEST_DATABASE_URL"
COPIED_FILES = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]
COPIED_DIRECTORIES = ["crates", "contracts/src"]
# A full run takes about 20 seconds, most of it the test that waits out the 15-second bound.
RUN_TIMEOUT_SECONDS = 300
BUILD_ERROR_TAIL = 2000
FAILURE_NAMES_SHOWN = 3

FAILED_LINE = re.compile(r"^test (\S+) \.\.\. FAILED", re.M)
# A failure the test server caused rather than the wrong version: the run is repeated once, and a
# second such failure is a problem, never a catch.
INFRA_ERROR = re.compile(r"too many clients|PoolTimedOut|No such file or directory \(os error 2\)")
INFRA_ATTEMPTS = 2

# Each file a wrong version edits, from the workspace root. honist-db's build script rebuilds the
# crate when its migrations change, so the copy's tests run on the edited migration.
LIB = f"{CRATE}/src/lib.rs"
SECRET = f"{CRATE}/src/secret.rs"
SCHEDULE = f"{CRATE}/src/schedule.rs"
STORE = f"{CRATE}/src/store.rs"
SEND = f"{CRATE}/src/send.rs"
MIGRATION = "crates/honist-db/migrations/0001_schema.sql"

# Texts that more than one wrong version edits: the arm of `run` that raises the database alert,
# and the migration's index of due messages.
DATABASE_ALERT_ARM = (
    "                    Err(DispatchError::Database(error)) => tracing::error!(\n"
    "                        alert = DATABASE_ALERT,\n"
    "                        error = %error,\n"
    "                        \"a database error ended a claim or an attempt; the next poll goes on\"\n"
    "                    ),")
DUE_INDEX = "CREATE INDEX messages_due_idx ON messages (next_attempt_at) WHERE delivered_at IS NULL;"


@dataclass
class Mutant:
    name: str
    file: str
    # (old text, new text) pairs, applied in order. Each old text occurs exactly once.
    edits: list[tuple[str, str]]
    # Tests of the rule the wrong version breaks, by the name the test binary prints. When it
    # names any, the wrong version is caught only when one of them fails.
    caught_by: tuple[str, ...] = ()


def mutant(name: str, file: str, old: str, new: str, caught_by: tuple[str, ...] = ()) -> Mutant:
    return Mutant(name, file, [(old, new)], caught_by)


MUTANTS = [
    # Signing.
    mutant("signs the body without its surrounding white space", SECRET,
           "mac.update(body.as_bytes());", "mac.update(body.trim().as_bytes());"),
    mutant("leaves the timestamp out of the signed content", SECRET,
           'format!("{id}.{timestamp}.")', 'format!("{id}.")'),
    mutant("keys the HMAC with the whsec_ text instead of the bytes it decodes to", SECRET,
           "Hmac::<Sha256>::new_from_slice(self.0.as_slice())",
           "Hmac::<Sha256>::new_from_slice(self.reveal().as_bytes())"),
    mutant("sends the signature without its v1 prefix", SECRET,
           'Ok(format!("{SIGNATURE_VERSION},{signature}"))', "Ok(signature)"),
    mutant("encodes the signature without base64 padding", SECRET,
           "let signature = STANDARD.encode(mac.finalize().into_bytes());",
           "let signature = base64::engine::general_purpose::STANDARD_NO_PAD"
           ".encode(mac.finalize().into_bytes());"),
    mutant("sends a webhook-id in another form than the event id", LIB,
           "let id = event_id.to_string();", "let id = event_id.simple().to_string();"),
    mutant("sends the timestamp in milliseconds", LIB,
           ".map_or(0, |since| since.as_secs())",
           ".map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0))"),
    mutant("sends the body as text/plain", SEND,
           'const JSON: &str = "application/json";', 'const JSON: &str = "text/plain";'),
    # Secrets.
    mutant("seals every secret with a zero nonce", SECRET,
           "    getrandom::fill(&mut nonce).map_err(|_| SecretError::Random)?;\n", ""),
    Mutant("seals and opens with no associated data", SECRET, [
        ("msg: secret.0.as_slice(),\n        aad: app_id.as_bytes(),",
         "msg: secret.0.as_slice(),\n        aad: b\"\","),
        ("msg: sealed.ciphertext.as_slice(),\n        aad: app_id.as_bytes(),",
         "msg: sealed.ciphertext.as_slice(),\n        aad: b\"\","),
    ]),
    mutant("makes a secret of zeros", SECRET,
           "    getrandom::fill(secret.0.as_mut_slice()).map_err(|_| SecretError::Random)?;\n", ""),
    mutant("makes a 16-byte secret", SECRET,
           "const SECRET_LEN: usize = 32;", "const SECRET_LEN: usize = 16;"),
    mutant("shows the key in Debug", SECRET,
           'f.write_str("WebhookSecretKey(..)")',
           'write!(f, "WebhookSecretKey({:?})", self.0.as_slice())'),
    mutant("shows the secret in Debug", SECRET,
           'f.write_str("WebhookSecret(..)")',
           'write!(f, "WebhookSecret({:?})", self.0.as_slice())'),
    # `write!(f, "WebhookSecretKey({:?})", self.0)` and the same for `WebhookSecret` are not here:
    # `self.0` is a `Zeroizing`, whose `Debug` in zeroize 1.9 writes `Zeroizing { .. }` and no byte
    # of what it holds, so either prints no more of a secret than the code does. The two versions
    # above print the bytes themselves.
    Mutant("keeps the key in memory that is not zeroed", SECRET, [
        ("pub struct WebhookSecretKey(Zeroizing<[u8; KEY_LEN]>);",
         "pub struct WebhookSecretKey([u8; KEY_LEN]);"),
        ("        let key = Self(Zeroizing::new(bytes));\n        bytes.zeroize();\n        key",
         "        Self(bytes)"),
    ], ("a_dropped_key_leaves_its_bytes_in_no_freed_block",)),
    mutant("opens the secret into memory that is not zeroed", SECRET,
           "    let opened = Zeroizing::new(\n        key.cipher()\n"
           "            .decrypt(&Nonce::from(nonce), payload)\n"
           "            .map_err(|_| SecretError::DoesNotOpen)?,\n    );",
           "    let opened = key\n        .cipher()\n        .decrypt(&Nonce::from(nonce), payload)\n"
           "        .map_err(|_| SecretError::DoesNotOpen)?;",
           ("an_opened_secret_leaves_its_bytes_in_no_freed_block",)),
    mutant("signs every app's messages with one app's secret and URL", STORE,
           "WHERE m.event_id = claimed.event_id AND a.id = m.app_id",
           "WHERE m.event_id = claimed.event_id AND a.id = (SELECT id FROM apps ORDER BY id LIMIT 1)"),
    mutant("sends a message unsigned when its secret does not open", LIB,
           "return self.record_failure(event_id, claimed_attempts).await;",
           "send::post(&self.client, &webhook_url, &id, timestamp, \"\", body).await"),
    mutant("does not count an attempt whose secret does not open as failed", LIB,
           "return self.record_failure(event_id, claimed_attempts).await;", "return Ok(());"),
    mutant("raises the failing-server alert when a secret does not open", LIB,
           "alert = SECRET_ALERT,", "alert = FAILING_ALERT,"),
    mutant("puts the webhook URL in the alert for a secret that does not open", LIB,
           "alert = SECRET_ALERT,\n",
           "alert = SECRET_ALERT,\n                    url = %webhook_url,\n"),
    mutant("seals with a nonce of 32 random bits and 64 zero bits", SECRET,
           "getrandom::fill(&mut nonce)", "getrandom::fill(&mut nonce[..4])"),
    mutant("makes a secret of 64 random bits and 192 zero bits", SECRET,
           "getrandom::fill(secret.0.as_mut_slice())", "getrandom::fill(&mut secret.0[..8])"),
    mutant("opens with the first 12 bytes of a longer nonce", SECRET,
           "        .nonce\n        .as_slice()\n        .try_into()",
           "        .nonce\n        .get(..NONCE_LEN)\n        .unwrap_or(&[])\n        .try_into()"),
    Mutant("seals and opens with the app id's text as associated data", SECRET, [
        ("    let payload = Payload {\n        msg: secret.0.as_slice(),\n        aad: app_id.as_bytes(),\n    };",
         "    let aad = app_id.to_string();\n    let payload = Payload {\n        msg: secret.0.as_slice(),\n"
         "        aad: aad.as_bytes(),\n    };"),
        ("    let payload = Payload {\n        msg: sealed.ciphertext.as_slice(),\n        aad: app_id.as_bytes(),\n    };",
         "    let aad = app_id.to_string();\n    let payload = Payload {\n        msg: sealed.ciphertext.as_slice(),\n"
         "        aad: aad.as_bytes(),\n    };"),
    ]),
    mutant("renames the alert for a secret that does not open", LIB,
           'pub const SECRET_ALERT: &str = "webhook_secret_unopenable";',
           'pub const SECRET_ALERT: &str = "webhook_secret_error";'),
    # What counts as accepted.
    mutant("counts a redirect as accepted", SEND,
           "Ok(reply) if reply.status().is_success() => Reply::Accepted,",
           "Ok(reply) if reply.status().is_success() || reply.status().is_redirection() => Reply::Accepted,"),
    mutant("counts a 4xx as accepted", SEND,
           "Ok(reply) if reply.status().is_success() => Reply::Accepted,",
           "Ok(reply) if reply.status().is_success() || reply.status().is_client_error() => Reply::Accepted,"),
    mutant("counts a 5xx as accepted", SEND,
           "Ok(reply) if reply.status().is_success() => Reply::Accepted,",
           "Ok(reply) if reply.status().is_success() || reply.status().is_server_error() => Reply::Accepted,"),
    mutant("counts a failed connection as accepted", SEND,
           "Err(error) => Reply::Failed(describe(error)),", "Err(_) => Reply::Accepted,"),
    mutant("marks a refused message delivered", LIB,
           "Reply::Accepted => return store::record_delivered(&self.pool, event_id).await,",
           "Reply::Accepted | Reply::Refused(_) => return store::record_delivered(&self.pool, event_id).await,"),
    mutant("marks the message delivered before the reply", LIB,
           "            Ok(signature) => {\n                send::post(",
           "            Ok(signature) => {\n                store::record_delivered(&self.pool, event_id).await?;\n"
           "                send::post("),
    mutant("marks every undelivered message delivered", STORE,
           "WHERE event_id = $1 AND delivered_at IS NULL\",",
           "WHERE $1::uuid IS NOT NULL AND delivered_at IS NULL\","),
    mutant("counts a 410 as accepted", SEND,
           "Ok(reply) if reply.status().is_success() => Reply::Accepted,",
           "Ok(reply) if reply.status().is_success() || reply.status() == StatusCode::GONE => Reply::Accepted,"),
    mutant("accepts only a 200", SEND,
           "Ok(reply) if reply.status().is_success() => Reply::Accepted,",
           "Ok(reply) if reply.status() == StatusCode::OK => Reply::Accepted,"),
    mutant("marks a message delivered when its attempt fails from attempt 20 on", LIB,
           "        let alerts = schedule::alerts_on_failure(attempts);\n",
           "        let alerts = schedule::alerts_on_failure(attempts);\n"
           "        if attempts >= 20 {\n"
           "            return store::record_delivered(&self.pool, event_id).await;\n        }\n"),
    mutant("records a 2xx only while the lease runs", STORE,
           'delivered_at = now() WHERE event_id = $1 AND delivered_at IS NULL"',
           'delivered_at = now() WHERE event_id = $1 AND delivered_at IS NULL AND next_attempt_at > now()"'),
    mutant("follows redirects", SEND, ".redirect(Policy::none())", ".redirect(Policy::limited(10))"),
    mutant("accepts any TLS certificate", SEND,
           "        .redirect(Policy::none())\n",
           "        .redirect(Policy::none())\n        .danger_accept_invalid_certs(true)\n"),
    mutant("reads the whole reply body", SEND,
           "Ok(reply) if reply.status().is_success() => Reply::Accepted,",
           "Ok(reply) if reply.status().is_success() => {\n"
           "            let _ = reply.bytes().await;\n            Reply::Accepted\n        }"),
    mutant("reads the whole body of a refused reply", SEND,
           "        Ok(reply) => Reply::Refused(reply.status()),",
           "        Ok(reply) => {\n            let status = reply.status();\n"
           "            let _ = reply.bytes().await;\n            Reply::Refused(status)\n        }"),
    # The time bound and the lease.
    mutant("has no time bound", SEND, "        .timeout(ATTEMPT_TIME_BOUND)\n", ""),
    mutant("bounds only the connection", SEND,
           "        .timeout(ATTEMPT_TIME_BOUND)\n", "        .connect_timeout(ATTEMPT_TIME_BOUND)\n",
           ("failures::an_attempt_ends_within_two_seconds_after_the_time_bound_however_the_server_stalls",)),
    mutant("has a 30-second time bound", SEND,
           "Duration = Duration::from_secs(15);", "Duration = Duration::from_secs(30);"),
    mutant("has a 10-second time bound", SEND,
           "Duration = Duration::from_secs(15);", "Duration = Duration::from_secs(10);"),
    mutant("has a 19-second time bound", SEND,
           "Duration = Duration::from_secs(15);", "Duration = Duration::from_secs(19);"),
    # `.read_timeout` in place of `.timeout`, alone or with `.connect_timeout`, is not here: in
    # reqwest 0.13 its timer runs from the send to the reply's head without restarting, as the
    # one of `.timeout` does, and the dispatcher reads no reply body, so no test can tell the two
    # apart. The test of a server that sends its head one byte per second holds `.timeout` to
    # that.
    mutant("leases for ten minutes", LIB,
           "Duration::from_secs(4 * ATTEMPT_TIME_BOUND.as_secs())",
           "Duration::from_secs(40 * ATTEMPT_TIME_BOUND.as_secs())"),
    mutant("leases for a day", LIB,
           "Duration::from_secs(4 * ATTEMPT_TIME_BOUND.as_secs())", "Duration::from_secs(24 * 3600)"),
    mutant("claims with no lease", STORE,
           "next_attempt_at = now() + $5", "next_attempt_at = now() + $5 * 0"),
    Mutant("leases from the dispatcher's clock", STORE, [
        ("next_attempt_at = now() + $5", "next_attempt_at = to_timestamp($6::float8) + $5"),
        ("    .bind(lease)\n    .fetch_all(&mut *tx)",
         "    .bind(lease)\n    .bind(\n        std::time::SystemTime::now()\n"
         "            .duration_since(std::time::UNIX_EPOCH)\n"
         "            .map_or(0.0, |since| since.as_secs_f64()),\n    )\n    .fetch_all(&mut *tx)"),
    ], ("failures::a_claim_leases_by_the_databases_clock_while_the_hosts_clock_is_an_hour_behind",)),
    mutant("leases for less than the time bound", LIB,
           "Duration::from_secs(4 * ATTEMPT_TIME_BOUND.as_secs())", "Duration::from_secs(10)"),
    mutant("claims without SKIP LOCKED", STORE, "FOR UPDATE OF m SKIP LOCKED", "FOR UPDATE OF m"),
    mutant("claims a locked row without checking again that it is due", STORE,
           "WHERE m.delivered_at IS NULL AND m.next_attempt_at <= now() \\\n"
           "             FOR UPDATE OF m SKIP LOCKED",
           "FOR UPDATE OF m SKIP LOCKED"),
    mutant("stops claiming a message after 15 attempts", STORE,
           "WHERE delivered_at IS NULL AND next_attempt_at <= now()",
           "WHERE delivered_at IS NULL AND next_attempt_at <= now() AND attempts < 15"),
    mutant("stops claiming a message after 1,000 attempts", STORE,
           "WHERE delivered_at IS NULL AND next_attempt_at <= now()",
           "WHERE delivered_at IS NULL AND next_attempt_at <= now() AND attempts < 1000"),
    mutant("claims an app's messages in the order they were written, not by how long they are due",
           STORE, "PARTITION BY app_id ORDER BY next_attempt_at, event_id)",
           "PARTITION BY app_id ORDER BY event_id)"),
    Mutant("claims messages that are not due", STORE, [
        ("WHERE delivered_at IS NULL AND next_attempt_at <= now()",
         "WHERE delivered_at IS NULL"),
        ("WHERE m.delivered_at IS NULL AND m.next_attempt_at <= now()",
         "WHERE m.delivered_at IS NULL"),
    ]),
    Mutant("claims delivered messages", STORE, [
        ("WHERE delivered_at IS NULL AND next_attempt_at <= now()", "WHERE next_attempt_at <= now()"),
        ("WHERE m.delivered_at IS NULL AND m.next_attempt_at <= now()", "WHERE m.next_attempt_at <= now()"),
    ]),
    mutant("claims without adding the attempt", STORE,
           "SET attempts = m.attempts + 1,", "SET attempts = m.attempts,"),
    mutant("records a late failure over a newer claim", STORE,
           "WHERE event_id = $1 AND attempts = $2 AND delivered_at IS NULL",
           "WHERE event_id = $1 AND $2 > 0 AND delivered_at IS NULL"),
    # The schedule and the alerts.
    mutant("takes each wait one step early", SCHEDULE,
           "usize::try_from(attempts.saturating_sub(1))", "usize::try_from(attempts)"),
    mutant("has a last attempt: past the table the next attempt is a century away", SCHEDULE,
           "None => DAILY_WAIT + jitter.min(MAX_JITTER),", "None => DAILY_WAIT * 36_500,"),
    mutant("lets the jitter grow past its bound", SCHEDULE,
           "None => DAILY_WAIT + jitter.min(MAX_JITTER),", "None => DAILY_WAIT + jitter,"),
    mutant("adds jitter inside the table", SCHEDULE, "Some(wait) => *wait,", "Some(wait) => *wait + jitter,"),
    mutant("waits 3 minutes instead of 30", SCHEDULE,
           "    Duration::from_secs(30 * MINUTE),\n", "    Duration::from_secs(3 * MINUTE),\n"),
    mutant("alerts from attempt 4", SCHEDULE,
           "const DOWN_AFTER_WAIT: Duration = Duration::from_secs(30 * MINUTE);",
           "const DOWN_AFTER_WAIT: Duration = Duration::from_secs(5 * MINUTE);"),
    mutant("alerts from attempt 6", SCHEDULE,
           "const DOWN_AFTER_WAIT: Duration = Duration::from_secs(30 * MINUTE);",
           "const DOWN_AFTER_WAIT: Duration = Duration::from_secs(2 * HOUR);"),
    mutant("leaves the attempt count out of the failing-server alert", LIB,
           "attempts,\n                status = status.as_u16(),", "status = status.as_u16(),"),
    mutant("stops alerting on refused messages from attempt 100 on", LIB,
           "Reply::Refused(status) if alerts => tracing::error!(",
           "Reply::Refused(status) if alerts && attempts < 100 => tracing::error!("),
    mutant("leaves the causes out of an attempt's error", SEND,
           '        text.push_str(": ");\n        text.push_str(&cause.to_string());',
           '        text.push_str("");'),
    mutant("draws jitters within one second", SCHEDULE,
           "let range = u64::try_from(MAX_JITTER.as_micros()).unwrap_or(u64::MAX);",
           "let range = 1_000_000u64;"),
    mutant("renames the failing-server alert", LIB,
           'pub const FAILING_ALERT: &str = "webhook_delivery_failing";',
           'pub const FAILING_ALERT: &str = "webhook_failing";'),
    # Bounds and fairness.
    mutant("has no per-app bound", STORE,
           "WHERE due.place + coalesce(busy.in_flight, 0) <= $3", "WHERE $3 > 0"),
    mutant("bounds each app without its attempts in flight", STORE,
           "WHERE due.place + coalesce(busy.in_flight, 0) <= $3", "WHERE due.place <= $3"),
    mutant("passes no app's attempts in flight to the claim", LIB,
           ".map(|(app, count)| (*app, *count))", ".map(|(app, _)| (*app, 0))"),
    mutant("claims by age alone, not every app's first message first", STORE,
           "ORDER BY due.place, due.app_due_since, due.app_id",
           "ORDER BY due.app_due_since, due.place, due.app_id"),
    mutant("has no total bound", STORE, "LIMIT $4 \\", "LIMIT $4 * 100 \\"),
    mutant("claims as if nothing were in flight", LIB,
           "(MAX_IN_FLIGHT.saturating_sub(in_flight.total), busy)", "(MAX_IN_FLIGHT, busy)"),
    mutant("lets two polls of one dispatcher count the same free slots", LIB,
           "        let _claiming = self.0.claiming.lock().await;\n", ""),
    mutant("gives a slot back when its attempt starts", LIB,
           "let inner = Arc::clone(&slot.inner);", "let inner = Arc::clone(&slot.inner);\n                drop(slot);"),
    mutant("waits for each poll before the next", LIB,
           "polls.spawn(async move { dispatcher.poll().await });",
           "polls.spawn(async move { dispatcher.poll().await });\n"
           "                    if let Some(done) = polls.join_next().await {\n"
           "                        done??;\n                    }"),
    mutant("counts an app's delivered messages against its per-app bound", STORE,
           "WHERE delivered_at IS NULL AND next_attempt_at <= now()", "WHERE next_attempt_at <= now()"),
    # Proxies: a proxy that answers 2xx would mark delivered a message the app never saw.
    mutant("reads a proxy from the environment", SEND, "        .no_proxy()\n", ""),
    *(mutant(f"sends {scheme}:// messages through the proxy {variable} names", SEND,
             "        .no_proxy()\n",
             f"        .proxy(reqwest::Proxy::custom(|url| (url.scheme() == \"{scheme}\")\n"
             f"            .then(|| std::env::var(\"{variable}\").ok()).flatten()))\n")
      for scheme, variable in [("http", "HTTP_PROXY"), ("http", "http_proxy"), ("https", "HTTPS_PROXY")]),
    mutant("sends every message through the proxy ALL_PROXY names", SEND,
           "        .no_proxy()\n",
           "        .proxy(reqwest::Proxy::custom(|_| std::env::var(\"ALL_PROXY\").ok()))\n"),
    *(mutant(f"reads a proxy from the environment when {variable} is set", SEND,
             "    Client::builder()\n        .timeout(ATTEMPT_TIME_BOUND)\n        .redirect(Policy::none())\n"
             "        .no_proxy()\n        .build()",
             "    let builder = Client::builder()\n        .timeout(ATTEMPT_TIME_BOUND)\n"
             "        .redirect(Policy::none());\n"
             f"    let builder = if std::env::var_os(\"{variable}\").is_some() {{ builder }} else {{ builder.no_proxy() }};\n"
             "    builder.build()")
      for variable in ["https_proxy", "all_proxy"]),
    # Database errors: one attempt's error ends that attempt only, and `run` goes on.
    mutant("returns from run on a database error", LIB,
           "                    Ok(_) => {}\n                    Err(DispatchError::Database(error))",
           "                    Ok(_) => {}\n                    Err(error) => return Err(error),\n"
           "                    Err(DispatchError::Database(error))"),
    mutant("raises no alert for a database error", LIB, "alert = DATABASE_ALERT,\n", ""),
    mutant("ends a poll at its first database error, dropping its other attempts", LIB,
           "                Ok(Err(error)) => {\n                    database_error.get_or_insert(error);\n"
           "                }",
           "                Ok(Err(error)) => return Err(DispatchError::Database(error)),"),
    mutant("tells run of no database error in a poll", LIB,
           "        if let Some(error) = database_error {\n"
           "            return Err(DispatchError::Database(error));\n        }\n", ""),
    mutant("keeps the slot of an attempt that met a database error", LIB,
           "                let inner = Arc::clone(&slot.inner);\n                inner.attempt(message).await\n",
           "                let inner = Arc::clone(&slot.inner);\n                let done = inner.attempt(message).await;\n"
           "                if done.is_err() {\n                    std::mem::forget(slot);\n                }\n"
           "                done\n"),
    mutant("takes a database error in the claim for no due message", LIB,
           "            free,\n            CLAIM_LEASE,\n        )\n        .await?;",
           "            free,\n            CLAIM_LEASE,\n        )\n        .await\n        .unwrap_or_default();"),
    mutant("drops a database error in the record of a failed attempt", LIB,
           "        store::record_failed(&self.pool, event_id, attempts, wait).await\n",
           "        let _ = store::record_failed(&self.pool, event_id, attempts, wait).await;\n        Ok(())\n"),
    mutant("renames the database alert", LIB,
           'pub const DATABASE_ALERT: &str = "dispatch_database_error";',
           'pub const DATABASE_ALERT: &str = "database_error";'),
    mutant("raises the database alert once per process", LIB, DATABASE_ALERT_ARM,
           "                    Err(DispatchError::Database(error)) => {\n"
           "                        static ONCE: std::sync::atomic::AtomicBool =\n"
           "                            std::sync::atomic::AtomicBool::new(false);\n"
           "                        if !ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {\n"
           "                            tracing::error!(alert = DATABASE_ALERT, error = %error, \"first\");\n"
           "                        }\n                    }"),
    mutant("raises three database alerts for one poll's error", LIB, DATABASE_ALERT_ARM,
           "                    Err(DispatchError::Database(error)) => {\n"
           "                        for _ in 0..3 {\n"
           "                            tracing::error!(alert = DATABASE_ALERT, error = %error, \"again\");\n"
           "                        }\n                    }"),
    # A delivery task that panics: its poll returns the task's error, and run returns it.
    mutant("goes on with run after a delivery task panics", LIB,
           "                    Err(error @ (DispatchError::Task(_) | DispatchError::HttpClient(_))) => {\n"
           "                        return Err(error);\n                    }",
           "                    Err(error @ (DispatchError::Task(_) | DispatchError::HttpClient(_))) => {\n"
           "                        tracing::error!(error = %error, \"ignored\");\n                    }"),
    mutant("drops the error of a delivery task that panicked", LIB,
           "        if let Some(error) = failed_task {\n            return Err(DispatchError::Task(error));\n        }\n",
           "        let _ = failed_task;\n"),
    mutant("returns a poll's database error before the error of its task that panicked", LIB,
           "        if let Some(error) = failed_task {\n            return Err(DispatchError::Task(error));\n        }\n"
           "        if let Some(error) = database_error {\n            return Err(DispatchError::Database(error));\n        }",
           "        if let Some(error) = database_error {\n            return Err(DispatchError::Database(error));\n        }\n"
           "        if let Some(error) = failed_task {\n            return Err(DispatchError::Task(error));\n        }"),
    # The index of due messages, through which the claim reads them.
    mutant("has no index of due messages", MIGRATION, DUE_INDEX + "\n", ""),
    mutant("indexes the due messages by their attempt count", MIGRATION, DUE_INDEX,
           "CREATE INDEX messages_due_idx ON messages (attempts) WHERE delivered_at IS NULL;"),
    mutant("indexes delivered messages too", MIGRATION, DUE_INDEX,
           "CREATE INDEX messages_due_idx ON messages (next_attempt_at);"),
    mutant("indexes the delivered messages only", MIGRATION,
           "WHERE delivered_at IS NULL;\n\n-- Checks", "WHERE delivered_at IS NOT NULL;\n\n-- Checks"),
    mutant("claims with a due test the index cannot serve", STORE,
           "WHERE delivered_at IS NULL AND next_attempt_at <= now()",
           "WHERE delivered_at IS NULL AND next_attempt_at + interval '0 seconds' <= now()"),
]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def run(command: list[str], cwd: Path, env: dict[str, str], timeout: int | None = None):
    """Runs `command` in a process group of its own. When a time-out or an interrupt stops it,
    this ends the whole group, because a killed test binary runs no `Drop`, so a process its
    tests started would outlive it."""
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


def build(env: dict[str, str]) -> tuple[list[str] | None, str]:
    """Builds the crate's unit test binary and its database test binary in the copy. Returns
    their paths, or None and the compiler's output."""
    result = run(["cargo", "test", "-p", "honist-dispatch", "--lib", "--test", "dispatch",
                  "--test", "freed_memory", "--no-run", "--locked", "--message-format=json"], COPY, env)
    if result.returncode != 0:
        return None, result.stderr + "\n".join(
            json.loads(line).get("message", {}).get("rendered") or ""
            for line in result.stdout.splitlines() if line.startswith("{"))
    binaries = {}
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact" or not message.get("executable"):
            continue
        target = message["target"]
        if target["name"] in ("dispatch", "freed_memory"):
            binaries[target["name"]] = message["executable"]
        elif target["name"] == "honist_dispatch" and message["profile"]["test"]:
            binaries["lib"] = message["executable"]
    if set(binaries) != {"lib", "dispatch", "freed_memory"}:
        return None, f"cargo built {binaries}, not the unit, database, and freed-memory test binaries"
    return [binaries["lib"], binaries["dispatch"], binaries["freed_memory"]], ""


@dataclass
class TestRun:
    failed: list[str]
    output: str
    # Why the run says nothing about the wrong version, when it does not.
    problem: str = ""


def run_tests(binaries: list[str], env: dict[str, str]) -> TestRun:
    failed, outputs = [], []
    for binary in binaries:
        for attempt in range(INFRA_ATTEMPTS):
            try:
                result = run([binary], COPY / CRATE, env, RUN_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired as timeout:
                return TestRun(failed, str(timeout.stdout or ""), f"timed out after {RUN_TIMEOUT_SECONDS} s")
            output = result.stdout + result.stderr
            found = FAILED_LINE.findall(output)
            if found and INFRA_ERROR.search(output) and attempt + 1 < INFRA_ATTEMPTS:
                continue
            if found and INFRA_ERROR.search(output):
                return TestRun(failed, output, "the test server failed twice")
            if result.returncode != 0 and not found:
                return TestRun(failed, output, f"exit {result.returncode} with no failing test")
            failed += found
            outputs.append(output)
            break
    return TestRun(failed, "\n".join(outputs))


def check_mutants_apply(originals: dict[str, bytes]):
    names = [m.name for m in MUTANTS]
    if len(set(names)) != len(names):
        sys.exit(f"mutant names repeat: {sorted({n for n in names if names.count(n) > 1})}")
    for m in MUTANTS:
        if len(set(m.caught_by)) != len(m.caught_by):
            sys.exit(f"{m.name}: caught_by names a test twice")
        text = originals[m.file].decode()
        for old, new in m.edits:
            count = text.count(old)
            if count != 1:
                sys.exit(f"{m.name}: {m.file} holds {count} copies of {old!r}, not one")
            if old == new:
                sys.exit(f"{m.name}: an edit changes nothing")
            text = text.replace(old, new)


def main():
    started = time.monotonic()
    if not os.environ.get(DATABASE_URL_VAR):
        sys.exit(f"{DATABASE_URL_VAR} is not set: run `just check-dispatch-mutants`, which starts `db-up`")
    words = sys.argv[1:]
    selected = [m for m in MUTANTS if not words or any(word in m.name for word in words)]
    if not selected:
        sys.exit(f"no mutant name holds any of: {words}")
    files = sorted({m.file for m in MUTANTS})
    originals = {file: (REPO / file).read_bytes() for file in files}
    check_mutants_apply(originals)

    shutil.rmtree(LOG_DIR, ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    copy_workspace()
    env = dict(os.environ, CARGO_TARGET_DIR=str(CARGO_TARGET), RUST_BACKTRACE="0")

    # Control: the unchanged copy builds and passes.
    binaries, errors = build(env)
    if binaries is None:
        sys.exit(f"the unchanged copy does not build:\n{errors[-BUILD_ERROR_TAIL:]}")
    control = run_tests(binaries, env)
    if control.failed or control.problem or control.output.count("test result: ok") != len(binaries):
        sys.exit(f"the unchanged copy fails its tests:\n{control.problem}\n{control.output[-BUILD_ERROR_TAIL:]}")
    print(f"control (unchanged): the dispatch tests pass; {len(selected)} wrong versions to run")

    rows, survivors, problems = [], [], []
    for index, m in enumerate(selected, 1):
        path = COPY / m.file
        original = originals[m.file]
        if sha256(path.read_bytes()) != sha256(original):
            sys.exit(f"{m.file} is not the original before {m.name!r}")
        log = [f"=== {m.name}\n--- {m.file}: {m.edits!r}"]
        try:
            text = original.decode()
            for old, new in m.edits:
                text = text.replace(old, new)
            path.write_bytes(text.encode())
            binaries, errors = build(env)
            if binaries is None:
                status, failed = "PROBLEM: does not build", []
                log.append(errors)
                problems.append(m.name)
            else:
                tests = run_tests(binaries, env)
                failed = tests.failed
                log.append(tests.output)
                if tests.problem:
                    status = f"PROBLEM: {tests.problem}"
                    problems.append(m.name)
                elif failed and (not m.caught_by or set(m.caught_by) & set(failed)):
                    status = "CAUGHT"
                else:
                    status = "NOT CAUGHT"
                    survivors.append(m.name)
        finally:
            path.write_bytes(original)
            (LOG_DIR / f"{index:02d}.log").write_text("\n".join(log))
        if sha256(path.read_bytes()) != sha256(original):
            sys.exit(f"restoring {m.file} after {m.name!r} left it changed")
        shown = ", ".join(failed[:FAILURE_NAMES_SHOWN]) + (" ..." if len(failed) > FAILURE_NAMES_SHOWN else "")
        print(f"{index:02d} {status:<10} {m.name} | {len(failed)} failing: {shown}")
        rows.append("\t".join([f"{index:02d}", m.name, m.file, status, str(len(failed)), ", ".join(failed)]))

    (WORK / "results.tsv").write_text(
        "\t".join(["#", "wrong version", "file", "result", "failing tests", "names"]) + "\n"
        + "\n".join(rows) + "\n")
    for file in files:
        if sha256((COPY / file).read_bytes()) != sha256(originals[file]):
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
