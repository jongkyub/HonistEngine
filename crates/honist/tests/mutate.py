#!/usr/bin/env python3
"""Shows that the honist binary's tests fail for a wrong version of its source, one wrong version
at a time.

A wrong version is one or more text edits to a file under crates/honist/src, or to both constructors
of a provider pair in crates/honist-chain and crates/honist-api, that breaks a rule the binary
keeps: two providers of one scheme, host, and port let through; a start check that lets a wrong
chain, database role, schema, token, checkout contract, receiver check, checkout page node, pair of
databases, key, or provider that refuses the second fetch's log window through; a provider answer
read from one provider only; an HTTP role time-out left unset or not read back; a connection that
commits without waiting for the disk; a `contract add` that takes the code hash from the chain or
builds it with an immutable left as zero; a setting of the API not read or not bounded; a retire
switch read wrong; a chain reader restarted when it must stay stopped, or left stopped when it must
restart, once per way it stops; a lock alert that never comes or comes at every retry; a request
head or body read without a bound; a shutdown that cuts a request in flight; a log target that
writes provider URLs or a part of a database URL; a `contract add` that takes a deployed block the
chain does not have; a command that logs a secret it prints, skips a check its page needs, or says
less than is true when it cannot print; a run-time role that can create roles or databases or start
replication let through; payout page connections without the HTTP role's time-outs; a webhook key
that opens no stored secret let through; a command line whose arguments reach the output; and so
on. WRONG_VERSIONS below lists them, each with what it gets wrong. `just check-honist-mutants` runs
this script.

Usage: python3 -I crates/honist/tests/mutate.py [WORD...]
With words, it runs only the wrong versions whose name holds one of them.

Work folder. The script copies the workspace's Cargo files, crates/, test-vectors/, contracts/src,
contracts/script, contracts/test/utils, checkout-page/, docs/, and contracts/foundry.toml into
target/honist-mutants/workspace, with fresh modification times, links contracts/dependencies
there, and builds there with a target folder of its own. It never edits the repository's own
files.

One wrong version. The script checks that each file it edits has the sha256 of the repository's
file and that each edited text occurs exactly once, writes the edited files, builds the binary and its two
test binaries (`cargo test -p honist --no-run`), which must succeed, keeps a copy of the three,
writes the original bytes of each file back, and checks the sha256 again. A runner then runs the kept unit test
binary and the kept integration test binary, with HONIST_BIN naming the kept binary, against the
Postgres at HONIST_TEST_DATABASE_URL (the server of `just db-up`) and anvil on PATH, while the next
wrong version builds. A wrong version is caught when at least one test fails, except a test whose
failure is a provider's chain id call that got no answer within 2 s: that says nothing about the
wrong version. A run in which only such tests fail is repeated, and the count of such failures is
printed at the end.

Before the first wrong version, the unchanged copy must build and pass. The exit status is 0 only
when every wrong version builds and is caught and every file is restored. Logs and results.tsv go
to target/honist-mutants.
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
import time
from dataclasses import dataclass, field
from pathlib import Path

sys.stdout.reconfigure(line_buffering=True)

REPO = Path(__file__).resolve().parents[3]
CRATE = Path("crates") / "honist"
WORK = REPO / "target" / "honist-mutants"
COPY = WORK / "workspace"
CARGO_TARGET = WORK / "cargo-target"
BIN_DIR = WORK / "bin"
LOG_DIR = WORK / "logs"
DATABASE_URL_VAR = "HONIST_TEST_DATABASE_URL"
BINARY_VAR = "HONIST_BIN"
# One test run at a time. Every test process takes the roles lock alone for its repair and for two of
# its tests, and with a second process on the one Postgres each of those waits until every test of
# the other process that holds the lock has ended, while no new test of either process starts.
RUNNERS = 1
# A full run takes about seven minutes on a machine that runs other work too; a test that waits
# for an event that never comes fails at its own limit, 180 s at most (the `SETUP_LIMIT` of a
# deployment's `honist migrate` in tests/honist/support/mod.rs).
RUN_TIMEOUT_SECONDS = 2400
BUILD_ERROR_TAIL = 3000
FAILURE_NAMES_SHOWN = 3

FAILED_LINE = re.compile(r"^test (\S+) \.\.\. FAILED", re.M)
PASSED_LINE = re.compile(r"^test (\S+) \.\.\. ok", re.M)
# A failure the machine caused rather than the wrong version: the run is repeated, and a run in
# which such failures stay is a problem, never a catch.
INFRA_ERROR = re.compile(r"too many clients|start anvil|no Postgres answers")
RUN_ATTEMPTS = 3
# The output libtest prints for one failing test, up to the next test's or the list of names.
FAILURE_SECTION = re.compile(r"^---- (\S+) stdout ----\n(.*?)(?=^---- \S+ stdout ----$|^failures:$)",
                             re.M | re.S)
# One JSON event of the binary.
EVENT_LINE = re.compile(r'^\{"timestamp".*$', re.M)
# The refusal of a chain id call that a provider did not answer within `PROVIDER_CALL_TIMEOUT`.
# A failing test whose last event of the binary is this refusal failed on the machine, as when a
# name lookup stalled, not on the wrong version.
NO_ANSWER_REFUSAL = re.compile(
    r'"reason":"the (?:primary|secondary) provider gave no answer within 2s to eth_chainId"')

LOG = "src/log.rs"
SETTINGS = "src/settings.rs"
CHAIN = "src/chain.rs"
CHECKS = "src/checks.rs"
RUN = "src/run.rs"
CONTRACT = "src/contract.rs"
MIGRATE = "src/migrate.rs"
TOKENS = "src/tokens.rs"
MAIN = "src/main.rs"
APP = "src/app.rs"
# The constructors of the two provider pairs, outside the binary's crate.
ENDPOINTS = "../honist-chain/src/provider.rs"
PROOF_PROVIDERS = "../honist-api/src/wallet_proof/providers.rs"
EXPECTED_CODE = "../honist-checkout/src/code.rs"
CHECKOUT_PAGE = "../honist-api/src/checkout_page/mod.rs"


@dataclass
class Wrong:
    name: str
    file: str
    edits: list[tuple[str, str]]
    # The edits of other files that the wrong version makes too, by file.
    more: dict[str, list[tuple[str, str]]] = field(default_factory=dict)
    status: str = ""
    caught_by: list[str] = field(default_factory=list)
    # Failing tests over every run of this wrong version whose failure was `NO_ANSWER_REFUSAL`.
    no_answer_failures: int = 0


def wrong(name: str, file: str, *edits: tuple[str, str]) -> Wrong:
    return Wrong(name, file, list(edits))


def files(w: Wrong) -> dict[str, list[tuple[str, str]]]:
    """Every file the wrong version edits, with its edits."""
    return {w.file: w.edits, **w.more}


# The comparison of the two constructors of a provider pair, and the origin both compare.
SAME_ORIGIN = "if origin(&primary) == origin(&secondary) {"
ORIGIN = "(url.scheme(), url.host(), url.port_or_known_default())"


def in_both_constructors(name: str, edit: tuple[str, str]) -> Wrong:
    """`edit` in the chain reader's `Endpoints::new` and in the wallet proof's `Providers::new`:
    either one refuses a pair alone, so a wrong version of the rule edits both."""
    return Wrong(name, ENDPOINTS, [edit], {PROOF_PROVIDERS: [edit]})


# The secondary provider's URL with its host spelled as 127.0.0.1: the tests' providers listen
# there, and their URLs name that host as `[::ffff:127.0.0.1]`, so this is another origin that
# reaches the same provider.
RESPELLED = "let _ = other.set_host(Some(\"127.0.0.1\"));"


# The HTTP role's time-outs: where `with_http_time_outs` sets them and `http_time_outs` reads them
# back, and each of the two with one time-out left out.
SET_TIME_OUTS = '        HTTP_TIME_OUTS.map(|(setting, value)| (setting, format!("{}ms", value.as_millis()))),'
READ_TIME_OUTS = "    for (setting, expected) in HTTP_TIME_OUTS {"


def set_only(kept: str) -> str:
    return (f'        HTTP_TIME_OUTS\n            .into_iter()\n            .filter(|(setting, _)| *setting == "{kept}")\n'
            '            .map(|(setting, value)| (setting, format!("{}ms", value.as_millis()))),')


def read_only(kept: str) -> str:
    return f'    for (setting, expected) in HTTP_TIME_OUTS.into_iter().filter(|(setting, _)| *setting == "{kept}") {{'


# The line of `honist app register` after which a wrong version logs what the command prints.
REVEAL = "    let webhook_secret = registration.webhook_secret.reveal();\n"


WRONG_VERSIONS = [
    # Logs that write provider URLs.
    wrong("alloy_transport_http logs at the configured level", LOG,
          ('const URL_TARGETS: [&str; 2] = ["alloy_transport_http", "hyper_util"];',
           'const URL_TARGETS: [&str; 1] = ["hyper_util"];')),
    wrong("hyper_util logs at the configured level", LOG,
          ('const URL_TARGETS: [&str; 2] = ["alloy_transport_http", "hyper_util"];',
           'const URL_TARGETS: [&str; 1] = ["alloy_transport_http"];')),
    wrong("the URL targets are capped at the configured level", LOG,
          ("let capped = level.min(URL_TARGETS_MAX_LEVEL);", "let capped = level;")),
    wrong("sqlx's events that print a database URL's parts log at the configured level", LOG,
          (".with_target(DATABASE_URL_TARGET, LevelFilter::OFF);", ".with_target(DATABASE_URL_TARGET, level);")),
    wrong("Debug of a hidden URL shows it", SETTINGS,
          ("impl<T> fmt::Debug for Hidden<T> {\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n"
           "        f.write_str(\"Hidden(..)\")",
           "impl<T: fmt::Debug> fmt::Debug for Hidden<T> {\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n"
           "        f.debug_tuple(\"Hidden\").field(&self.0).finish()")),
    wrong("the start logs the primary provider URL's host", RUN,
          ("        listen = %settings.listen,\n",
           "        listen = %settings.listen,\n        primary_host = settings.chain.primary.0.host_str(),\n")),
    wrong("the start logs the primary provider URL's path", RUN,
          ("        listen = %settings.listen,\n",
           "        listen = %settings.listen,\n        primary_path = settings.chain.primary.0.path(),\n")),
    wrong("the start logs the primary provider URL's query", RUN,
          ("        listen = %settings.listen,\n",
           "        listen = %settings.listen,\n        primary_query = settings.chain.primary.0.query(),\n")),
    # WalletConnect's two settings and its file.
    wrong("one WalletConnect setting alone starts the engine without WalletConnect", SETTINGS,
          ("        _ => Err(SettingError::BothOrNeither(\n            WALLETCONNECT_FILE,\n"
           "            WALLETCONNECT_PROJECT_ID,\n        )),\n",
           "        _ => Ok(None),\n")),
    wrong("a WalletConnect project ID of other than 32 hex digits taken", CHECKOUT_PAGE,
          ("        (text.len() == PROJECT_ID_DIGITS && text.bytes().all(|byte| byte.is_ascii_hexdigit()))",
           "        (!text.is_empty())")),
    wrong("WalletConnect's file served whatever its SHA-256", CHECKS,
          ("    let file = pinned_walletconnect_file(bytes).ok_or_else(|| {",
           "    let file = Some(bytes).ok_or_else(|| {")),
    wrong("a WalletConnect file the engine cannot read starts it without WalletConnect", RUN,
          ("    let walletconnect = walletconnect.map(checks::walletconnect_file).transpose()?;",
           "    let walletconnect = walletconnect.map(checks::walletconnect_file).and_then(Result::ok);")),
    # Settings.
    wrong("a missing setting is not named", SETTINGS,
          ("optional(variable)?.ok_or(SettingError::Missing(variable))",
           "optional(variable)?.ok_or(SettingError::Missing(\"a setting\"))")),
    wrong("a plain signing key wins over the other sources", SETTINGS,
          ("(None, None, Some(key)) => Ok(SigningKey::PlainKey(key)),",
           "(_, _, Some(key)) => Ok(SigningKey::PlainKey(key)),")),
    wrong("the default order lifetime is 16 minutes", SETTINGS,
          ("pub const DEFAULT_ORDER_TTL: Duration = Duration::from_secs(15 * 60);",
           "pub const DEFAULT_ORDER_TTL: Duration = Duration::from_secs(16 * 60);")),
    wrong("LOG_LEVEL trace logs at info", SETTINGS,
          ('("trace", LevelFilter::TRACE),', '("trace", LevelFilter::INFO),')),
    # The command line.
    wrong("an unknown command line exits with success", MAIN,
          ('"the command line is not one honist takes"\n    );\n    ExitCode::FAILURE',
           '"the command line is not one honist takes"\n    );\n    ExitCode::SUCCESS')),
    wrong("a LOG_LEVEL that is not known exits with success", MAIN,
          ('.log("the command stops");\n        return ExitCode::FAILURE;',
           '.log("the command stops");\n        return ExitCode::SUCCESS;')),
    # Provider reads.
    wrong("a provider call waits for an hour", CHAIN,
          ("tokio::time::timeout(PROVIDER_CALL_TIMEOUT, self.client.request(method, params))",
           "tokio::time::timeout(PROVIDER_CALL_TIMEOUT * 1800, self.client.request(method, params))")),
    wrong("both providers are the primary", CHAIN,
          ("client: RpcClient::new_http(primary),", "client: RpcClient::new_http(primary.clone()),"),
          ("client: RpcClient::new_http(secondary),", "client: RpcClient::new_http(primary),")),
    wrong("the chain id is read from the primary only", CHAIN,
          ("self.both(Provider::chain_id).await", "self.both(|_| self.primary.chain_id()).await")),
    wrong("decimals() is read from the primary only", CHAIN,
          (".both(|provider| provider.call(Read::Decimals, token, data.clone()))",
           ".both(|_| self.primary.call(Read::Decimals, token, data.clone()))")),
    wrong("retired() is read from the primary only", CHAIN,
          (".both(|provider| provider.call(Read::Retired, contract, data.clone()))",
           ".both(|_| self.primary.call(Read::Retired, contract, data.clone()))")),
    wrong("SIGNER() is read from the primary only", CHAIN,
          (".both(|provider| provider.call(Read::Signer, contract, data.clone()))",
           ".both(|_| self.primary.call(Read::Signer, contract, data.clone()))")),
    wrong("hashOrderTerms(probe) is read from the primary only", CHAIN,
          (".both(|provider| provider.call(Read::HashOrderTerms, contract, data.clone()))",
           ".both(|_| self.primary.call(Read::HashOrderTerms, contract, data.clone()))")),
    wrong("the code is read from the primary only", CHAIN,
          ("self.both(|provider| provider.code(address)).await?;", "self.both(|_| self.primary.code(address)).await?;")),
    wrong("a secondary that does not answer passes with the primary's answer", CHAIN,
          ("async fn both<'a, T, F>(", "async fn both<'a, T: Clone, F>("),
          ("            primary: primary?,\n            secondary: secondary?,",
           "            primary: primary.clone()?,\n            secondary: secondary.or(primary)?,")),
    wrong("the chain id is read from the secondary only", CHAIN,
          ("self.both(Provider::chain_id).await", "self.both(|_| self.secondary.chain_id()).await")),
    wrong("decimals() is read from the secondary only", CHAIN,
          (".both(|provider| provider.call(Read::Decimals, token, data.clone()))",
           ".both(|_| self.secondary.call(Read::Decimals, token, data.clone()))")),
    wrong("retired() is read from the secondary only", CHAIN,
          (".both(|provider| provider.call(Read::Retired, contract, data.clone()))",
           ".both(|_| self.secondary.call(Read::Retired, contract, data.clone()))")),
    wrong("SIGNER() is read from the secondary only", CHAIN,
          (".both(|provider| provider.call(Read::Signer, contract, data.clone()))",
           ".both(|_| self.secondary.call(Read::Signer, contract, data.clone()))")),
    wrong("hashOrderTerms(probe) is read from the secondary only", CHAIN,
          (".both(|provider| provider.call(Read::HashOrderTerms, contract, data.clone()))",
           ".both(|_| self.secondary.call(Read::HashOrderTerms, contract, data.clone()))")),
    wrong("the code is read from the secondary only", CHAIN,
          ("self.both(|provider| provider.code(address)).await?;",
           "self.both(|_| self.secondary.code(address)).await?;")),
    wrong("every read is made at the earliest block", CHAIN,
          ('const LATEST: &str = "latest";', 'const LATEST: &str = "earliest";')),
    wrong("the secondary's answer is decoded from the primary's bytes", CHAIN,
          ("secondary: one(ProviderName::Secondary, &answers.secondary)?,",
           "secondary: one(ProviderName::Secondary, &answers.primary)?,")),
    wrong("an HTTP status answer is reported as a transport failure", CHAIN,
          ("return Self::HttpStatus(http.status);", "return Self::Transport;")),
    # Answers that are not one valid word.
    wrong("decimals() is decoded without validation", CHAIN,
          ("abi::Erc20::decimalsCall::abi_decode_returns_validate(bytes)",
           "abi::Erc20::decimalsCall::abi_decode_returns(bytes)")),
    wrong("retired() is decoded without validation", CHAIN,
          ("abi::ICheckout::retiredCall::abi_decode_returns_validate(bytes)",
           "abi::ICheckout::retiredCall::abi_decode_returns(bytes)")),
    wrong("SIGNER() is decoded without validation", CHAIN,
          ("abi::ICheckout::SIGNERCall::abi_decode_returns_validate(bytes)",
           "abi::ICheckout::SIGNERCall::abi_decode_returns(bytes)")),
    wrong("decimals() passes with bytes after its word", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && read != Read::Decimals {")),
    wrong("retired() passes with bytes after its word", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && read != Read::Retired {")),
    wrong("SIGNER() passes with bytes after its word", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && read != Read::Signer {")),
    wrong("hashOrderTerms(probe) passes with bytes after its word", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && read != Read::HashOrderTerms {")),
    wrong("the answer length is checked only when both providers answer the same length", CHAIN,
          ("if bytes.len() != ANSWER_LEN {",
           "if bytes.len() != ANSWER_LEN && answers.primary.len() == answers.secondary.len() {")),
    wrong("the secondary's answer length is not checked", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && provider == ProviderName::Primary {")),
    wrong("the primary's answer length is not checked", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && provider == ProviderName::Secondary {")),
    # No wrong version lets an answer shorter than one word reach the decoder (`if bytes.len() >
    # ANSWER_LEN {`): it is equivalent to the code. Each read's decoder takes a whole word before it
    # reads any byte, so it fails on every shorter answer, and the provider gets the same
    # `BadAnswer` either way (`every_answer_shorter_than_one_word_fails_to_decode` in chain.rs).
    # Start checks.
    # The chain reader's `Endpoints` and the wallet proof's pair each refuse two URLs of one
    # origin, so the wrong version lets a pair through both, with the secondary's host respelled:
    # with one of them, the other refuses the start alike.
    wrong("equal provider URLs pass", CHECKS,
          ("let endpoints = Endpoints::new(primary.clone(), secondary.clone())",
           "let endpoints = Endpoints::new(primary.clone(), secondary.clone())\n"
           "        .or_else(|_| {\n            let mut other = secondary.clone();\n"
           f"            {RESPELLED}\n            Endpoints::new(primary.clone(), other)\n        }})"),
          ("let proof_providers = ProofProviders::new(primary.clone(), secondary.clone())",
           "let proof_providers = ProofProviders::new(primary.clone(), secondary.clone())\n"
           "        .or_else(|_| {\n            let mut other = secondary.clone();\n"
           f"            {RESPELLED}\n            ProofProviders::new(primary.clone(), other)\n        }})")),
    in_both_constructors("provider URLs are compared whole", (SAME_ORIGIN, "if primary == secondary {")),
    in_both_constructors("the port is left out of a provider's origin",
                         (ORIGIN, "(url.scheme(), url.host(), None)")),
    wrong("the chain id of the secondary is not compared", CHECKS,
          ("if id != settings.chain.get() {", "if id != settings.chain.get() && provider == ProviderName::Primary {")),
    wrong("the chain id is not compared", CHECKS,
          ("if id != settings.chain.get() {", "if false && id != settings.chain.get() {")),
    wrong("a role that can create a schema passes", CHECKS,
          ("if member.create_schema {", "if false && member.create_schema {")),
    wrong("a role that can create a temporary table passes", CHECKS,
          ("if member.create_temporary {", "if false && member.create_temporary {")),
    wrong("a role that can create in a schema passes", CHECKS,
          ("if !member.create_in.is_empty() {", "if false && !member.create_in.is_empty() {")),
    wrong("a schema the role owns is not looked at", CHECKS,
          ("WHERE has_schema_privilege(member.oid, ns.oid, 'CREATE') \\",
           "WHERE has_schema_privilege(member.oid, ns.oid, 'CREATE') AND ns.nspowner <> member.oid \\")),
    wrong("a role that passes no rights on to the run-time role is not looked at", CHECKS,
          ("WHERE pg_has_role(current_user, oid, 'MEMBER')", "WHERE pg_has_role(current_user, oid, 'USAGE')")),
    wrong("a membership held with ADMIN OPTION only is not looked at", CHECKS,
          ("WHERE pg_has_role(current_user, oid, 'MEMBER')",
           "WHERE (pg_has_role(current_user, oid, 'USAGE') OR pg_has_role(current_user, oid, 'SET'))")),
    wrong("the predefined pg_ roles are not looked at", CHECKS,
          ("WHERE pg_has_role(current_user, oid, 'MEMBER')",
           "WHERE pg_has_role(current_user, oid, 'MEMBER') AND rolname NOT LIKE 'pg\\\\_%' ")),
    wrong("a run-time role that can create roles passes", CHECKS,
          ("        if member.create_role {", "        if false && member.create_role {")),
    wrong("a run-time role that can create databases passes", CHECKS,
          ("        if member.create_database {", "        if false && member.create_database {")),
    wrong("a run-time role that can start replication passes", CHECKS,
          ("        if member.replication {", "        if false && member.replication {")),
    wrong("a role attribute is looked at on the run-time role itself only", CHECKS,
          ("        if member.create_role {", "        if member.create_role && member.logged_in {"),
          ("        if member.create_database {", "        if member.create_database && member.logged_in {"),
          ("        if member.replication {", "        if member.replication && member.logged_in {")),
    wrong("the HTTP role may bypass row-level security through a role it is a member of", CHECKS,
          ("if member.bypasses_rls && role == HTTP_ROLE {",
           "if member.bypasses_rls && role == HTTP_ROLE && member.logged_in {")),
    wrong("the isolation level is not compared", CHECKS,
          ("if isolation != READ_COMMITTED {", "if false && isolation != READ_COMMITTED {")),
    wrong("any isolation level whose name starts with read passes", CHECKS,
          ("if isolation != READ_COMMITTED {", "if !isolation.starts_with(\"read\") {")),
    wrong("a database connection may take ten minutes", CHECKS,
          ("const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);",
           "const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(600);")),
    wrong("a refused connection shows the server's message", CHECKS,
          ('"the database refused the connection with SQLSTATE {}",\n            database.code().unwrap_or_default()\n        );',
           '"the database refused the connection with SQLSTATE {}: {}",\n            database.code().unwrap_or_default(),\n'
           '            database.message()\n        );')),
    wrong("an answer is compared for the primary only", CHECKS,
          ("for (provider, answer) in answers.named() {",
           "for (provider, answer) in answers.named().into_iter().take(1) {")),
    wrong("an answer is compared for the secondary only", CHECKS,
          ("for (provider, answer) in answers.named() {",
           "for (provider, answer) in answers.named().into_iter().skip(1) {")),
    wrong("the token rows of every chain are compared", CHECKS,
          ("FROM tokens WHERE chain_id = $1 ORDER BY id", "FROM tokens WHERE $1 = $1 ORDER BY id")),
    wrong("the start takes a row that never passed its checks", CHECKS,
          ("WHERE chain_id = $1 AND verified_at IS NOT NULL \\\n         ORDER BY retired_at",
           "WHERE chain_id = $1 \\\n         ORDER BY retired_at")),
    wrong("the start takes the newest row whether in use or not", CHECKS,
          ("ORDER BY retired_at DESC NULLS FIRST, id DESC LIMIT 1", "ORDER BY id DESC LIMIT 1")),
    wrong("the probe deadline repeats the probe amount's low bytes", CHECKS,
          ("const PROBE_DEADLINE: u64 = 0x4142_4344_4546_4748;", "const PROBE_DEADLINE: u64 = 0x191a_1b1c_1d1e_1f20;")),
    wrong("the HTTP role is not checked", RUN,
          ("    checks::database_role(&http, HTTP_ROLE).await?;\n", "")),
    wrong("the token check is skipped", RUN,
          ("    checks::token(&worker, &providers, token).await?;\n", "")),
    wrong("the signer is opened for another deployment", RUN,
          ("open_order_signer(signing_key.source().await, row.deployment)",
           "open_order_signer(\n        signing_key.source().await,\n"
           "        honist_checkout::CheckoutDeployment {\n            contract: alloy_primitives::Address::repeat_byte(1),\n"
           "            ..row.deployment\n        },\n    )")),
    wrong("the schema check is skipped", RUN,
          ("    checks::schema(&worker).await?;\n", "")),
    wrong("the schema check compares versions only", CHECKS,
          ("    if applied != built {",
           "    if applied.iter().map(|m| m.0).collect::<Vec<_>>() != built.iter().map(|m| m.0).collect::<Vec<_>>() {")),
    wrong("the token rows are compared by address only", CHECKS,
          ("if rows != [(known.address, i16::from(known.decimals))] {",
           "if rows.iter().map(|row| row.0).collect::<Vec<_>>() != [known.address] {")),
    wrong("the token's decimals() is not compared", CHECKS,
          ('differs(Check::TokenDecimals, decimals, known.decimals, "decimals()")',
           "{\n        let _ = decimals;\n        Ok(())\n    }")),
    wrong("the retire switch is not read", CHECKS,
          ("match (retired.primary, retired.secondary) {", "match (false, false && retired.secondary) {")),
    wrong("retired() is checked after the code hash", CHECKS,
          ("    match (retired.primary, retired.secondary) {\n        (true, true) => return Ok(OnChain::Retired),",
           "    let retired_both = match (retired.primary, retired.secondary) {\n        (true, true) => true,"),
          ("        (false, false) => {}\n", "        (false, false) => false,\n"),
          ("            ));\n        }\n    }\n    signer_on_chain(",
           "            ));\n        }\n    };\n    signer_on_chain("),
          ("    code_on_chain(providers, contract, code_hash).await?;\n    Ok(OnChain::Matches)",
           "    code_on_chain(providers, contract, code_hash).await?;\n"
           "    if retired_both {\n        return Ok(OnChain::Retired);\n    }\n    Ok(OnChain::Matches)")),
    wrong("one provider's retired() marks the row retired", CHECKS,
          ("(true, true) => return Ok(OnChain::Retired),",
           "(true, _) | (_, true) => return Ok(OnChain::Retired),")),
    wrong("SIGNER() is not compared", CHECKS,
          ('differs(Check::ContractSigner, signer, deployment.signer, "SIGNER()")',
           "{\n        let _ = signer;\n        Ok(())\n    }")),
    wrong("hashOrderTerms(probe) is not compared", CHECKS,
          ("    differs(\n        Check::ContractTermsDigest,\n        digest,\n        deployment.terms_digest(&probe),\n"
           "        \"hashOrderTerms(probe)\",\n    )?;", "    let _ = digest;")),
    wrong("the code hash is not compared", CHECKS,
          ("    differs(\n        Check::ContractCodeHash,\n        code,\n        code_hash,\n        \"keccak256 of the code\",\n    )\n}",
           "    let _ = code;\n    Ok(())\n}")),
    wrong("a refusal names another check", CHECKS,
          ('Self::ContractCodeHash => "contract_code_hash",', 'Self::ContractCodeHash => "contract_code",')),
    # The retire switch at start.
    wrong("a retired contract at start refuses the start", RUN,
          ("OnChain::Retired => retire_at_start(&worker, row.id, &row.deployment).await?,",
           "OnChain::Retired => return Err(Refusal::new(Check::ContractRetired, \"retired\")),")),
    wrong("a retired contract at start is not marked retired", RUN,
          ("SET retired_at = now() WHERE id = $1 AND retired_at IS NULL",
           "SET retired_at = retired_at WHERE id = $1 AND retired_at IS NULL")),
    wrong("a retired contract at start raises no alert", RUN,
          ("alert = CONTRACT_RETIRED_ALERT,", "alert = \"retired\",")),
    wrong("the retire at start retires every row not yet retired", RUN,
          ("SET retired_at = now() WHERE id = $1 AND retired_at IS NULL",
           "SET retired_at = now() WHERE $1 = $1 AND retired_at IS NULL")),
    # The settings of the API.
    wrong("LINK_PAGE_TTL is not read", SETTINGS,
          ("let lifetime = whole_seconds(LINK_PAGE_TTL)?.unwrap_or(DEFAULT_LINK_PAGE_LIFETIME);",
           "let lifetime = DEFAULT_LINK_PAGE_LIFETIME;")),
    wrong("a LINK_PAGE_TTL out of its bounds is moved into them", SETTINGS,
          ("PageLifetime::new(lifetime).ok_or(SettingError::OutOfRange {",
           "PageLifetime::new(lifetime.clamp(MIN_PAGE_LIFETIME, MAX_PAGE_LIFETIME)).ok_or(SettingError::OutOfRange {")),
    wrong("PAY_CUTOFF_SECONDS is not read", SETTINGS,
          ("let cutoff = whole_seconds(PAY_CUTOFF_SECONDS)?.unwrap_or(DEFAULT_PAY_CUTOFF);",
           "let cutoff = DEFAULT_PAY_CUTOFF;")),
    wrong("a pay cutoff as long as the order lifetime passes", SETTINGS,
          ("if cutoff >= order_ttl {", "if cutoff > order_ttl {")),
    wrong("a pay cutoff longer than the order lifetime passes", SETTINGS,
          ("if cutoff >= order_ttl {", "if false && cutoff >= order_ttl {")),
    wrong("a PAGE_NODE_URL with a query passes", SETTINGS,
          ("if url.query().is_some() {", "if false && url.query().is_some() {")),
    wrong("the checkout page base takes another path", SETTINGS,
          ('pub const CHECKOUT_PAGE_PATH: &str = "/checkout";', 'pub const CHECKOUT_PAGE_PATH: &str = "/pay";')),
    wrong("the wallet proof reads the primary provider twice", CHECKS,
          ("let proof_providers = ProofProviders::new(primary.clone(), secondary.clone())",
           "let proof_providers = ProofProviders::new(primary.clone(), {\n"
           f"        let mut other = primary.clone();\n        {RESPELLED}\n        other\n    }})")),
    # The checkout page's node.
    wrong("the log window check is gone", RUN,
          ("    checks::log_window(&providers).await?;\n", "")),
    wrong("the log window check spans fewer blocks", "src/chain.rs",
          ("let from = newest.saturating_sub(REFETCH_WINDOW_BLOCKS - 1);",
           "let from = newest.saturating_sub(REFETCH_WINDOW_BLOCKS / 10);")),
    wrong("the page node check is skipped", RUN,
          ("    checks::page_node(&chain_settings, &page_node).await?;\n", "")),
    wrong("a page node that is the primary provider passes", CHECKS,
          ("        (ProviderName::Primary, &settings.primary),\n        (ProviderName::Secondary, &settings.secondary),\n"
           "    ] {\n        if same_address",
           "        (ProviderName::Secondary, &settings.secondary),\n    ] {\n        if same_address")),
    wrong("a page node that is the secondary provider passes", CHECKS,
          ("        (ProviderName::Primary, &settings.primary),\n        (ProviderName::Secondary, &settings.secondary),\n"
           "    ] {\n        if same_address",
           "        (ProviderName::Primary, &settings.primary),\n    ] {\n        if same_address")),
    wrong("a page node that is a provider passes", CHECKS,
          ("        if same_address(&url, address) {", "        if false && same_address(&url, address) {")),
    wrong("a provider address with a / at its end is another endpoint", CHECKS,
          ("&& a.path().trim_end_matches('/') == b.path().trim_end_matches('/')", "&& a.path() == b.path()")),
    wrong("a page node of another chain passes", CHECKS,
          ("if node_chain != engine_chain {", "if false && node_chain != engine_chain {")),
    wrong("a page node that does not answer passes", CHECKS,
          ("        .map_err(|failure| refused(format!(\"the page's node gave {failure} to eth_chainId\")))?;",
           "        .unwrap_or(engine_chain);")),
    # One database for both roles.
    wrong("the two-database check is skipped", RUN,
          ("    checks::same_database(&http, &worker).await?;\n", "")),
    wrong("the two-database check passes when the HTTP role takes the lock", CHECKS,
          ("    if http_took {", "    if false && http_took {")),
    # The HTTP role's time-outs.
    wrong("the lock time-out is not set", CHECKS,
          (SET_TIME_OUTS, set_only("statement_timeout"))),
    wrong("the statement time-out is not set", CHECKS,
          (SET_TIME_OUTS, set_only("lock_timeout"))),
    wrong("the lock time-out is not read back", CHECKS,
          (READ_TIME_OUTS, read_only("statement_timeout"))),
    wrong("the statement time-out is not read back", CHECKS,
          (READ_TIME_OUTS, read_only("lock_timeout"))),
    wrong("the lock time-out is neither set nor read back", CHECKS,
          (SET_TIME_OUTS, set_only("statement_timeout")),
          (READ_TIME_OUTS, read_only("statement_timeout"))),
    wrong("the statement time-out is neither set nor read back", CHECKS,
          (SET_TIME_OUTS, set_only("lock_timeout")),
          (READ_TIME_OUTS, read_only("lock_timeout"))),
    wrong("the time-outs are not read back", RUN,
          ("    checks::http_time_outs(&http, HTTP_ROLE).await?;\n", "")),
    # Every connection the engine opens commits durably, over the setting of the database.
    wrong("connections commit without waiting for the disk", CHECKS,
          ("        .connect_with(url.0.clone().options([DURABLE_COMMIT]))\n",
           "        .connect_with(url.0.clone())\n")),
    wrong("no connection reads synchronous_commit back", CHECKS,
          ("let reason = match durable_commit(conn, &role).await {",
           "let reason = match Ok::<(), NotDurable>(()) {")),
    wrong("only the first connection of a pool reads synchronous_commit back", CHECKS,
          ("    let checked_role = role.to_owned();\n",
           "    let checked_role = role.to_owned();\n"
           "    let first = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));\n"),
          ("            let role = checked_role.clone();\n",
           "            let role = checked_role.clone();\n"
           "            let first = first.swap(false, std::sync::atomic::Ordering::Relaxed);\n"),
          ("let reason = match durable_commit(conn, &role).await {",
           "let reason = match (if first { durable_commit(conn, &role).await } else { Ok(()) }) {")),
    # A refusal names durable_commit only when a pool failed the step's request for that reason.
    wrong("the note of a connection that reads off is shared by the whole process and kept", CHECKS,
          ("    let note = NotDurableNote::default();\n",
           "    static PROCESS_NOTE: std::sync::OnceLock<NotDurableNote> = std::sync::OnceLock::new();\n"
           "    let note = Arc::clone(PROCESS_NOTE.get_or_init(NotDurableNote::default));\n"),
          ("                        write_note(&note, None);\n                        return Ok(());\n",
           "                        return Ok(());\n")),
    wrong("a failed read-back statement counts as a setting that reads off", CHECKS,
          ("        .map_err(NotDurable::Unread)?;",
           "        .map_err(|error| NotDurable::Off(statement_error(&error)))?;")),
    # The start takes what the code must be from this release, never from the row.
    wrong("the start takes the stored code hash as what the code must be", RUN,
          ("    let code_hash = checks::stored_code_hash(&row)?;\n", "    let code_hash = row.code_hash;\n")),
    # The worker role connections that serve the payout pages: the same time-outs as the HTTP
    # role's, set by the engine and read back at start, apart from the reader's and the
    # delivery's connections.
    wrong("the payout pages' connections get no time-outs", RUN,
          ("    let page_database = checks::with_http_time_outs(&worker_database);\n",
           "    let page_database = worker_database.clone();\n")),
    wrong("the payout pages' time-outs are not read back", RUN,
          ("    checks::http_time_outs(&page_worker, WORKER_ROLE).await?;\n", "")),
    wrong("the payout pages are served on the reader's and the delivery's connections", RUN,
          ("            worker: page_worker,\n", "            worker: worker.clone(),\n")),
    wrong("the lock time-out is as long as the statement time-out", CHECKS,
          ("pub const HTTP_LOCK_TIMEOUT: Duration = Duration::from_secs(2);",
           "pub const HTTP_LOCK_TIMEOUT: Duration = Duration::from_secs(5);")),
    # The receiver check of the checkout contract.
    wrong("RECEIVER_CHECK_LIFETIME() is read from the primary only", CHAIN,
          (".both(|provider| provider.call(Read::ReceiverCheckLifetime, contract, data.clone()))",
           ".both(|_| self.primary.call(Read::ReceiverCheckLifetime, contract, data.clone()))")),
    wrong("RECEIVER_CHECK_LIFETIME() is read from the secondary only", CHAIN,
          (".both(|provider| provider.call(Read::ReceiverCheckLifetime, contract, data.clone()))",
           ".both(|_| self.secondary.call(Read::ReceiverCheckLifetime, contract, data.clone()))")),
    wrong("hashReceiverCheck(probe) is read from the primary only", CHAIN,
          (".both(|provider| provider.call(Read::HashReceiverCheck, contract, data.clone()))",
           ".both(|_| self.primary.call(Read::HashReceiverCheck, contract, data.clone()))")),
    wrong("hashReceiverCheck(probe) is read from the secondary only", CHAIN,
          (".both(|provider| provider.call(Read::HashReceiverCheck, contract, data.clone()))",
           ".both(|_| self.secondary.call(Read::HashReceiverCheck, contract, data.clone()))")),
    wrong("RECEIVER_CHECK_LIFETIME() is decoded without validation", CHAIN,
          ("abi::ICheckout::RECEIVER_CHECK_LIFETIMECall::abi_decode_returns_validate(bytes)",
           "abi::ICheckout::RECEIVER_CHECK_LIFETIMECall::abi_decode_returns(bytes)")),
    wrong("RECEIVER_CHECK_LIFETIME() passes with bytes after its word", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && read != Read::ReceiverCheckLifetime {")),
    wrong("hashReceiverCheck(probe) passes with bytes after its word", CHAIN,
          ("if bytes.len() != ANSWER_LEN {", "if bytes.len() != ANSWER_LEN && read != Read::HashReceiverCheck {")),
    wrong("RECEIVER_CHECK_LIFETIME() is not compared", CHECKS,
          ("    differs(\n        Check::ContractReceiverCheckLifetime,\n        lifetime,\n"
           "        RECEIVER_CHECK_LIFETIME_SECONDS,\n        \"RECEIVER_CHECK_LIFETIME()\",\n    )?;",
           "    let _ = lifetime;")),
    wrong("hashReceiverCheck(probe) is not compared", CHECKS,
          ("    differs(\n        Check::ContractReceiverCheckDigest,\n        digest,\n"
           "        deployment.receiver_check_digest(probe, checked_at),\n        \"hashReceiverCheck(probe)\",\n    )\n}",
           "    let _ = digest;\n    Ok(())\n}")),
    wrong("the receiver check is not read", CHECKS,
          ("    receiver_check_on_chain(providers, deployment, &probe).await?;\n", "")),
    wrong("a refusal of the receiver check's lifetime names the digest's check", CHECKS,
          ('Self::ContractReceiverCheckLifetime => "contract_receiver_check_lifetime",',
           'Self::ContractReceiverCheckLifetime => "contract_receiver_check_digest",')),
    # `honist app register` and `honist app payout-change`.
    wrong("app register also logs the API key", APP,
          (REVEAL, REVEAL + "    tracing::info!(api_key = registration.api_key.expose(), \"registered\");\n")),
    wrong("app register also logs the webhook secret", APP,
          (REVEAL, REVEAL + "    tracing::info!(webhook_secret = webhook_secret.as_str(), \"registered\");\n")),
    wrong("app register also logs the page address", APP,
          (REVEAL, REVEAL + "    tracing::info!(page = registration.page.expose(), \"registered\");\n")),
    wrong("app payout-change also logs the page address", APP,
          ("    let app_id = command.app.as_uuid().to_string();\n",
           "    let app_id = command.app.as_uuid().to_string();\n"
           "    tracing::info!(page = page.expose(), \"page opened\");\n")),
    wrong("the commands print on standard error", APP,
          ("let mut out = io::stdout().lock();", "let mut out = io::stderr().lock();")),
    wrong("the operator commands skip the schema check", CHECKS,
          ("    schema(&worker).await?;\n    Ok((worker, pool))", "    Ok((worker, pool))")),
    wrong("the operator commands skip the worker role's check", CHECKS,
          ("    database_role(&worker, WORKER_ROLE).await?;\n    let pool = WorkerPool::new(",
           "    let pool = WorkerPool::new(")),
    wrong("app register skips the worker role's and the schema's checks", APP,
          ("    let (worker, pool) =\n        checks::command_worker(&settings.worker_database, POOL_SIZE, notes).await?;\n",
           "    let worker = checks::connect(honist_db::WORKER_ROLE, &settings.worker_database, POOL_SIZE, notes).await?;\n"
           "    let pool = honist_db::WorkerPool::new(worker.clone()).await.map_err(crate::run::pool_refusal)?;\n")),
    wrong("app payout-change skips the worker role's and the schema's checks", APP,
          ("    let (_, pool) = checks::command_worker(&settings.worker_database, POOL_SIZE, notes).await?;\n",
           "    let worker = checks::connect(honist_db::WORKER_ROLE, &settings.worker_database, POOL_SIZE, notes).await?;\n"
           "    let pool = honist_db::WorkerPool::new(worker).await.map_err(crate::run::pool_refusal)?;\n")),
    wrong("contract add skips the worker role's and the schema's checks", CONTRACT,
          ("    let (worker, _) = checks::command_worker(&settings.worker_database, POOL_SIZE, notes).await?;\n",
           "    let worker = checks::connect(honist_db::WORKER_ROLE, &settings.worker_database, POOL_SIZE, notes).await?;\n")),
    # A command whose standard output took no answer says what is true.
    wrong("a registration that could not print says no page was stored", APP,
          ("            refusal.log(\"the payout page was stored, and its address was lost\");",
           "            refusal.log(\"no payout page was opened\");")),
    wrong("a payout change that could not print does not say the older pages are closed", APP,
          ("the payout-change page was stored, and standard output \\\n                                       took no answer, so the page's address is lost; the app's \\\n                                       older payout-change pages are closed; run the command again",
           "the payout-change page was stored, and standard output \\\n                                       took no answer, so the page's address is lost; run the \\\n                                       command again")),
    wrong("a command that could not print succeeds", APP,
          ("        .map_err(|_| Failed::Unprinted(Refusal::new(Check::PayoutPage, unprinted)))",
           "        .or_else(|_| Ok::<(), Failed>(()))\n        .map_err(|_: Failed| Failed::Unprinted(Refusal::new(Check::PayoutPage, unprinted)))")),
    # A command whose standard output is the null device refuses before it stores a page.
    wrong("app register stores its page with standard output on the null device", APP,
          ("    output_kept(REGISTER_TO_NULL)?;\n", "")),
    wrong("app payout-change stores its page with standard output on the null device", APP,
          ("    output_kept(PAYOUT_CHANGE_TO_NULL)?;\n", "")),
    wrong("app register opens the page for the default lifetime", APP,
          ("        command.page_lifetime,\n        &secret_key,", "        DEFAULT_PAGE_LIFETIME,\n        &secret_key,")),
    wrong("app payout-change opens the page for the default lifetime", APP,
          ("start_payout_change(&pool, origin, command.page_lifetime, command.app)",
           "start_payout_change(&pool, origin, DEFAULT_PAGE_LIFETIME, command.app)")),
    wrong("a page lifetime out of its bounds is taken", APP,
          ("    PageLifetime::new(lifetime)\n        .map(|_| lifetime)\n", "    Some(lifetime)\n")),
    wrong("any word after app runs app register", MAIN,
          ('[_, "app", "register", flags @ ..]', '[_, "app", _, flags @ ..]')),
    # The webhook key opens every sealed webhook secret that can still be used.
    wrong("the webhook secrets are not opened at start", RUN,
          ("    checks::webhook_secrets(&worker, &webhook_key).await?;\n", "")),
    wrong("app register does not open the webhook secrets", APP,
          ("    checks::webhook_secrets(&worker, &secret_key).await?;\n", "")),
    wrong("only the first app's webhook secret is opened", CHECKS,
          ("FROM apps ORDER BY id\")", "FROM apps ORDER BY id LIMIT 1\")")),
    wrong("the registration pages' webhook secrets are not opened", CHECKS,
          ('[("app", apps), ("registration page of app", pages)]',
           '[("app", apps), ("registration page of app", {\n        let _ = pages;\n        Vec::new()\n    })]')),
    wrong("a used registration page's webhook secret is opened", CHECKS,
          ("WHERE webhook_secret IS NOT NULL AND used_at IS NULL AND expires_at > now()",
           "WHERE webhook_secret IS NOT NULL AND expires_at > now()")),
    wrong("an expired registration page's webhook secret is opened", CHECKS,
          ("WHERE webhook_secret IS NOT NULL AND used_at IS NULL AND expires_at > now()",
           "WHERE webhook_secret IS NOT NULL AND used_at IS NULL")),
    # A command line honist does not take prints none of its arguments.
    wrong("the reason of a command line honist does not take prints its arguments", MAIN,
          ("        reason,\n        usage = USAGE,",
           '        reason = %format!("{reason}: {:?}", std::env::args_os().collect::<Vec<_>>()),\n'
           "        usage = USAGE,")),
    wrong("an argument that is not UTF-8 text panics with its text", MAIN,
          ("let args: Vec<OsString> = std::env::args_os().collect();",
           "let args: Vec<OsString> = std::env::args().map(OsString::from).collect();")),
    # The chain reader.
    # One wrong version per way the reader stops, each with the other choice.
    wrong("the reader restarts after a replaced finalized block", RUN,
          ("        ReaderError::FinalizedBlockReplaced { .. }\n        | ReaderError::FinalizedPaymentReplaced { .. }\n        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,\n        ReaderError::DatabaseStepTimedOut { .. }\n",
           "        ReaderError::FinalizedPaymentReplaced { .. }\n        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,\n        ReaderError::FinalizedBlockReplaced { .. }\n        | ReaderError::DatabaseStepTimedOut { .. }\n")),
    wrong("the reader restarts after a replaced finalized payment", RUN,
          ("        ReaderError::FinalizedBlockReplaced { .. }\n        | ReaderError::FinalizedPaymentReplaced { .. }\n        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,\n        ReaderError::DatabaseStepTimedOut { .. }\n",
           "        ReaderError::FinalizedBlockReplaced { .. }\n        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,\n        ReaderError::FinalizedPaymentReplaced { .. }\n        | ReaderError::DatabaseStepTimedOut { .. }\n")),
    wrong("the reader restarts after a replaced payment block", RUN,
          ("        ReaderError::FinalizedBlockReplaced { .. }\n        | ReaderError::FinalizedPaymentReplaced { .. }\n        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,\n        ReaderError::DatabaseStepTimedOut { .. }\n",
           "        ReaderError::FinalizedBlockReplaced { .. }\n        | ReaderError::FinalizedPaymentReplaced { .. } => AfterReaderStop::StayStopped,\n        ReaderError::PaymentBlockReplaced { .. }\n        | ReaderError::DatabaseStepTimedOut { .. }\n")),
    wrong("the reader stays stopped after a database step ran out of time", RUN,
          ("        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,\n"
           "        ReaderError::DatabaseStepTimedOut { .. }\n"
           "        | ReaderError::Closed { .. }\n",
           "        | ReaderError::PaymentBlockReplaced { .. }\n"
           "        | ReaderError::DatabaseStepTimedOut { .. } => AfterReaderStop::StayStopped,\n"
           "        ReaderError::Closed { .. }\n")),
    wrong("the reader stays stopped after its connection was closed", RUN,
          ("        ReaderError::DatabaseStepTimedOut { .. }\n        | ReaderError::Closed { .. }\n        | ReaderError::LockNotHeld { .. }\n        | ReaderError::Database(_) => AfterReaderStop::Restart,\n",
           "        ReaderError::Closed { .. } => AfterReaderStop::StayStopped,\n"
           "        ReaderError::DatabaseStepTimedOut { .. }\n"
           "        | ReaderError::LockNotHeld { .. }\n"
           "        | ReaderError::Database(_) => AfterReaderStop::Restart,\n")),
    wrong("the reader stays stopped after its session lost the chain's lock", RUN,
          ("        ReaderError::DatabaseStepTimedOut { .. }\n        | ReaderError::Closed { .. }\n        | ReaderError::LockNotHeld { .. }\n        | ReaderError::Database(_) => AfterReaderStop::Restart,\n",
           "        ReaderError::LockNotHeld { .. } => AfterReaderStop::StayStopped,\n"
           "        ReaderError::DatabaseStepTimedOut { .. }\n"
           "        | ReaderError::Closed { .. }\n"
           "        | ReaderError::Database(_) => AfterReaderStop::Restart,\n")),
    wrong("the reader stays stopped after a database error", RUN,
          ("        ReaderError::DatabaseStepTimedOut { .. }\n        | ReaderError::Closed { .. }\n        | ReaderError::LockNotHeld { .. }\n        | ReaderError::Database(_) => AfterReaderStop::Restart,\n",
           "        ReaderError::Database(_) => AfterReaderStop::StayStopped,\n"
           "        ReaderError::DatabaseStepTimedOut { .. }\n"
           "        | ReaderError::Closed { .. }\n"
           "        | ReaderError::LockNotHeld { .. } => AfterReaderStop::Restart,\n")),
    wrong("a reader that stays stopped starts again", RUN,
          ("                    \"the chain reader stays stopped until the engine is started again\"\n"
           "                );\n                return;",
           "                    \"the chain reader stays stopped until the engine is started again\"\n"
           "                );\n                restart_alert(chain, \"the chain reader stopped\", &error);\n"
           "                tokio::time::sleep(READER_RESTART_PAUSE).await;")),
    wrong("a reader that restarts stays stopped", RUN,
          ("restart_alert(chain, \"the chain reader stopped\", &error);\n"
           "                tokio::time::sleep(READER_RESTART_PAUSE).await;",
           "restart_alert(chain, \"the chain reader stopped\", &error);\n                return;")),
    wrong("the reader stays stopped when a provider fails at its start", RUN,
          ("                | StartError::Provider { .. }\n", ""),
          ("            Err(StartError::AlreadyRunning { .. }) => {",
           "            Err(error @ StartError::Provider { .. }) => {\n"
           "                tracing::error!(error = %error, \"the chain reader did not start and stays stopped\");\n"
           "                return;\n            }\n            Err(StartError::AlreadyRunning { .. }) => {")),
    wrong("a restart raises no alert", RUN,
          ("alert = READER_RESTARTED_ALERT,", "alert = \"restarted\",")),
    wrong("the reader restarts at once after a database error", RUN,
          ("pub const READER_RESTART_PAUSE: Duration = Duration::from_secs(5);",
           "pub const READER_RESTART_PAUSE: Duration = Duration::from_millis(1);")),
    wrong("a held lock is tried again after a minute", RUN,
          ("pub const LOCK_RETRY_INTERVAL: Duration = Duration::from_secs(1);",
           "pub const LOCK_RETRY_INTERVAL: Duration = Duration::from_secs(60);")),
    wrong("a held lock is not tried again", RUN,
          ("                tokio::time::sleep(LOCK_RETRY_INTERVAL).await;\n                continue;",
           "                return;")),
    wrong("a held lock raises no alert", RUN,
          ("if now >= wait.next_alert {", "if false && now >= wait.next_alert {")),
    wrong("a held lock raises the alert once", RUN,
          ("wait.next_alert += alert_after;", "wait.next_alert += alert_after * 1000;")),
    wrong("a held lock raises the alert at every retry", RUN,
          ("wait.next_alert += alert_after;", "")),
    wrong("the time without the lock starts again at every retry", RUN,
          ("let now = Instant::now();\n                let wait = lock_wait.get_or_insert(",
           "let now = Instant::now();\n                lock_wait = None;\n                let wait = lock_wait.get_or_insert(")),
    # The listener and the process.
    wrong("a request body is read without a bound", RUN,
          ("let request = request.map(|body| AxumBody::new(BoundedBody::new(body)));",
           "let request = request.map(AxumBody::new);")),
    wrong("a request head is read without the named bound", RUN,
          ("            .header_read_timeout(HEAD_READ_TIMEOUT)\n", "")),
    wrong("SIGTERM cuts requests in flight", RUN,
          ("if tokio::time::timeout(SHUTDOWN_GRACE, graceful.shutdown())",
           "if tokio::time::timeout(Duration::ZERO, graceful.shutdown())")),
    wrong("SIGTERM exits with failure", RUN,
          ("Self::Signal(_) => ExitCode::SUCCESS,", "Self::Signal(_) => ExitCode::FAILURE,")),
    wrong("SIGINT does nothing", RUN,
          ('_ = interrupt.recv() => "SIGINT",', '_ = std::future::pending::<()>() => "SIGINT",')),
    wrong("message delivery never runs", RUN,
          ("            dispatcher.run(),\n",
           "            {\n                let _ = &dispatcher;\n                std::future::pending::<()>()\n            },\n")),
    wrong("message delivery that ends exits with success", RUN,
          ('ended = &mut delivery => Stop::Failed(format!("message delivery ended: {ended:?}")),',
           '_ = &mut delivery => Stop::Signal("SIGTERM"),')),
    wrong("a failed chain reader task does not end the engine", RUN,
          ('Err(error) = reader => Stop::Failed(format!("the chain reader task failed: {error}")),',
           "Err(_error) = reader => std::future::pending::<Stop>().await,")),
    wrong("a signal that comes with a failure wins", RUN,
          ("        biased;\n        ended = &mut delivery",
           "        biased;\n        name = &mut signal => Stop::Signal(name),\n        ended = &mut delivery"),
          ("        never = &mut server => match never {},\n        name = &mut signal => Stop::Signal(name),\n",
           "        never = &mut server => match never {},\n")),
    wrong("which of a signal and a failure wins is left to chance", RUN,
          ("        biased;\n", "")),
    # `honist contract add`.
    wrong("contract add puts the row into use before the checks", CONTRACT,
          ("        Stored::NotInUse(id) => {\n",
           "        Stored::NotInUse(id) => {\n            put_into_use(&worker, chain, id).await?;\n")),
    wrong("contract add does not open the signing key", CONTRACT,
          ("            open_order_signer(settings.signing_key.source().await, deployment)\n"
           "                .await\n                .map_err(|error| Refusal::new(Check::SigningKey, error))?;",
           "            let _ = &settings.signing_key;")),
    wrong("contract add puts a retired contract into use", CONTRACT,
          ("                OnChain::Retired => {\n                    return Err(",
           "                OnChain::Retired => {\n                    put_into_use(&worker, chain, id).await?;\n"
           "                    return Ok(());\n                    return Err(")),
    wrong("contract add does not retire the row in use before it", CONTRACT,
          ("WHERE chain_id = $1 AND id <> $2 AND verified_at IS NOT NULL AND retired_at IS NULL",
           "WHERE chain_id = $1 AND id <> $2 AND verified_at IS NOT NULL AND retired_at IS NULL AND false")),
    wrong("contract add takes a retired row as in use", CONTRACT,
          ("        (_, true) => Err(Refusal::new(", "        (_, true) => Ok(Stored::InUse),\n        (_, true) => Err(Refusal::new(")),
    wrong("contract add writes the row before it compares SIGNER()", CONTRACT,
          ("    checks::signer_on_chain(&providers, &deployment).await?;\n", "")),
    wrong("contract add writes the row before it compares the code hash", CONTRACT,
          ("    checks::code_on_chain(&providers, contract.address, code_hash).await?;\n", "")),
    wrong("contract add takes the code hash it reads from the chain", CONTRACT,
          ("    let code_hash = deployment\n        .expected_code_hash()\n",
           "    let code_hash = providers\n        .code_hash(contract.address)\n        .await\n"
           "        .map(|both| both.primary)\n")),
    wrong("the expected code leaves the contract's own address as zero", EXPECTED_CODE,
          ('"_cachedThis" => Some(self.contract.into_word()),', '"_cachedThis" => Some(B256::ZERO),')),
    wrong("contract add does not compare the signer of a stored row", CONTRACT,
          ("if (signer.0, block, stored_hash.0) != (contract.signer, deployed_block, code_hash) {",
           "if (block, stored_hash.0) != (deployed_block, code_hash) {")),
    wrong("contract add does not compare the deployed block of a stored row", CONTRACT,
          ("if (signer.0, block, stored_hash.0) != (contract.signer, deployed_block, code_hash) {",
           "if (signer.0, stored_hash.0) != (contract.signer, code_hash) {")),
    wrong("contract add does not compare the code hash of a stored row", CONTRACT,
          ("if (signer.0, block, stored_hash.0) != (contract.signer, deployed_block, code_hash) {",
           "if (signer.0, block) != (contract.signer, deployed_block) {")),
    wrong("contract add retires the row in use and puts the new row into use in two transactions", CONTRACT,
          ("    let mut tx = worker.begin().await.map_err(database)?;\n",
           "    let mut tx = worker.acquire().await.map_err(database)?;\n"),
          ("    tx.commit().await.map_err(database)\n", "    Ok(())\n")),
    wrong("contract add takes a deployed block above the newest block", CHECKS,
          ("    if deployed_block > newest.primary.min(newest.secondary) {",
           "    if false && deployed_block > newest.primary.min(newest.secondary) {")),
    wrong("contract add takes the higher of the two providers' newest blocks", CHECKS,
          ("deployed_block > newest.primary.min(newest.secondary)",
           "deployed_block > newest.primary.max(newest.secondary)")),
    wrong("the newest block is read from the primary only", CHAIN,
          ("self.both(Provider::block_number).await", "self.both(|_| self.primary.block_number()).await")),
    wrong("the newest block is read from the secondary only", CHAIN,
          ("self.both(Provider::block_number).await", "self.both(|_| self.secondary.block_number()).await")),
    wrong("contract add does not compare the chain id of its providers", CONTRACT,
          ("    let (_, _, providers) = checks::providers(&settings.chain).await?;\n",
           "    let providers = crate::chain::Providers::connect(settings.chain.primary.0.clone(), "
           "settings.chain.secondary.0.clone());\n")),
    # The command line.
    wrong("any word after contract runs contract add", MAIN,
          ('[_, "contract", "add", flags @ ..]', '[_, "contract", _, flags @ ..]')),
    wrong("migrate takes extra words", MAIN,
          ('[_, "migrate"] =>', '[_, "migrate", ..] =>')),
    # `honist migrate`.
    wrong("migrate writes no token row", MIGRATE,
          ("    for token in KNOWN_TOKENS {", "    for token in KNOWN_TOKENS.into_iter().take(0) {")),
    wrong("migrate does not let the worker read the migration history", MIGRATE,
          ("    grant_history(&owner).await?;\n", "")),
    wrong("migrate fails at a second run", MIGRATE,
          ("ON CONFLICT (chain_id, address) DO NOTHING", "")),
    wrong("migrate lets the worker change the migration history", MIGRATE,
          ("GRANT SELECT ON _sqlx_migrations TO honist_worker", "GRANT ALL ON _sqlx_migrations TO honist_worker")),
    wrong("USDC has 18 decimals", TOKENS,
          ("    decimals: 6,", "    decimals: 18,")),
]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class Abort(Exception):
    pass


def copy_workspace():
    """Copies what the binary and its tests build from, with fresh modification times, so cargo
    never takes a copied file for one it built before."""
    shutil.rmtree(COPY, ignore_errors=True)
    COPY.mkdir(parents=True)
    for name in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]:
        shutil.copy(REPO / name, COPY / name)
    # honist-checkout reads the contract interface and Checkout.runtime.json from contracts/src at
    # compile time, a test runs contracts/script/expected-codehash.sh, and
    # honist-api embeds the checkout page's files from checkout-page. The tests build Checkout.sol
    # and the test token of contracts/test/utils with forge, which needs foundry.toml and the
    # downloaded dependencies (`just setup`), linked rather than copied. The end-to-end test runs the
    # grid tests through cargo in the copy, and honist-order's grid test reads docs/data-model.md.
    for directory in ["crates", "test-vectors", "contracts/src", "contracts/script", "contracts/test/utils",
                      "checkout-page", "docs"]:
        shutil.copytree(REPO / directory, COPY / directory, copy_function=shutil.copy,
                        ignore=shutil.ignore_patterns("target"))
    shutil.copy(REPO / "contracts/foundry.toml", COPY / "contracts/foundry.toml")
    (COPY / "contracts/dependencies").symlink_to(REPO / "contracts/dependencies", target_is_directory=True)


def build(slug: str) -> Path:
    """Builds the binary and its test binaries in the copy and keeps the three under `slug`."""
    env = dict(os.environ, CARGO_TARGET_DIR=str(CARGO_TARGET))
    result = subprocess.run(
        ["cargo", "test", "-p", "honist", "--no-run", "--locked", "--message-format=json"],
        cwd=COPY, env=env, capture_output=True, text=True)
    if result.returncode != 0:
        errors = [json.loads(line).get("message", {}).get("rendered", "") for line in result.stdout.splitlines()
                  if line.startswith("{") and '"compiler-message"' in line and '"level":"error"' in line]
        raise Abort(f"{slug} does not build:\n{''.join(errors)[-BUILD_ERROR_TAIL:] or result.stderr[-BUILD_ERROR_TAIL:]}")
    kept = BIN_DIR / slug
    kept.mkdir(parents=True)
    found = set()
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact" or not message.get("executable"):
            continue
        if "/crates/honist#" not in message["package_id"]:
            continue
        kinds = message["target"]["kind"]
        if kinds == ["bin"] and not message["profile"]["test"]:
            name = "honist"
        elif kinds == ["bin"]:
            name = "unit-tests"
        elif kinds == ["test"]:
            name = "tests"
        else:
            continue
        shutil.copy2(message["executable"], kept / name)
        found.add(name)
    if found != {"honist", "unit-tests", "tests"}:
        raise Abort(f"{slug}: cargo built {sorted(found)}, not the binary and its two test binaries")
    return kept


def apply(w: Wrong, originals: dict[str, bytes]):
    for file, edits in files(w).items():
        path = COPY / CRATE / file
        if sha256(path.read_bytes()) != sha256(originals[file]):
            raise Abort(f"{file} is not the original before {w.name!r}")
        path.write_text(edited(w, file, edits, originals[file].decode()))


def edited(w: Wrong, file: str, edits: list[tuple[str, str]], text: str) -> str:
    for old, new in edits:
        count = text.count(old)
        if count != 1:
            raise Abort(f"{w.name!r}: {file} holds {count} copies of this text, and the edit needs one:\n{old}")
        text = text.replace(old, new)
    return text


def restore(w: Wrong, originals: dict[str, bytes]):
    for file in files(w):
        path = COPY / CRATE / file
        path.write_bytes(originals[file])
        if sha256(path.read_bytes()) != sha256(originals[file]):
            raise Abort(f"restoring {file} after {w.name!r} left it changed")


def no_answer_failures(output: str) -> set[str]:
    """The failing tests whose last event of the binary in their failure output is
    `NO_ANSWER_REFUSAL`."""
    found = set()
    for name, section in FAILURE_SECTION.findall(output):
        events = EVENT_LINE.findall(section)
        if events and NO_ANSWER_REFUSAL.search(events[-1]):
            found.add(name)
    return found


def run_tests(slug: str, kept: Path) -> tuple[list[str], str, str, int]:
    """Runs the kept unit tests and integration tests. Returns the failing tests that count, the
    output, a problem when the run says nothing about the wrong version, and how many failing
    tests failed with `NO_ANSWER_REFUSAL` over every attempt."""
    env = dict(os.environ, **{BINARY_VAR: str(kept / "honist")})
    output = ""
    no_answers = 0
    for attempt in range(RUN_ATTEMPTS):
        output = ""
        code = 0
        for binary in ["unit-tests", "tests"]:
            # The test binary leads a process group of its own, which holds every anvil and engine
            # its tests start. A killed binary runs no `Drop`, so a time-out, and a Ctrl-C that
            # reaches only the script, end the whole group.
            with subprocess.Popen([str(kept / binary)], cwd=COPY / CRATE, env=env, text=True,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  process_group=0) as test:
                try:
                    stdout, stderr = test.communicate(timeout=RUN_TIMEOUT_SECONDS)
                except (subprocess.TimeoutExpired, KeyboardInterrupt) as stop:
                    os.killpg(test.pid, signal.SIGKILL)
                    stdout, stderr = test.communicate()
                    if isinstance(stop, KeyboardInterrupt):
                        raise
                    return ([], f"{stdout}{stderr}", f"timed out after {RUN_TIMEOUT_SECONDS} s",
                            no_answers)
            output += stdout + stderr
            code = code or test.returncode
        (LOG_DIR / f"{slug}.log" if attempt == 0 else LOG_DIR / f"{slug}.attempt-{attempt + 1}.log").write_text(output)
        failed = FAILED_LINE.findall(output)
        if failed and INFRA_ERROR.search(output):
            continue
        unanswered = no_answer_failures(output)
        no_answers += len(unanswered)
        counted = [name for name in failed if name not in unanswered]
        if failed and not counted:
            continue
        if code != 0 and not failed:
            return [], output, f"exit {code} with no failing test", no_answers
        return counted, output, "", no_answers
    return [], output, f"the machine failed the run {RUN_ATTEMPTS} times", no_answers


def judge(w: Wrong, slug: str, kept: Path):
    started = time.monotonic()
    failed, _, problem, w.no_answer_failures = run_tests(slug, kept)
    w.caught_by = failed
    w.status = f"PROBLEM: {problem}" if problem else ("caught" if failed else "NOT CAUGHT")
    shown = ", ".join(failed[:FAILURE_NAMES_SHOWN]) + (" ..." if len(failed) > FAILURE_NAMES_SHOWN else "")
    unanswered = f"; {w.no_answer_failures} failed with no answer to eth_chainId" if w.no_answer_failures else ""
    print(f"{w.status:<10} {w.name} | {len(failed)} failing: {shown or '-'}{unanswered} "
          f"({time.monotonic() - started:.0f} s)")


def main():
    started = time.monotonic()
    names = [w.name for w in WRONG_VERSIONS]
    if len(set(names)) != len(names):
        sys.exit("wrong version names repeat")
    originals = {file: (REPO / CRATE / file).read_bytes() for w in WRONG_VERSIONS for file in files(w)}
    try:
        for w in WRONG_VERSIONS:
            for file, edits in files(w).items():
                edited(w, file, edits, originals[file].decode())
    except Abort as abort:
        sys.exit(str(abort))
    wrongs = WRONG_VERSIONS
    if sys.argv[1:]:
        wrongs = [w for w in wrongs if any(word in w.name for word in sys.argv[1:])]
        if not wrongs:
            sys.exit(f"no wrong version name holds any of: {sys.argv[1:]}")
    if not os.environ.get(DATABASE_URL_VAR):
        sys.exit(f"{DATABASE_URL_VAR} is not set: run `just check-honist-mutants`, which starts `db-up`")
    if shutil.which("anvil") is None:
        sys.exit("anvil is not on PATH")

    shutil.rmtree(LOG_DIR, ignore_errors=True)
    shutil.rmtree(BIN_DIR, ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    BIN_DIR.mkdir(parents=True)
    copy_workspace()
    for file, data in sorted(originals.items()):
        print(f"{file} sha256 {sha256(data)}")

    try:
        print("building and running the unchanged copy")
        baseline = build("baseline")
        failed, output, problem, baseline_no_answers = run_tests("baseline", baseline)
        if failed or problem or not PASSED_LINE.search(output):
            sys.exit(f"the unchanged copy does not pass ({problem or failed}); see {LOG_DIR}/baseline.log")
        print(f"baseline: {len(PASSED_LINE.findall(output))} tests pass; {len(wrongs)} wrong versions to run")

        with concurrent.futures.ThreadPoolExecutor(RUNNERS) as runners:
            pending = []
            for index, w in enumerate(wrongs):
                slug = f"wrong-{index:02d}"
                apply(w, originals)
                try:
                    kept = build(slug)
                except Abort as abort:
                    w.status = "PROBLEM: does not build"
                    (LOG_DIR / f"{slug}.log").write_text(str(abort))
                    print(f"{w.status:<10} {w.name}")
                    continue
                finally:
                    restore(w, originals)
                pending.append(runners.submit(judge, w, slug, kept))
            for job in pending:
                job.result()
    except Abort as abort:
        sys.exit(str(abort))

    rows = [f"{i:02d}\t{w.name}\t{w.file}\t{w.status}\t{len(w.caught_by)}\t{', '.join(w.caught_by)}"
            for i, w in enumerate(wrongs)]
    (WORK / "results.tsv").write_text(
        "\t".join(["#", "wrong version", "file", "result", "failing tests", "names"]) + "\n"
        + "\n".join(rows) + "\n")
    for file, data in originals.items():
        if sha256((COPY / CRATE / file).read_bytes()) != sha256(data):
            sys.exit(f"{file} differs from the original at the end")
    survivors = [w.name for w in wrongs if w.status == "NOT CAUGHT"]
    problems = [w.name for w in wrongs if w.status.startswith("PROBLEM")]
    caught = len(wrongs) - len(survivors) - len(problems)
    print(f"\n{caught} of {len(wrongs)} wrong versions caught; every file restored; "
          f"took {time.monotonic() - started:.0f} s")
    no_answers = baseline_no_answers + sum(w.no_answer_failures for w in wrongs)
    print(f"{no_answers} failing tests failed with no answer to eth_chainId within 2 s "
          f"({baseline_no_answers} in the baseline); none of them counts as a catch")
    if survivors:
        print("NOT CAUGHT: " + "; ".join(survivors))
    if problems:
        print("PROBLEM: " + "; ".join(problems))
    sys.exit(1 if survivors or problems else 0)


if __name__ == "__main__":
    main()
